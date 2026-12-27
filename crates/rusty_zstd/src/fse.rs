//! FSE table description, build, and symbol decode (RFC 8878 section 4.1).

use crate::bit::BitRev;
use crate::error::Error;

#[cfg(feature = "alloc")]
use alloc::borrow::Cow;
#[cfg(feature = "alloc")]
use alloc::vec;
#[cfg(feature = "alloc")]
use alloc::vec::Vec;

/// W4: `align(4)` so the whole entry is one naturally-aligned u32. Without it
/// the struct is align-2 and `entry_u32` must use `read_unaligned`, which LLVM
/// will not always fold into an addressing mode.
#[derive(Clone, Copy, Debug)]
#[repr(C, align(4))]
pub(crate) struct FseEntry {
    /// First, so it is the low byte of the packed entry: `bzhi` takes its
    /// count from the low byte of a register and ignores the rest, and the
    /// baseline on top comes out with one shift and no mask.
    ///
    /// In an OFFSET table this and `symbol` trade places ([`offset_entry`]):
    /// there the symbol is a bit count too, and the one the sequence loop
    /// needs first.
    pub num_bits: u8,
    /// In the literal and match length tables with [`SHORT`] on top.
    pub symbol: u8,
    /// Four times C's `FSE_decode_t.newState`: the byte offset of an entry, so
    /// that the assembly loop can add it to the table's address.
    pub baseline_x4: u16,
}

/// Top bit of a length code's `symbol`: the length has no extra bits and fits
/// the sequence loop's first copy (under 16 literals, at most 32 match bytes).
/// The assembly loop tests both codes of a sequence with one instruction. A
/// hint: a short code without it only takes the longer path.
pub(crate) const SHORT: u8 = 0x80;

/// What a table's symbols are, which decides how its entries are laid out.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Plain,
    LitLen,
    MatchLen,
    Offset,
}

impl Kind {
    /// By the format's highest symbol for each sequence table.
    pub(crate) const fn of(max_symbol: usize) -> Self {
        match max_symbol {
            35 => Kind::LitLen,
            52 => Kind::MatchLen,
            31 => Kind::Offset,
            _ => Kind::Plain,
        }
    }

    /// `symbol` with [`SHORT`] if this table marks it.
    const fn marked(self, symbol: u8) -> u8 {
        let short = match self {
            Kind::LitLen => 16,
            Kind::MatchLen => 30,
            Kind::Plain | Kind::Offset => 0,
        };
        symbol | if symbol < short { SHORT } else { 0 }
    }

    pub(crate) const fn entry(self, symbol: u8, num_bits: u8, baseline: u16) -> FseEntry {
        let (symbol, num_bits) = match self {
            Kind::Offset => (num_bits, symbol),
            _ => (self.marked(symbol), num_bits),
        };
        FseEntry {
            num_bits,
            symbol,
            baseline_x4: baseline << 2,
        }
    }
}

/// How far apart the format spreads neighbouring symbols.
const fn spread_step(table_size: usize) -> usize {
    (table_size >> 1) + (table_size >> 3) + 3
}

/// `1 / spread_step` modulo the table size, for logs 5 to 9.
const UNSPREAD: [usize; 5] = {
    let mut inv = [1; 5];
    let mut i = 0;
    while i < 5 {
        let size = 32 << i;
        while inv[i] * spread_step(size) % size != 1 {
            inv[i] += 2;
        }
        i += 1;
    }
    inv
};

/// An offset table's entry in the usual byte order (and back).
#[inline(always)]
pub(crate) const fn offset_entry(w: u32) -> u32 {
    w & 0xFFFF_0000 | (w & 0xFF) << 8 | w >> 8 & 0xFF
}

/// A borrowed, loop-invariant handle on a built FSE decode table: the base
/// pointer and the index mask, both already resolved. Copy, so it lives in
/// registers across the sequence loop.
#[derive(Clone, Copy)]
pub(crate) struct FseView<'a> {
    ptr: *const FseEntry,
    mask: usize,
    _m: core::marker::PhantomData<&'a [FseEntry]>,
}

/// D6 probe: `[dtable builds, builds with NO low-probability symbols]`.
/// D6's zstd-parity fast path (write 8 symbols at a time as a broadcast u64)
/// applies only when `high_threshold == table_size - 1`. This counts how often
/// that is true, before anything is built.
#[cfg(feature = "profile")]
pub static D6_SPREAD: [crate::census64::AtomicU64; 3] = [
    crate::census64::AtomicU64::new(0),
    crate::census64::AtomicU64::new(0),
    crate::census64::AtomicU64::new(0),
];
/// Read and clear the D6 probe.
#[cfg(feature = "profile")]
pub fn take_d6_spread() -> [u64; 3] {
    use core::sync::atomic::Ordering;
    [
        D6_SPREAD[0].swap(0, Ordering::Relaxed),
        D6_SPREAD[1].swap(0, Ordering::Relaxed),
        D6_SPREAD[2].swap(0, Ordering::Relaxed),
    ]
}

impl FseView<'_> {
    #[cfg(all(
        any(
            all(target_arch = "x86_64", feature = "std"),
            all(
                target_arch = "aarch64",
                target_endian = "little",
                target_feature = "neon",
                feature = "std",
                not(windows)
            )
        ),
        target_pointer_width = "64",
        not(miri)
    ))]
    #[inline(always)]
    pub(crate) fn as_ptr(self) -> *const FseEntry {
        self.ptr
    }

    /// Same invariant as `FseTable::entry`: the table is a non-empty power of
    /// two (both constructors guarantee it), and `mask == len - 1`, so the
    /// masked index is always in range.
    #[inline(always)]
    #[allow(unsafe_code)]
    #[allow(dead_code)] // the `FseView` twin of `FseTable::entry`; kept as its oracle.
    pub(crate) fn entry(self, state: u16) -> FseEntry {
        // SAFETY: `mask == len - 1` for a non-empty power-of-two table, so
        // `state & mask < len`; `ptr` borrows that same live allocation.
        unsafe { *self.ptr.add((state as usize) & self.mask) }
    }

    /// WIN 2 -- one 4-byte load instead of three field loads.
    ///
    /// `FseEntry` is `#[repr(C)]` and 4 bytes, and read by its fields it is
    /// THREE loads per table, 9 per sequence. Reading the whole entry as one
    /// `u32` and extracting in registers makes it one load.
    /// DECSEQ-II CUT 3 -- no mask. Three AND instructions per sequence (LL, ML,
    /// OF) re-proved a CONSTRUCTION invariant:
    ///
    /// * `init_state` reads `accuracy_log` bits, so `state < 2^log == len`.
    /// * `advance_w` produces `baseline + add` where `Spread::number_states`
    ///   sets `baseline = (ns << nb) - len` with `nb = log - highbit(ns)`. It
    ///   checks nothing per entry: `Spread::build` REFUSES counts that do not
    ///   add up to `len`, so a symbol of count `c` has exactly the states
    ///   `c..2 * c`, and `1 <= ns < 2 * len`: `highbit(ns) <= log`.
    ///   (`predefined_table` does the same at compile time.)
    ///   With `ns in [2^hb, 2^(hb+1))`: `ns << nb <= 2*len - 2^nb`, so
    ///   `baseline + (2^nb - 1) <= len - 1`. Every reachable state is in range.
    /// * `rle` builds `accuracy_log == 0`, len 1: the state is 0 forever.
    ///
    /// The mask stays in the struct (and in `entry`, the oracle) and the
    /// invariant is asserted here in debug builds.
    #[inline(always)]
    #[allow(unsafe_code)]
    pub(crate) fn entry_u32(self, state: u16) -> u32 {
        debug_assert!((state as usize) <= self.mask, "FSE state out of table");
        // SAFETY: `state <= mask == len - 1` by the construction invariant
        // proven above, so the pointer is inside the live table allocation.
        unsafe {
            let p = self.ptr.add(state as usize);
            // SAFETY: `FseEntry` is repr(C, align(4)) and 4 bytes, so `p` is a
            // validly-aligned u32 address holding 4 initialised bytes.
            #[cfg(target_endian = "little")]
            {
                *p.cast::<u32>()
            }
            // SEC-05: the packed layout below is the LITTLE-endian reading of
            // the struct. A native load on a big-endian target puts a byte of
            // `baseline_x4` where `fse_symbol` looks, and the sequence loop
            // indexes its code tables with that byte unchecked. Pack from the
            // fields.
            #[cfg(target_endian = "big")]
            {
                let e = *p;
                u32::from(e.num_bits)
                    | (u32::from(e.symbol) << 8)
                    | (u32::from(e.baseline_x4) << 16)
            }
        }
    }
}

/// Field extraction for the packed form (`FseView::entry_u32`). Layout is
/// `repr(C)` little-endian: nb in bits 0..8, symbol 8..16, baseline 18..32.
#[inline(always)]
pub(crate) const fn fse_baseline(w: u32) -> u16 {
    (w >> 18) as u16
}
#[inline(always)]
pub(crate) const fn fse_symbol(w: u32) -> u8 {
    (w >> 8) as u8
}
/// The code of a length table's entry, without [`SHORT`].
#[inline(always)]
pub(crate) const fn fse_length_code(w: u32) -> u8 {
    fse_symbol(w) & !SHORT
}
#[inline(always)]
pub(crate) const fn fse_nbits(w: u32) -> u8 {
    w as u8
}

/// A table on its way from counts to entries.
///
/// The format spreads the symbols over the states `step` apart, wrapping round.
/// `step` is odd, so walking the states in order visits the symbols `1 / step`
/// apart: no spread, no second pass, and no run lengths to mispredict.
///
/// `N` is a power of two above the highest symbol. Symbols are held as the
/// entries store them ([`Kind::marked`]).
struct Spread<const N: usize> {
    /// The symbols in the order they are spread, written eight at a time.
    order: [u8; 512 + 8],
    /// How many of them there are.
    common: usize,
    /// Each symbol's next state.
    next: [u16; N],
    /// The "less than one" symbols, and their number.
    rare: [u8; N],
    low: usize,
}

impl<const N: usize> Spread<N> {
    fn new() -> Self {
        Self {
            order: [0; 512 + 8],
            common: 0,
            next: [0; N],
            rare: [0; N],
            low: 0,
        }
    }

    /// The next symbol, in rising order. The counts so far, this one included,
    /// come to 512 at most.
    #[inline(always)]
    fn add(&mut self, symbol: u8, count: i32) {
        self.next[usize::from(symbol) % N] = count.unsigned_abs() as u16;
        self.rare[self.low % N] = symbol;
        self.low += usize::from(count < 0);
        let mut at = self.common;
        self.common += count.max(0) as usize;
        loop {
            self.order[at..at + 8].copy_from_slice(&[symbol; 8]);
            at += 8;
            if at >= self.common {
                break;
            }
        }
    }

    #[inline(always)]
    fn build(&mut self, decode: &mut Vec<FseEntry>, log: u8, kind: Kind) -> Result<(), Error> {
        if !(5..=9).contains(&log) {
            return Err(Error::Corruption);
        }
        let size = 1usize << log;
        let mask = size - 1;
        // FOR MEMORY SAFETY: the unchecked table loads of the sequence loops
        // ([`FseView::entry_u32`], `seqasm.rs`) rest on this one test. Every
        // state then gets a symbol, and a symbol of count `c` (1 for "less than
        // one") exactly the states `c..2 * c`.
        if self.common + self.low != size {
            return Err(Error::Corruption);
        }
        decode.clear();
        crate::grow::grow(decode, size)?;
        #[cfg(feature = "profile")]
        {
            D6_SPREAD[0].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            if self.low == 0 {
                D6_SPREAD[1].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                D6_SPREAD[2].fetch_add(size as u64, core::sync::atomic::Ordering::Relaxed);
            }
        }
        let back = UNSPREAD[usize::from(log) - 5];
        if self.low != 0 {
            // "Less than one" symbols have the top states, in turn from the
            // last down. Leave a gap for each where the walk comes to it.
            // Which slots are gaps is close to random: no branch on it.
            let slot_of = |i: usize| ((mask - i) * back) & mask & 511;
            let mut free = [1u8; 512];
            for i in 0..self.low {
                free[slot_of(i)] = 0;
            }
            let packed = self.order;
            let mut at = 0;
            for (slot, &free) in self.order.iter_mut().zip(&free[..size]) {
                *slot = packed[at & 511];
                at += usize::from(free);
            }
            for (i, &symbol) in self.rare.iter().take(self.low).enumerate() {
                self.order[slot_of(i)] = symbol;
            }
        }
        if kind == Kind::Offset {
            self.number_states::<8, 0>(decode, u32::from(log), back);
        } else {
            self.number_states::<0, 8>(decode, u32::from(log), back);
        }
        Ok(())
    }

    /// Every state's entry: its symbol, and the next of that symbol's states.
    /// The two shifts say which byte of the entry has the bit count and which
    /// the symbol.
    ///
    /// A plain loop over the sized table, not `extend` over a closure: LLVM
    /// outlined that as the iterator's `fold`, with the walk's position and
    /// the log behind pointers, loaded and stored for every state, and the
    /// entry packed into a `u32` and taken apart again (32 instructions a
    /// state on x86-64, against 21 here).
    #[inline(always)]
    fn number_states<const BITS: u32, const SYMBOL: u32>(
        &mut self,
        table: &mut Vec<FseEntry>,
        log: u32,
        back: usize,
    ) {
        let size = 1usize << log;
        let mask = size - 1;
        // `build` reserved `size`: no allocation here.
        table.resize(
            size,
            FseEntry {
                num_bits: 0,
                symbol: 0,
                baseline_x4: 0,
            },
        );
        let mut at = 0;
        for entry in table.iter_mut() {
            let symbol = self.order[at & 511];
            at = (at + back) & mask;
            let next = &mut self.next[usize::from(symbol) % N];
            let state = u32::from(*next);
            *next += 1;
            // `| 1` says "not 0" without a test. `state << bits` is in
            // `size..2 * size`, so the baseline fits 14 bits, times 4 in 16.
            let bits = log - (state | 1).ilog2();
            let baseline_x4 = ((state << bits).wrapping_sub(1 << log) << 2) as u16;
            let (low, high) = if BITS == 0 {
                (bits as u8, symbol)
            } else {
                (symbol, bits as u8)
            };
            debug_assert!(SYMBOL == BITS ^ 8);
            *entry = FseEntry {
                num_bits: low,
                symbol: high,
                baseline_x4,
            };
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct FseTable {
    pub decode: Vec<FseEntry>,
    pub accuracy_log: u8,
}

impl FseTable {
    pub(crate) fn rle(symbol: u8, kind: Kind) -> Result<Self, Error> {
        Ok(Self {
            decode: crate::grow::try_to_vec(&[kind.entry(symbol, 0, 0)])?,
            accuracy_log: 0,
        })
    }

    /// [`Self::rle`] into an earlier table's allocation, when there is one.
    pub(crate) fn rle_into(symbol: u8, kind: Kind, donor: Option<Self>) -> Result<Self, Error> {
        let Some(t) = donor else {
            return Self::rle(symbol, kind);
        };
        let mut decode = t.decode;
        decode.clear();
        crate::grow::grow(&mut decode, 1)?;
        decode.push(kind.entry(symbol, 0, 0));
        Ok(Self {
            decode,
            accuracy_log: 0,
        })
    }

    #[inline(always)]
    pub(crate) fn from_norm(norm: &[i16], accuracy_log: u8, kind: Kind) -> Result<Self, Error> {
        let mut decode = Vec::new();
        Self::from_norm_buf(&mut decode, norm, accuracy_log, kind)?;
        Ok(Self {
            decode,
            accuracy_log,
        })
    }

    /// The table for these counts, into a caller-owned buffer.
    fn from_norm_buf(
        decode: &mut Vec<FseEntry>,
        norm: &[i16],
        accuracy_log: u8,
        kind: Kind,
    ) -> Result<(), Error> {
        if accuracy_log > 9 || norm.len() > 256 {
            return Err(Error::Corruption);
        }
        let mut spread = Spread::<256>::new();
        for (s, &count) in norm.iter().enumerate() {
            if count.max(0) as usize > (1 << accuracy_log) - spread.common {
                return Err(Error::Corruption);
            }
            spread.add(kind.marked(s as u8), count.into());
        }
        spread.build(decode, accuracy_log, kind)
    }

    pub(crate) fn init_state(&self, br: &mut BitRev<'_>) -> u16 {
        br.read_bits(u32::from(self.accuracy_log)) as u16
    }

    /// Test oracle: the symbol for `state`, read through the struct fields.
    #[cfg(test)]
    pub(crate) fn peek_symbol(&self, state: u16) -> Result<u16, Error> {
        Ok(u16::from(self.entry(state).symbol))
    }

    /// Power-of-two DTable (or RLE len=1): mask, no Option.
    ///
    /// T4 -- SAFETY. The index is already masked by `len - 1`, so it is in range
    /// for any non-empty power-of-two table, and every constructor gives exactly
    /// that: `rle` builds len 1, `Spread::build` `1 << log` after rejecting any
    /// log outside `5..=9`, and `seq_table` copies a predefined table.
    /// `FseTable` is crate-private and nothing else writes `decode`, so no other
    /// shape can reach here.
    ///
    /// This runs THREE TIMES PER SEQUENCE on the decode path (LL, ML and OF
    /// tables), and LLVM cannot see the mask invariant because the length is a
    /// runtime value -- so it emitted a compare and a branch on every one.
    /// WIN 1 -- the loop-invariant half of `entry`, hoisted.
    ///
    /// `entry` re-derives BOTH halves of the fat pointer on every call: a load
    /// of `decode.ptr`, a load of `decode.len`, and a `dec` to make the mask.
    /// That is 3x per sequence, 160,527 sequences/MiB at L3 -- and because the
    /// sequence loop also holds `out: &mut Vec<u8>`, LLVM cannot always prove
    /// the table buffer is not aliased by it, so the reload is not hoistable
    /// by the optimiser either. Taking the view ONCE per block turns the
    /// per-call work into a register-held pointer plus an `and`.
    ///
    /// Same shape as the `litcopy_arm` / `seqcheck` hoists already in the
    /// sequence loop, for the same reason.
    #[inline(always)]
    pub(crate) fn view(&self) -> FseView<'_> {
        let dt = self.decode.as_slice();
        debug_assert!(!dt.is_empty() && dt.len().is_power_of_two());
        FseView {
            ptr: dt.as_ptr(),
            mask: dt.len().wrapping_sub(1),
            _m: core::marker::PhantomData,
        }
    }

    #[inline(always)]
    #[allow(unsafe_code)]
    pub(crate) fn entry(&self, state: u16) -> FseEntry {
        let dt = self.decode.as_slice();
        debug_assert!(!dt.is_empty() && dt.len().is_power_of_two());
        let i = (state as usize) & dt.len().wrapping_sub(1);
        debug_assert!(i < dt.len());
        *unsafe { dt.get_unchecked(i) }
    }

    /// WIN 2: `advance` over the packed word, so the caller never materialises
    /// an `FseEntry` and both fields come from a register it already holds.
    #[inline(always)]
    pub(crate) fn advance_w(w: u32, br: &mut BitRev<'_>) -> u16 {
        let add = br.read_bits(u32::from(fse_nbits(w)));
        fse_baseline(w).wrapping_add(add as u16)
    }

    #[inline(always)]
    pub(crate) fn advance(e: FseEntry, br: &mut BitRev<'_>) -> u16 {
        let nb = u32::from(e.num_bits);
        let add = br.read_bits(nb);
        (e.baseline_x4 >> 2).wrapping_add(add as u16)
    }

    pub(crate) fn update(&self, state: u16, br: &mut BitRev<'_>) -> Result<u16, Error> {
        Ok(Self::advance(self.entry(state), br))
    }
}

/// Read an FSE NCount header. Returns (table, bytes_consumed).
///
/// Superseded on every shipping path by the recycled-table W31 route; kept as
/// the allocating reference shape that route is gated against.
#[inline(always)]
#[allow(dead_code)]
pub(crate) fn read_ncount(
    src: &[u8],
    max_symbol: usize,
    max_log: u8,
) -> Result<(FseTable, usize), Error> {
    let mut nbuf = [0i16; 256];
    let (nlen, accuracy, consumed) = parse_ncount_into(&mut nbuf, src, max_symbol, max_log)?;
    let norm = &nbuf[..nlen];
    let table = FseTable::from_norm(norm, accuracy, Kind::of(max_symbol))?;
    Ok((table, consumed))
}

/// `read_ncount` into the previous table's allocation, straight from the
/// description: no array of counts in between.
#[inline(never)]
pub(crate) fn read_ncount_into(
    recycle: Option<FseTable>,
    src: &[u8],
    max_symbol: usize,
    max_log: u8,
) -> Result<(FseTable, usize), Error> {
    if max_symbol < 64 {
        read_table::<64>(recycle, src, max_symbol, max_log)
    } else {
        read_table::<256>(recycle, src, max_symbol, max_log)
    }
}

fn read_table<const N: usize>(
    recycle: Option<FseTable>,
    src: &[u8],
    max_symbol: usize,
    max_log: u8,
) -> Result<(FseTable, usize), Error> {
    let kind = Kind::of(max_symbol);
    let mut spread = Spread::<N>::new();
    let (_, accuracy_log, consumed) = parse_ncount(src, max_symbol, max_log, |s, count| {
        spread.add(kind.marked(s as u8), count);
    })?;
    let mut decode = recycle.map(|t| t.decode).unwrap_or_default();
    spread.build(&mut decode, accuracy_log, kind)?;
    let table = FseTable {
        decode,
        accuracy_log,
    };
    Ok((table, consumed))
}

/// NCount header plus matching CTable (dictionary entropy / trainer).
#[cfg(feature = "alloc")]
#[cfg_attr(
    all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.read_ncount_ctable"
)]
pub(crate) fn read_ncount_ctable(
    src: &[u8],
    max_symbol: usize,
    max_log: u8,
) -> Result<(FseTable, FseCTable, usize), Error> {
    let mut nbuf = [0i16; 256];
    let (nlen, accuracy, consumed) = parse_ncount_into(&mut nbuf, src, max_symbol, max_log)?;
    let norm = &nbuf[..nlen];
    let dt = FseTable::from_norm(norm, accuracy, Kind::of(max_symbol))?;
    let ct = FseCTable::from_norm(norm, accuracy)?;
    Ok((dt, ct, consumed))
}

/// The counts of an RFC 8878 4.1.1 table description, into `norm`, which the
/// caller hands over zeroed.
#[inline(never)]
fn parse_ncount_into(
    norm: &mut [i16; 256],
    src: &[u8],
    max_symbol: usize,
    max_log: u8,
) -> Result<(usize, u8, usize), Error> {
    parse_ncount(src, max_symbol, max_log, |s, count| norm[s] = count as i16)
}

/// Read an RFC 8878 4.1.1 table description. `put` gets the symbols in rising
/// order with their counts, without those skipped as zero in a run; the counts
/// never come to more than the table. Returns how many symbols it describes,
/// the accuracy log and the bytes it took.
///
/// The bit position is the only reader state: every field is at most ten bits,
/// so one four-byte load at the position's byte holds it. A count's width needs
/// no state either, being the bit length of what is left to hand out.
#[inline(always)]
fn parse_ncount(
    src: &[u8],
    max_symbol: usize,
    max_log: u8,
    mut put: impl FnMut(usize, i32),
) -> Result<(usize, u8, usize), Error> {
    if src.is_empty() {
        return Err(Error::Corruption);
    }
    // A description shorter than eight bytes reads on into zeros up to there.
    let mut pad = [0u8; 8];
    let bytes = if src.len() >= 8 {
        &src[..src.len().min(256)]
    } else {
        pad[..src.len()].copy_from_slice(src);
        &pad[..]
    };
    let (end, last) = (bytes.len() * 8, bytes.len() - 4);
    // For `pos < end`. The bits from `pos` on, at least 25 or up to `end`.
    let at = |pos: usize| {
        let i = (pos / 8).min(last);
        crate::simd::load_u32_le(bytes, i) >> (pos - 8 * i)
    };

    let accuracy = (at(0) & 15) as u8 + 5;
    if accuracy > max_log {
        return Err(Error::Corruption);
    }
    let mut pos = 4usize;
    let mut left = (1u32 << accuracy) + 1;
    let mut symbol = 0usize;
    // Symbols with a non-zero probability, "less than 1" included.
    let mut present = 0u32;
    // Every pass starts with `left > 1` and `symbol <= max_symbol`.
    loop {
        // Values below `spare` take one bit less than the others.
        let width = 32 - left.leading_zeros();
        let half = 1u32 << (width - 1);
        let spare = 2 * half - 1 - left;
        if pos + width as usize > end {
            return Err(Error::Corruption);
        }
        let v = at(pos);
        let low = v & (half - 1);
        let high = v & (2 * half - 1);
        let high = if high >= half { high - spare } else { high };
        let short = low < spare;
        pos += width as usize - usize::from(short);
        let count = (if short { low } else { high }) as i32 - 1;
        put(symbol, count);
        symbol += 1;
        present += u32::from(count != 0);
        // At most `left - 1`: `high - spare` is `left` at most, and `low` is
        // below `half`, so `left` stays 1 or more.
        left -= count.unsigned_abs();
        if left <= 1 || symbol > max_symbol {
            break;
        }
        if count == 0 {
            // How many more zeros: two bits at a time, 3 meaning "and more".
            loop {
                if pos + 2 > end {
                    return Err(Error::Corruption);
                }
                let more = at(pos) & 3;
                pos += 2;
                symbol += more as usize;
                if more < 3 {
                    break;
                }
            }
            if symbol > max_symbol {
                return Err(Error::Corruption);
            }
        }
    }
    // RFC 8878 4.1.1 and the format document: "There must be two or more
    // symbols with non-zero probabilities." A table of one symbol was
    // accepted; that symbol is what `RLE_Mode` is for.
    if left != 1 || present < 2 {
        return Err(Error::Corruption);
    }
    Ok((symbol, accuracy, pos.div_ceil(8).min(src.len())))
}

/// The largest symbol a Huffman weights table may give a probability: its
/// symbols are the weights, and a weight is at most 11 (the format document,
/// 0.4.9: "An FSE header that assigns a non-zero probability to a symbol
/// greater than 11 is considered data corruption"). This was 255, so a table
/// naming larger symbols passed as long as its stream never decoded them.
const WEIGHT_MAX_SYMBOL: usize = 11;

pub(crate) const DEFAULT_LL_NORM: [i16; 36] = [
    4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1, 1, 1,
    -1, -1, -1, -1,
];
pub(crate) const DEFAULT_ML_NORM: [i16; 53] = [
    1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
];
pub(crate) const DEFAULT_OF_NORM: [i16; 29] = [
    1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
];

/// The predefined (RFC 8878 Appendix A) sequence decode tables, built at
/// COMPILE time.
///
/// Predefined mode rebuilt these from `DEFAULT_*_NORM` on every block that
/// chose it -- an RFC constant recomputed per call, which on small frames
/// (where predefined mode is the norm) was ~22% of decoding a 256-byte row:
/// `default_ll` + `default_ml` + `default_of`, ~8K Ir per frame. The encoder's
/// side is `default_ctable`; this is the decoder's half, and `const` makes it
/// free on every target, `no_std` included.
/// `default_ll`/`_ml`/`_of` (the runtime build) stay as the test oracle.
pub(crate) static PREDEF_LL: [FseEntry; 64] = predefined_table(&DEFAULT_LL_NORM, 6, Kind::LitLen);
pub(crate) static PREDEF_ML: [FseEntry; 64] = predefined_table(&DEFAULT_ML_NORM, 6, Kind::MatchLen);
pub(crate) static PREDEF_OF: [FseEntry; 32] = predefined_table(&DEFAULT_OF_NORM, 5, Kind::Offset);

/// `FseTable::from_norm_buf`, as a `const fn` for the three RFC tables: the
/// same spread, the same `(next_state, nb, baseline)` derivation. Any input it
/// would reject is a compile error here, and `predefined_tables_match_runtime_build`
/// holds it against the runtime build entry for entry.
const fn predefined_table<const N: usize>(norm: &[i16], log: u8, kind: Kind) -> [FseEntry; N] {
    assert!(N == 1 << log && norm.len() <= 64);
    let mut t = [FseEntry {
        baseline_x4: 0,
        symbol: 0,
        num_bits: 0,
    }; N];
    let mut next = [0u16; 64];
    let mut high = N - 1;
    let mut s = 0;
    while s < norm.len() {
        if norm[s] == -1 {
            t[high].symbol = s as u8;
            high -= 1;
            next[s] = 1;
        } else if norm[s] > 0 {
            next[s] = norm[s] as u16;
        }
        s += 1;
    }
    let mask = N - 1;
    let step = (N >> 1) + (N >> 3) + 3;
    let mut pos = 0;
    s = 0;
    while s < norm.len() {
        let mut i = 0;
        while i < norm[s] {
            t[pos].symbol = s as u8;
            pos = (pos + step) & mask;
            while pos > high {
                pos = (pos + step) & mask;
            }
            i += 1;
        }
        s += 1;
    }
    let mut u = 0;
    while u < N {
        let sym = t[u].symbol;
        let ns = next[sym as usize];
        next[sym as usize] += 1;
        assert!(ns != 0);
        let hb = 15 - ns.leading_zeros();
        let nb = log as u32 - hb;
        t[u] = kind.entry(sym, nb as u8, (((ns as u32) << nb) - N as u32) as u16);
        u += 1;
    }
    t
}

#[cfg(test)]
pub(crate) fn default_ll() -> Result<FseTable, Error> {
    FseTable::from_norm(&DEFAULT_LL_NORM, 6, Kind::LitLen)
}

#[cfg(test)]
pub(crate) fn default_ml() -> Result<FseTable, Error> {
    FseTable::from_norm(&DEFAULT_ML_NORM, 6, Kind::MatchLen)
}

#[cfg(test)]
pub(crate) fn default_of() -> Result<FseTable, Error> {
    FseTable::from_norm(&DEFAULT_OF_NORM, 5, Kind::Offset)
}

/// One CTable symbol slot (`deltaNbBits` + `deltaFindState`).
#[cfg(feature = "alloc")]
#[derive(Clone, Copy, Debug)]
struct FseCDelta {
    nb: u32,
    find: i32,
}

#[cfg(feature = "alloc")]
crate::scratch::pool_slot!(SC_NORM: i16);

/// FSE encode table (`FSE_buildCTable_wksp`).
///
/// The buffers are `Cow` so the three predefined tables can be compile-time
/// statics ([`default_ctable`]) in every build, `no_std` included; a table
/// built at run time owns its buffers, and cloning a static one copies two
/// references.
#[cfg(feature = "alloc")]
#[derive(Clone, Debug)]
pub(crate) struct FseCTable {
    table_log: u8,
    state_table: Cow<'static, [u16]>,
    delta: Cow<'static, [FseCDelta]>,
}

/// ALLOC-9: a bounded free list for `FseCTable`'s two owned buffers.
///
/// `state_table` and `delta` are owned BY the table, so they cannot be leased
/// like pure scratch -- they outlive `from_norm`. But their lifetime is still
/// short and bursty: `select_seq_table` builds a candidate table per seq table
/// per block and DROPS it whenever it loses, and even a winner is replaced next
/// block. Closing the loop at `Drop` recycles the buffers without changing a
/// single signature.
///
/// Bounded at 8 entries each, so a thread retains at most ~24 KiB rather than an
/// unbounded pool.
///
/// Equivalence: take + `clear` + `resize(n, default)` produces exactly what
/// `vec![default; n]` produced, and both buffers are fully overwritten by the
/// build that follows. `bytegate` is the gate.
#[cfg(all(feature = "std", feature = "alloc"))]
mod ct_pool {
    use super::FseCDelta;
    use alloc::vec::Vec;
    use core::cell::RefCell;
    const CAP: usize = 8;
    thread_local! {
        static STATE: RefCell<Vec<Vec<u16>>> = const { RefCell::new(Vec::new()) };
        static DELTA: RefCell<Vec<Vec<FseCDelta>>> = const { RefCell::new(Vec::new()) };
    }
    pub(super) fn take_state(n: usize) -> Vec<u16> {
        let got = STATE
            .try_with(|c| c.try_borrow_mut().ok().and_then(|mut p| p.pop()))
            .ok()
            .flatten();
        #[cfg(feature = "profile")]
        crate::scratch::note_pool(got.is_some());
        let mut v = got.unwrap_or_default();
        v.clear();
        v.resize(n, 0u16);
        v
    }
    pub(super) fn take_delta(n: usize, fill: FseCDelta) -> Vec<FseCDelta> {
        let got = DELTA
            .try_with(|c| c.try_borrow_mut().ok().and_then(|mut p| p.pop()))
            .ok()
            .flatten();
        #[cfg(feature = "profile")]
        crate::scratch::note_pool(got.is_some());
        let mut v = got.unwrap_or_default();
        v.clear();
        v.resize(n, fill);
        v
    }
    pub(super) fn give_state(v: Vec<u16>) {
        if v.capacity() == 0 {
            return;
        }
        let _ = STATE.try_with(|c| {
            if let Ok(mut p) = c.try_borrow_mut() {
                if p.len() < CAP {
                    p.push(v)
                }
            }
        });
    }
    pub(super) fn give_delta(v: Vec<FseCDelta>) {
        if v.capacity() == 0 {
            return;
        }
        let _ = DELTA.try_with(|c| {
            if let Ok(mut p) = c.try_borrow_mut() {
                if p.len() < CAP {
                    p.push(v)
                }
            }
        });
    }
}

#[cfg(all(feature = "std", feature = "alloc"))]
impl Drop for FseCTable {
    fn drop(&mut self) {
        if let Cow::Owned(v) = core::mem::take(&mut self.state_table) {
            ct_pool::give_state(v);
        }
        if let Cow::Owned(v) = core::mem::take(&mut self.delta) {
            ct_pool::give_delta(v);
        }
    }
}

/// The build behind [`FseCTable::from_norm`], into buffers the caller owns:
/// `state` is `1 << table_log` long, `delta` at least `norm.len()`. The scratch
/// it clears is sized by the caller: `SLOTS >= 1 << table_log` and
/// `SYMS >= norm.len() + 1`, or the build is refused.
#[cfg(feature = "alloc")]
fn fill_ctable<const SLOTS: usize, const SYMS: usize>(
    norm: &[i16],
    table_log: u8,
    state_table: &mut [u16],
    delta: &mut [FseCDelta],
) -> Result<(), Error> {
    if norm.is_empty() || norm.len() > 256 || !(5..=9).contains(&table_log) {
        return Err(Error::Corruption);
    }
    let table_size = 1usize << table_log;
    let max_sv = norm.len().saturating_sub(1);
    // Scratch on the stack: 1 KiB, zeroed, where two thread-local leases
    // cost more than the build of a small table.
    let mut table_symbol = [0u8; SLOTS];
    let mut cumul = [0u16; SYMS];
    let (Some(table_symbol), Some(cumul)) = (
        table_symbol.get_mut(..table_size),
        cumul.get_mut(..max_sv + 2),
    ) else {
        return Err(Error::Corruption);
    };
    let mut high_threshold = table_size - 1;

    cumul[0] = 0;
    for u in 1..=max_sv + 1 {
        // SAFETY: `u - 1` spans `0..=max_sv`, i.e. exactly `norm`'s range
        // (non-empty, checked at entry); `cumul` is `max_sv + 2` long so
        // both `u` and `u - 1` are in range; and `high_threshold` starts at
        // `table_size - 1` and only saturating-decreases, so it indexes
        // `table_symbol` (len `table_size`) in range.
        debug_assert!(u - 1 < norm.len() && u < cumul.len() && high_threshold < table_symbol.len());
        #[allow(unsafe_code)]
        let nv = *unsafe { norm.get_unchecked(u - 1) };
        #[allow(unsafe_code)]
        let prev = *unsafe { cumul.get_unchecked(u - 1) };
        if nv == -1 {
            #[allow(unsafe_code)]
            unsafe {
                *cumul.get_unchecked_mut(u) = prev + 1;
                *table_symbol.get_unchecked_mut(high_threshold) = (u - 1) as u8;
            }
            high_threshold = high_threshold.saturating_sub(1);
        } else {
            #[allow(unsafe_code)]
            unsafe {
                *cumul.get_unchecked_mut(u) = prev.wrapping_add(nv.max(0) as u16);
            }
        }
    }
    // `cumul` was built `max_sv + 2` long, so this is its last slot.
    debug_assert!(max_sv + 1 < cumul.len());
    #[allow(unsafe_code)]
    unsafe {
        *cumul.get_unchecked_mut(max_sv + 1) = (table_size + 1) as u16;
    }

    let mask = table_size - 1;
    let step = (table_size >> 1) + (table_size >> 3) + 3;
    let mut position = 0usize;
    for (symbol, &freq) in norm.iter().enumerate() {
        for _ in 0..freq.max(0) {
            // `position` is always `& mask` with `mask == table_size - 1`
            // and `table_size` a power of two, so it indexes
            // `table_symbol` (len `table_size`) in range.
            debug_assert!(position < table_symbol.len());
            #[allow(unsafe_code)]
            unsafe {
                *table_symbol.get_unchecked_mut(position) = symbol as u8;
            }
            position = (position + step) & mask;
            while position > high_threshold {
                position = (position + step) & mask;
            }
        }
    }

    for (u, &s) in table_symbol.iter().enumerate() {
        // SAFETY: every value in `table_symbol` is <= max_sv -- they are
        // written as `(u - 1)` with `u - 1 <= max_sv`, as a `norm` index in
        // the spread loop above, or left at the 0 default -- and `cumul` is
        // built `max_sv + 2` long. LLVM cannot derive that, because `s` is a
        // value READ OUT OF a Vec rather than a loop induction variable.
        debug_assert!((s as usize) < cumul.len());
        #[allow(unsafe_code)]
        let cs = unsafe { cumul.get_unchecked_mut(s as usize) };
        let idx = *cs as usize;
        if idx >= state_table.len() {
            return Err(Error::Corruption);
        }
        state_table[idx] = (table_size + u) as u16;
        *cs = cs.wrapping_add(1);
    }

    if delta.len() <= max_sv {
        return Err(Error::Corruption);
    }
    let mut total: u32 = 0;
    for s in 0..=max_sv {
        // SAFETY: `s <= max_sv` is `norm`'s range (non-empty, checked at
        // entry) and `delta` is longer than `max_sv`, checked just above.
        debug_assert!(s < norm.len() && s < delta.len());
        #[allow(unsafe_code)]
        let nv = *unsafe { norm.get_unchecked(s) };
        // One bound reference for the whole arm, instead of re-proving `s`
        // on each of the six writes below.
        #[allow(unsafe_code)]
        let d = unsafe { delta.get_unchecked_mut(s) };
        match nv {
            0 => {
                d.nb = ((u32::from(table_log) + 1) << 16) - (1 << table_log);
            }
            -1 | 1 => {
                d.nb = (u32::from(table_log) << 16) - (1 << table_log);
                d.find = total as i32 - 1;
                total += 1;
            }
            freq => {
                let freq = freq as u32;
                let hb = 31 - (freq - 1).leading_zeros();
                let max_bits_out = u32::from(table_log) - hb;
                let min_state_plus = freq << max_bits_out;
                d.nb = (max_bits_out << 16).wrapping_sub(min_state_plus);
                d.find = total as i32 - freq as i32;
                total += freq;
            }
        }
    }
    // SEQ-1: the padding must read as ZERO-PROBABILITY, exactly like a
    // `norm == 0` slot above -- NOT as the pool's `{0, 0}` fill. The table
    // selector asks `can_encode_symbol` about every symbol in a block's
    // histogram, and `{nb: 0}` answers yes: a Repeat table would then be
    // accepted for a symbol past its alphabet. (Before the padding those
    // slots did not exist and `delta.get` answered `None`, i.e. no.)
    let absent = FseCDelta {
        nb: ((u32::from(table_log) + 1) << 16) - (1 << table_log),
        find: 0,
    };
    for d in delta.iter_mut().skip(max_sv + 1) {
        *d = absent;
    }

    Ok(())
}

#[cfg(feature = "alloc")]
impl FseCTable {
    /// OUTLINED. A 140-line table build that was `#[inline(always)]` at EIGHT
    /// call sites -- `select_seq_table`, `read_ncount_ctable`, the three
    /// `default_*_ctable` builders, the dictionary load and the cached probe.
    /// It runs at most a few times per BLOCK (and most of those sites run once
    /// per frame or once ever), so the call is free at that rate.
    ///
    /// Note the sibling directly above: `FseTable::from_norm_buf`, the DECODE
    /// side of the same build, is already `#[inline(never)]` for exactly this
    /// reason. This is the encode side of that parity.
    #[inline(never)]
    #[cfg_attr(
        all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
        allow(unsafe_code),
        link_section = ".rwtext.rusty_zstd.from_norm"
    )]
    pub(crate) fn from_norm(norm: &[i16], table_log: u8) -> Result<Self, Error> {
        // T4: `max_sv` is `norm.len().saturating_sub(1)`, which SILENTLY yields
        // 0 for an empty `norm` and then indexes `norm[0]`. Rejecting it here
        // turns that into a clean error and makes every index below provable.
        if norm.is_empty() {
            return Err(Error::Corruption);
        }
        if !(5..=9).contains(&table_log) {
            return Err(Error::Corruption);
        }
        let table_size = 1usize << table_log;
        #[cfg(all(feature = "std", feature = "alloc"))]
        let mut state_table = ct_pool::take_state(table_size);
        #[cfg(not(all(feature = "std", feature = "alloc")))]
        let mut state_table = vec![0u16; table_size];
        // SEQ-1: `delta` is never shorter than `SEQ_DELTA_LEN`, so the sequence
        // coder's hoisted view (`seq_enc`) can index it by a masked code with
        // no bounds check. The slots past the alphabet are filled as ABSENT
        // symbols, which is what they are.
        let delta_len = norm.len().max(SEQ_DELTA_LEN);
        #[cfg(all(feature = "std", feature = "alloc"))]
        let mut delta = ct_pool::take_delta(delta_len, FseCDelta { nb: 0, find: 0 });
        #[cfg(not(all(feature = "std", feature = "alloc")))]
        let mut delta = vec![FseCDelta { nb: 0, find: 0 }; delta_len];
        fill_ctable::<512, 258>(norm, table_log, &mut state_table, &mut delta)?;
        Ok(Self {
            table_log,
            state_table: Cow::Owned(state_table),
            delta: Cow::Owned(delta),
        })
    }

    pub(crate) fn rle(symbol: u16) -> Self {
        // Pooled like every other table: `Drop` hands the buffers to the pool,
        // so a fresh pair here was allocated for each one-symbol table.
        let refuse = FseCDelta {
            nb: u32::MAX,
            find: 0,
        };
        #[cfg(feature = "std")]
        let (state_table, mut delta) = (
            ct_pool::take_state(2),
            ct_pool::take_delta(SEQ_DELTA_LEN, refuse),
        );
        #[cfg(not(feature = "std"))]
        let (state_table, mut delta) = (vec![0u16; 2], vec![refuse; SEQ_DELTA_LEN]);
        if let Some(d) = delta.get_mut(symbol as usize) {
            *d = FseCDelta { nb: 0, find: 0 };
        }
        Self {
            table_log: 0,
            state_table: Cow::Owned(state_table),
            delta: Cow::Owned(delta),
        }
    }

    #[inline(always)]
    fn delta_at(&self, symbol: usize) -> FseCDelta {
        self.delta
            .get(symbol)
            .copied()
            .unwrap_or(FseCDelta { nb: 0, find: 0 })
    }

    pub(crate) fn init_state2(&self, symbol: usize) -> u32 {
        let d = self.delta_at(symbol);
        let nb_bits_out = (d.nb.wrapping_add(1 << 15)) >> 16;
        let value = (nb_bits_out << 16).wrapping_sub(d.nb);
        let idx = (value >> nb_bits_out) as i32 + d.find;
        self.state_table
            .get(idx as usize)
            .copied()
            .unwrap_or(0)
            .into()
    }

    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn encode(&self, state: &mut u32, bits: &mut crate::bit::BitCStream, symbol: usize) {
        let d = self.delta_at(symbol);
        let nb_bits_out = state.wrapping_add(d.nb) >> 16;
        bits.add_bits(u64::from(*state), nb_bits_out);
        let idx = (*state >> nb_bits_out) as i32 + d.find;
        *state = self
            .state_table
            .get(idx as usize)
            .copied()
            .unwrap_or(0)
            .into();
    }

    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn flush(&self, state: u32, bits: &mut crate::bit::BitCStream) {
        bits.add_bits(u64::from(state), u32::from(self.table_log));
        bits.flush();
    }

    /// Accuracy log (0 for an RLE table): the most bits one step can emit for
    /// a symbol this table encodes, and the width of the final state flush.
    #[inline(always)]
    pub(crate) fn table_log(&self) -> u8 {
        self.table_log
    }

    /// SEQ-1: the table as the sequence coder's loop wants it -- both buffers
    /// resolved to slices ONCE per block.
    ///
    /// `encode` above reaches `delta` and `state_table` through `&self` on
    /// every symbol: two pointer loads and two length loads per symbol, six
    /// symbols' worth per sequence, each with its own bounds test. `None`
    /// only for a table this module did not build (both constructors make
    /// `delta` at least `SEQ_DELTA_LEN` long and `state_table` non-empty).
    ///
    /// Outlined: it runs three times a block, and inlined, its `Cow` reads
    /// shifted the register allocation of `encode_seq_bits`'s loop by one
    /// stack reload per sequence (x86, +0.1% instructions at 4 KiB).
    #[inline(never)]
    #[cfg_attr(
        all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
        allow(unsafe_code),
        link_section = ".rwtext.rusty_zstd.seq_enc"
    )]
    pub(crate) fn seq_enc(&self) -> Option<FseSeqEnc<'_>> {
        if self.state_table.is_empty() {
            return None;
        }
        Some(FseSeqEnc {
            delta: self.delta.first_chunk::<SEQ_DELTA_LEN>()?,
            states: &self.state_table,
            table_log: u32::from(self.table_log),
        })
    }
}

/// Slots every `FseCTable::delta` is padded to. A power of two above the
/// widest sequence alphabet (ML, 53 codes), so `code & (SEQ_DELTA_LEN - 1)` is
/// the identity on every real code and proves the index in range.
#[cfg(feature = "alloc")]
pub(crate) const SEQ_DELTA_LEN: usize = 64;

/// See [`FseCTable::seq_enc`].
#[cfg(feature = "alloc")]
#[derive(Clone, Copy)]
pub(crate) struct FseSeqEnc<'a> {
    delta: &'a [FseCDelta; SEQ_DELTA_LEN],
    states: &'a [u16],
    table_log: u32,
}

#[cfg(feature = "alloc")]
impl FseSeqEnc<'_> {
    /// One `FSE_encodeSymbol` with the bit write left to the caller: returns
    /// `(next_state, nb_bits)`, and the caller emits the low `nb_bits` of the
    /// state it passed in. Same arithmetic as [`FseCTable::encode`].
    ///
    /// Both index proofs are SAFE code, not `get_unchecked`:
    ///   * `symbol & 63` into a `[_; 64]` -- the identity on a real code;
    ///   * `idx & (len - 1)` into `states`, with `len != 0` established by
    ///     `seq_enc` -- the identity whenever `idx < len`, which holds for
    ///     every state of a table built by `from_norm` and every symbol it
    ///     gives a probability (the only ones the selector lets through).
    ///
    /// `encode` answers an out-of-range index with state 0 instead; the two
    /// differ only on a symbol the table cannot encode, where both are garbage.
    #[inline(always)]
    pub(crate) fn step(&self, state: u32, symbol: usize) -> (u32, u32) {
        let d = self.delta[symbol & (SEQ_DELTA_LEN - 1)];
        let nb = state.wrapping_add(d.nb) >> 16;
        let idx = (state.wrapping_shr(nb) as i32).wrapping_add(d.find) as usize;
        let next = self.states[idx & (self.states.len() - 1)];
        (u32::from(next), nb)
    }

    /// Bits of the final state flush (`FSE_flushCState`).
    #[inline(always)]
    pub(crate) fn table_log(&self) -> u32 {
        self.table_log
    }
}

#[cfg(feature = "alloc")]
#[allow(dead_code)]
pub(crate) fn default_ll_ctable() -> Result<FseCTable, Error> {
    FseCTable::from_norm(&DEFAULT_LL_NORM, 6)
}

#[cfg(feature = "alloc")]
#[allow(dead_code)]
pub(crate) fn default_ml_ctable() -> Result<FseCTable, Error> {
    FseCTable::from_norm(&DEFAULT_ML_NORM, 6)
}

#[cfg(feature = "alloc")]
#[allow(dead_code)]
pub(crate) fn default_of_ctable() -> Result<FseCTable, Error> {
    FseCTable::from_norm(&DEFAULT_OF_NORM, 5)
}

/// The three RFC-constant default ctables, as compile-time statics.
///
/// N9 (inline-execution): `select_seq_table` rebuilt one of these on EVERY call
/// -- three heap allocations, a cumul pass, the serial spread loop, a scatter
/// into `state_table` and the delta build -- for a value fixed by RFC 8878 and
/// byte-identical for the life of the process. Measured before the fix:
/// **22-30 rebuilds per MiB encoded**, ~7,500 heap allocations per 88 MiB.
///
/// This is V1's defect class exactly, and the three helpers directly above are
/// the evidence: `default_ll_ctable()` and its siblings already existed here,
/// correct and tested -- marked `#[allow(dead_code)]` and called only from
/// tests, while the shipping path rebuilt the same tables by hand.
///
/// The N9 fix cached them in `OnceLock`s, which exist only with `std`: a
/// `no_std` build still rebuilt them, and cloned them, for every block -- on
/// a one-block message most of its heap calls. Built by [`predefined_ctable`]
/// at compile time instead, they are shared by every build and cost nothing at
/// run time; `predefined_ctables_match_the_runtime_build` checks them against
/// [`FseCTable::from_norm`] entry for entry.
///
/// Returns `None` for any norm that is not one of the three, so the caller
/// keeps its existing build path and this can never change a result.
///
/// Dispatch is by SHAPE, then VERIFIED BY CONTENT.
///
/// The obvious implementation -- pointer identity against the three constants --
/// is a silent no-op here, and the N9 counter caught it: `DEFAULT_*_NORM` are
/// `const`, not `static`, so each use site gets its own inlined copy at its own
/// address and `ptr::eq` never matches. The rebuild count did not move.
///
/// So match on `(len, log)`, which is unique across the three today, and then
/// confirm the CONTENT before handing back the table. The compare is 58-106
/// bytes -- and it is what makes a future fourth table with the same shape
/// impossible to bind to the wrong slot. A wrong ctable is a wrong bitstream,
/// not a crash, so this is checked at runtime and not merely asserted.
///
/// Outlined, as the `OnceLock` lookup it replaces was: inlined, its compare
/// grew `select_seq_table` enough to push `norm_bit_cost` out of line.
#[cfg(feature = "alloc")]
#[inline(never)]
#[cfg_attr(
    all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.default_ctable"
)]
pub(crate) fn default_ctable(norm: &[i16], log: u8) -> Option<&'static FseCTable> {
    let (table, expect): (&'static FseCTable, &[i16]) = match (norm.len(), log) {
        (36, 6) => (&DEFAULT_LL_CTABLE, &DEFAULT_LL_NORM),
        (53, 6) => (&DEFAULT_ML_CTABLE, &DEFAULT_ML_NORM),
        (29, 5) => (&DEFAULT_OF_CTABLE, &DEFAULT_OF_NORM),
        _ => return None,
    };
    if norm != expect {
        return None;
    }
    Some(table)
}

#[cfg(feature = "alloc")]
static DEFAULT_LL_CTABLE: FseCTable = FseCTable {
    table_log: 6,
    state_table: Cow::Borrowed(&PREDEF_LL_C.0),
    delta: Cow::Borrowed(&PREDEF_LL_C.1),
};
#[cfg(feature = "alloc")]
static DEFAULT_ML_CTABLE: FseCTable = FseCTable {
    table_log: 6,
    state_table: Cow::Borrowed(&PREDEF_ML_C.0),
    delta: Cow::Borrowed(&PREDEF_ML_C.1),
};
#[cfg(feature = "alloc")]
static DEFAULT_OF_CTABLE: FseCTable = FseCTable {
    table_log: 5,
    state_table: Cow::Borrowed(&PREDEF_OF_C.0),
    delta: Cow::Borrowed(&PREDEF_OF_C.1),
};
#[cfg(feature = "alloc")]
static PREDEF_LL_C: ([u16; 64], [FseCDelta; SEQ_DELTA_LEN]) =
    predefined_ctable(&DEFAULT_LL_NORM, 6);
#[cfg(feature = "alloc")]
static PREDEF_ML_C: ([u16; 64], [FseCDelta; SEQ_DELTA_LEN]) =
    predefined_ctable(&DEFAULT_ML_NORM, 6);
#[cfg(feature = "alloc")]
static PREDEF_OF_C: ([u16; 32], [FseCDelta; SEQ_DELTA_LEN]) =
    predefined_ctable(&DEFAULT_OF_NORM, 5);

/// [`fill_ctable`] for a predefined distribution, evaluated at compile time:
/// the same cumulative counts, `-1` symbols from the top down, spread, state
/// scatter and per-symbol deltas, written with `while` loops so it is a
/// `const fn`. A norm it cannot build is a compile error, not a wrong table.
#[cfg(feature = "alloc")]
const fn predefined_ctable<const N: usize>(
    norm: &[i16],
    log: u8,
) -> ([u16; N], [FseCDelta; SEQ_DELTA_LEN]) {
    assert!(N == 1 << log && norm.len() < SEQ_DELTA_LEN);
    let n = norm.len();
    let mut sym = [0u8; N];
    let mut cumul = [0u16; SEQ_DELTA_LEN + 1];
    let mut high = N - 1;
    let mut s = 0;
    while s < n {
        if norm[s] == -1 {
            cumul[s + 1] = cumul[s] + 1;
            sym[high] = s as u8;
            high -= 1;
        } else {
            assert!(norm[s] >= 0);
            cumul[s + 1] = cumul[s] + norm[s] as u16;
        }
        s += 1;
    }
    cumul[n] = (N + 1) as u16;
    let mask = N - 1;
    let step = (N >> 1) + (N >> 3) + 3;
    let mut pos = 0;
    s = 0;
    while s < n {
        let mut k = 0;
        while k < norm[s] {
            sym[pos] = s as u8;
            pos = (pos + step) & mask;
            while pos > high {
                pos = (pos + step) & mask;
            }
            k += 1;
        }
        s += 1;
    }
    let mut states = [0u16; N];
    let mut u = 0;
    while u < N {
        let c = sym[u] as usize;
        states[cumul[c] as usize] = (N + u) as u16;
        cumul[c] += 1;
        u += 1;
    }
    let log = log as u32;
    let absent = FseCDelta {
        nb: ((log + 1) << 16) - (1 << log),
        find: 0,
    };
    let mut delta = [absent; SEQ_DELTA_LEN];
    let mut total: u32 = 0;
    s = 0;
    while s < n {
        let nv = norm[s];
        if nv == -1 || nv == 1 {
            delta[s] = FseCDelta {
                nb: (log << 16) - (1 << log),
                find: total as i32 - 1,
            };
            total += 1;
        } else if nv > 1 {
            let freq = nv as u32;
            let hb = 31 - (freq - 1).leading_zeros();
            let max_bits_out = log - hb;
            delta[s] = FseCDelta {
                nb: (max_bits_out << 16).wrapping_sub(freq << max_bits_out),
                find: total as i32 - freq as i32,
            };
            total += freq;
        }
        s += 1;
    }
    (states, delta)
}

/// FSE_optimalTableLog (minus=2).
#[cfg(feature = "alloc")]
pub(crate) fn optimal_table_log(max_log: u8, src_size: usize, max_symbol: usize) -> u8 {
    if src_size <= 1 {
        return 5;
    }
    let max_bits_src = 31 - (src_size as u32 - 1).leading_zeros();
    let max_bits_src = max_bits_src.saturating_sub(2);
    let min_bits_src = 31 - (src_size as u32).leading_zeros() + 1;
    let min_bits_sym = 31 - (max_symbol as u32).leading_zeros() + 2;
    let min_bits = min_bits_src.min(min_bits_sym).max(5);
    let mut log = u32::from(max_log).min(max_bits_src).max(min_bits);
    log = log.clamp(5, 9);
    log as u8
}

/// FSE_normalizeCount (primary path + simple fallback).
///
/// The result always spends exactly `1 << table_log` slots: the format requires
/// it (an FSE table description's probabilities fill the table), and
/// `FseCTable::from_norm` cannot build anything else. Every present symbol
/// keeps at least one slot, and every absent symbol gets none. If there are
/// more present symbols than slots, there is no such distribution, and the
/// answer is `Err`, which every caller takes as "no Compressed candidate".
#[cfg(feature = "alloc")]
#[inline(always)]
#[cfg_attr(
    all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.normalize_count_into"
)]
pub(crate) fn normalize_count_into(
    count: &[u32],
    table_log: u8,
    total: u32,
    use_low_prob: bool,
    norm: &mut [i16],
) -> Result<(), Error> {
    if total == 0 || !(5..=9).contains(&table_log) || count.is_empty() {
        return Err(Error::Corruption);
    }
    // T4: the `count.is_empty()` arm above is what makes `max_sv` -- and every
    // index derived from it -- provable. `max_sv = count.len() - 1` already
    // relied on non-empty; stating it turns a latent underflow into a clean
    // error AND lets the loop below index without a check.
    debug_assert!(!count.is_empty());
    let max_sv = count.len() - 1;
    if count.contains(&total) {
        return Err(Error::Corruption);
    }
    let low_prob: i16 = if use_low_prob { -1 } else { 1 };
    let scale = 62u32 - u32::from(table_log);
    let step = (1u64 << 62) / u64::from(total.max(1));
    let v_step = 1u64 << (scale.saturating_sub(20));
    let rtb: [u64; 8] = [0, 473195, 504333, 520860, 550000, 700000, 750000, 830000];
    let norm = norm.get_mut(..=max_sv).ok_or(Error::Corruption)?;
    norm.fill(0);
    let mut still = 1i32 << table_log;
    let low_threshold = total >> table_log;
    let mut largest = 0usize;
    let mut largest_p: i16 = 0;
    // `norm` was just resized to `count.len()`, so zipping the two makes the
    // iteration bounded by construction: LLVM proves both accesses in range
    // from one length, which retires the bounds checks on `norm[s]` and lets
    // the `get_unchecked` that used to be needed for `count[s]` go with them.
    // Strictly safer than what it replaces, and one fewer `unsafe` island.
    for (s, (&c, n)) in count.iter().zip(norm.iter_mut()).enumerate() {
        if c == 0 {
            continue;
        }
        if c <= low_threshold {
            *n = low_prob;
            still -= 1;
            continue;
        }
        let mut proba = ((u64::from(c) * step) >> scale) as i16;
        if proba < 8 {
            let rest = (u64::from(c) * step) - ((proba as u64) << scale);
            // `proba < 8` is guaranteed by the branch above and `proba` comes
            // from an unsigned shift, so the clamp is a no-op -- it exists only
            // to let LLVM drop the bounds check on an 8-entry table.
            debug_assert!((0..8).contains(&proba));
            if rest > v_step * rtb[(proba as usize).min(7)] {
                proba += 1;
            }
        }
        if proba > largest_p {
            largest_p = proba;
            largest = s;
        }
        *n = proba;
        still -= i32::from(proba);
    }
    // SAFETY for the `largest` accesses here and below: `largest` starts at 0
    // and is only ever assigned `s` from the loop above, so `largest <= max_sv`,
    // and `norm` is `max_sv + 1` long. `count` is non-empty
    // by the check at entry, so `max_sv + 1 >= 1` and index 0 is valid too.
    #[allow(unsafe_code)]
    let norm_largest = || *unsafe { norm.get_unchecked(largest) };
    debug_assert!(largest < norm.len());
    if still.abs() >= i32::from(norm_largest().unsigned_abs()) / 2 && still < 0 {
        return normalize_by_table_size(count, table_log, total, largest, norm);
    }
    #[allow(unsafe_code)]
    let nl = unsafe { norm.get_unchecked_mut(largest) };
    let before = i32::from(*nl);
    let after = (before + still).max(1);
    *nl = after as i16;
    // The loop above spent `(1 << table_log) - still` slots (a "-1" takes
    // one), so this is the table's total without another pass. It is off
    // only when the clamp gives a slot to an absent symbol 0, which needs
    // every present symbol "low" and exactly `1 << table_log` of them: no
    // LL, ML, OF or weight alphabet is that large, so it is refused rather
    // than built.
    if (1i32 << table_log) - still - before.abs() + after != 1i32 << table_log {
        return Err(Error::Corruption);
    }
    debug_assert_eq!(norm_slots(norm), 1 << table_log);
    Ok(())
}

/// `normalize_count_into`'s fallback, for when correcting the largest symbol
/// alone would take too much from it: scale every count by the table size,
/// with a floor of one slot, and let the largest symbol absorb the
/// difference.
///
/// When the floors claim more slots than the largest symbol holds (a flat
/// top of common symbols over many rare ones, e.g. `[8 x 7, 1 x 8]` at log 5
/// asks for 36 of 32), clamping it to one slot used to leave the table
/// over-full. The surplus is taken back across all symbols instead. Rare on
/// real data, so it is kept out of the inlined path.
#[cfg(feature = "alloc")]
#[cold]
#[inline(never)]
#[cfg_attr(
    all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.normalize_by_table_size"
)]
fn normalize_by_table_size(
    count: &[u32],
    table_log: u8,
    total: u32,
    largest: usize,
    norm: &mut [i16],
) -> Result<(), Error> {
    norm.fill(0);
    let mut dist = 0i32;
    for (&c, w_out) in count.iter().zip(norm.iter_mut()) {
        if c == 0 {
            continue;
        }
        let w = ((u64::from(c) << table_log) / u64::from(total)).max(1) as i16;
        *w_out = w;
        dist += i32::from(w);
    }
    let leftover = (1i32 << table_log) - dist;
    let mut surplus = 0;
    if let Some(v) = norm.get_mut(largest) {
        let adjusted = i32::from(*v) + leftover;
        if adjusted >= 1 {
            *v = adjusted as i16;
        } else {
            surplus = -leftover;
        }
    }
    if surplus > 0 {
        take_back_slots(norm, count, surplus)?;
    }
    debug_assert_eq!(norm_slots(norm), 1 << table_log);
    Ok(())
}

/// Slots a normalised distribution spends: a "-1" (less than 1) takes one.
#[cfg(feature = "alloc")]
fn norm_slots(norm: &[i16]) -> i32 {
    norm.iter().map(|&n| i32::from(n.unsigned_abs())).sum()
}

/// Take `surplus` slots back from a distribution that spends too many, one
/// at a time, each from the symbol that loses the fewest bits by it.
///
/// A symbol seen `c` times in `n` of the table's `N` slots costs about
/// `c * log2(N / n)` bits. Going down to `n - 1` slots adds
/// `c * log2(n / (n - 1))`, which is `c / (n - 1/2)` to second order in
/// `1 / n`. So the next slot comes from the symbol with the smallest
/// `c / (2n - 1)`, compared in integers. Each step only raises that symbol's
/// next price, so taking the cheapest slot every time is optimal for this
/// sum of concave terms. Ties go to the lowest symbol, so the result is
/// deterministic. No symbol goes below one slot, and if every present
/// symbol is down to one, there are more symbols than slots: `Err`.
#[cfg(feature = "alloc")]
fn take_back_slots(norm: &mut [i16], count: &[u32], mut surplus: i32) -> Result<(), Error> {
    while surplus > 0 {
        let mut pick = None;
        let (mut pick_c, mut pick_d) = (0u64, 1u64);
        for (s, (&c, &n)) in count.iter().zip(norm.iter()).enumerate() {
            if n <= 1 {
                continue;
            }
            let d = 2 * n as u64 - 1;
            // c / d < pick_c / pick_d, without division.
            if pick.is_none() || u64::from(c) * pick_d < pick_c * d {
                pick = Some(s);
                (pick_c, pick_d) = (u64::from(c), d);
            }
        }
        let s = pick.ok_or(Error::Corruption)?;
        if let Some(n) = norm.get_mut(s) {
            *n -= 1;
        }
        surplus -= 1;
    }
    Ok(())
}

/// [`normalize_count_into`] with a pooled result; `ncount_and_ctable`
/// hands it back to the pool.
#[cfg(feature = "alloc")]
pub(crate) fn normalize_count(
    count: &[u32],
    table_log: u8,
    total: u32,
    use_low_prob: bool,
) -> Result<Vec<i16>, Error> {
    let mut norm = crate::scratch::pool_take(&SC_NORM);
    norm.resize(count.len(), 0i16);
    normalize_count_into(count, table_log, total, use_low_prob, &mut norm)?;
    Ok(norm)
}

/// FSE_writeNCount into `out`; returns the header's length. `out` needs
/// `2 * norm.len() + 8` bytes: a symbol adds at most 12 bits.
#[cfg_attr(
    all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.write_ncount_into"
)]
pub(crate) fn write_ncount_into(
    norm: &[i16],
    table_log: u8,
    out: &mut [u8],
) -> Result<usize, Error> {
    let mut pos = 0usize;
    let mut bit_stream: u32 = 0;
    let mut bit_count: i32 = 0;
    bit_stream |= u32::from(table_log.saturating_sub(5)) << bit_count;
    bit_count += 4;
    let table_size = 1i32 << table_log;
    let mut remaining = table_size + 1;
    let mut threshold = table_size;
    let mut nb_bits = table_log as i32 + 1;
    let mut symbol = 0usize;
    let alphabet = norm.len();
    let mut previous0 = false;

    /// The low 16 bits of `v` at `pos`.
    #[inline(always)]
    fn put16(out: &mut [u8], pos: &mut usize, v: u32) -> Result<(), Error> {
        let Some(w) = out.get_mut(*pos..*pos + 2) else {
            return Err(Error::Corruption);
        };
        w.copy_from_slice(&(v as u16).to_le_bytes());
        *pos += 2;
        Ok(())
    }

    while symbol < alphabet && remaining > 1 {
        if previous0 {
            let start = symbol;
            while symbol < alphabet && norm[symbol] == 0 {
                symbol += 1;
            }
            if symbol == alphabet {
                break;
            }
            let mut start_i = start;
            while symbol >= start_i + 24 {
                start_i += 24;
                bit_stream |= 0xFFFF << bit_count;
                put16(out, &mut pos, bit_stream)?;
                bit_stream >>= 16;
            }
            while symbol >= start_i + 3 {
                start_i += 3;
                bit_stream |= 3 << bit_count;
                bit_count += 2;
            }
            bit_stream |= ((symbol - start_i) as u32) << bit_count;
            bit_count += 2;
            if bit_count > 16 {
                put16(out, &mut pos, bit_stream)?;
                bit_stream >>= 16;
                bit_count -= 16;
            }
        }
        if symbol >= alphabet {
            break;
        }
        let mut count = i32::from(norm[symbol]);
        symbol += 1;
        let max = (2 * threshold - 1) - remaining;
        remaining -= if count < 0 { -count } else { count };
        count += 1;
        if count >= threshold {
            count += max;
        }
        bit_stream |= (count as u32) << bit_count;
        bit_count += nb_bits;
        if count < max {
            bit_count -= 1;
        }
        previous0 = count == 1;
        if remaining < 1 {
            return Err(Error::Corruption);
        }
        while remaining < threshold {
            nb_bits -= 1;
            threshold >>= 1;
        }
        if bit_count > 16 {
            put16(out, &mut pos, bit_stream)?;
            bit_stream >>= 16;
            bit_count -= 16;
        }
    }
    if remaining != 1 {
        return Err(Error::Corruption);
    }
    put16(out, &mut pos, bit_stream)?;
    let extra = ((bit_count + 7) / 8) as usize;
    Ok(pos.saturating_sub(2) + extra.max(1))
}

/// [`write_ncount_into`] into a fresh `Vec`.
#[cfg(feature = "alloc")]
pub(crate) fn write_ncount(norm: &[i16], table_log: u8) -> Result<Vec<u8>, Error> {
    let mut out = vec![0u8; 2 * norm.len() + 8];
    let n = write_ncount_into(norm, table_log, &mut out)?;
    out.truncate(n);
    Ok(out)
}

/// Two-state FSE compress of a byte slice (Huffman weights / generic).
/// Matches libzstd `FSE_compress_usingCTable` on a 64-bit `BIT_CStream`.
/// Kept as the oracle for [`compress_weights`].
#[cfg(test)]
pub(crate) fn compress_using_ctable(src: &[u8], table: &FseCTable) -> Result<Vec<u8>, Error> {
    compress_using_ctable_inner(src, table)
}

#[cfg(test)]
#[inline(always)]
fn compress_using_ctable_inner(src: &[u8], table: &FseCTable) -> Result<Vec<u8>, Error> {
    if src.len() <= 2 {
        return Err(Error::Corruption);
    }
    // T4: `i` starts at `src.len()` and EVERY access below decrements first, so
    // `i < src.len()` holds at every read. LLVM cannot follow that through the
    // unrolled 2/4-way tail, so it bounds-checked a per-SYMBOL access.
    #[inline(always)]
    #[allow(unsafe_code)]
    fn at(src: &[u8], i: usize) -> usize {
        debug_assert!(i < src.len());
        (*unsafe { src.get_unchecked(i) }) as usize
    }
    let mut bits = crate::bit::BitCStream::new();
    let mut i = src.len();
    let mut state1: u32;
    let mut state2: u32;
    if src.len() & 1 != 0 {
        i -= 1;
        state1 = table.init_state2(at(src, i));
        i -= 1;
        state2 = table.init_state2(at(src, i));
        i -= 1;
        table.encode(&mut state1, &mut bits, at(src, i));
        bits.flush();
    } else {
        i -= 1;
        state2 = table.init_state2(at(src, i));
        i -= 1;
        state1 = table.init_state2(at(src, i));
    }
    if ((src.len() - 2) & 2) != 0 {
        i -= 1;
        table.encode(&mut state2, &mut bits, at(src, i));
        i -= 1;
        table.encode(&mut state1, &mut bits, at(src, i));
        bits.flush();
    }
    while i >= 4 {
        i -= 1;
        table.encode(&mut state2, &mut bits, at(src, i));
        i -= 1;
        table.encode(&mut state1, &mut bits, at(src, i));
        i -= 1;
        table.encode(&mut state2, &mut bits, at(src, i));
        i -= 1;
        table.encode(&mut state1, &mut bits, at(src, i));
        bits.flush();
    }
    table.flush(state2, &mut bits);
    table.flush(state1, &mut bits);
    Ok(bits.close())
}

/// Bytes [`compress_weights`] may touch: a header of at most
/// `2 * 13 + 8` bytes, then 255 weights of at most 6 bits, two final states,
/// the end mark, and one 8-byte store starting inside them.
#[cfg(feature = "alloc")]
pub(crate) const WEIGHTS_MAX: usize = 1 + 34 + 194 + 8;

/// A Huffman tree's weights, FSE-coded: the NCount header and the two-state
/// stream (`FSE_compress_usingCTable`), written to `out`. Returns their
/// length. `count[w]` is how often weight `w` occurs.
///
/// The whole of it runs on the stack. It went through seven pooled or fresh
/// buffers, which cost a 100-byte message more than the coding did.
#[cfg(feature = "alloc")]
pub(crate) fn compress_weights(src: &[u8], count: &[u32], out: &mut [u8]) -> Result<usize, Error> {
    // Three variable shifts a weight: one instruction each with BMI2, three
    // micro-ops without.
    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    if crate::simd::has_bmi2() {
        crate::kreach::hit(crate::kreach::K_FSE_CTABLE);
        // SAFETY: runtime CPUID guard; identical body.
        #[allow(unsafe_code)]
        return unsafe { compress_weights_bmi2(src, count, out) };
    }
    crate::kreach::miss(crate::kreach::K_FSE_CTABLE);
    compress_weights_body(src, count, out)
}

#[cfg(all(target_arch = "x86_64", feature = "std"))]
#[target_feature(enable = "bmi2,lzcnt")]
#[allow(unsafe_code)]
unsafe fn compress_weights_bmi2(src: &[u8], count: &[u32], out: &mut [u8]) -> Result<usize, Error> {
    compress_weights_body(src, count, out)
}

#[cfg(feature = "alloc")]
#[inline(always)]
fn compress_weights_body(src: &[u8], count: &[u32], out: &mut [u8]) -> Result<usize, Error> {
    const SYMS: usize = 16;
    if src.len() <= 2 || src.len() > 255 || count.len() > SYMS || count.is_empty() {
        return Err(Error::Corruption);
    }
    let table_log = optimal_table_log(6, src.len(), count.len() - 1).min(6);
    let mut norm = [0i16; SYMS];
    let norm = norm.get_mut(..count.len()).ok_or(Error::Corruption)?;
    normalize_count_into(count, table_log, src.len() as u32, false, norm)?;
    let mut pos = write_ncount_into(norm, table_log, out)?;
    let mut states = [0u16; 64];
    let mut delta = [FseCDelta { nb: 0, find: 0 }; SYMS];
    let states = states
        .get_mut(..1usize << table_log)
        .ok_or(Error::Corruption)?;
    fill_ctable::<64, 18>(norm, table_log, states, &mut delta)?;

    // Masks are the identity: a weight is below `SYMS`, and every state index
    // of a weight the table has a probability for is below `states.len()`.
    let mask = states.len() - 1;
    let step = |state: u32, w: u8| -> (u32, u32) {
        let d = delta[usize::from(w) & (SYMS - 1)];
        let nb = state.wrapping_add(d.nb) >> 16;
        let idx = (state.wrapping_shr(nb) as i32).wrapping_add(d.find) as usize;
        (u32::from(states[idx & mask]), nb)
    };
    let init = |w: u8| -> u32 {
        let d = delta[usize::from(w) & (SYMS - 1)];
        let nb = d.nb.wrapping_add(1 << 15) >> 16;
        let value = (nb << 16).wrapping_sub(d.nb);
        let idx = (value.wrapping_shr(nb) as i32).wrapping_add(d.find) as usize;
        u32::from(states[idx & mask])
    };
    let (mut acc, mut nbits) = (0u64, 0u32);
    // At most 7 bits are left by a flush and 6 are added by a step, so one
    // flush per pair of steps is more than enough.
    macro_rules! flush {
        () => {
            out.get_mut(pos..pos + 8)
                .ok_or(Error::Corruption)?
                .copy_from_slice(&acc.to_le_bytes());
            pos += (nbits >> 3) as usize;
            acc >>= nbits & !7;
            nbits &= 7;
        };
    }
    macro_rules! put {
        ($state:ident, $w:expr) => {
            let (next, nb) = step($state, $w);
            acc |= u64::from($state & ((1u32 << (nb & 31)) - 1)) << nbits;
            nbits += nb;
            $state = next;
        };
    }
    // The last two weights only set the states. An odd count codes one more
    // by itself, so that what is left goes in pairs, `s2` first.
    let (rest, mut s1, mut s2);
    if src.len() & 1 != 0 {
        let Some((r, &[x, b, a])) = src.split_last_chunk::<3>() else {
            return Err(Error::Corruption);
        };
        rest = r;
        s1 = init(a);
        s2 = init(b);
        put!(s1, x);
    } else {
        let Some((r, &[b, a])) = src.split_last_chunk::<2>() else {
            return Err(Error::Corruption);
        };
        rest = r;
        s2 = init(a);
        s1 = init(b);
    }
    for pair in rest.rchunks_exact(2) {
        put!(s2, pair[1]);
        put!(s1, pair[0]);
        flush!();
    }
    for state in [s2, s1] {
        acc |= u64::from(state & ((1u32 << table_log) - 1)) << nbits;
        nbits += u32::from(table_log);
    }
    acc |= 1u64 << nbits;
    nbits += 1;
    flush!();
    if nbits > 0 {
        // `acc`'s low byte is already there: the 8-byte store wrote it.
        pos += 1;
    }
    let _ = acc;
    Ok(pos)
}

/// Build an NCount header + CTable from symbol counts (`max_log` 5..=9).
#[cfg(feature = "alloc")]
#[inline(always)]
pub(crate) fn ncount_and_ctable(
    count: &[u32],
    max_log: u8,
    use_low_prob: bool,
) -> Result<(Vec<u8>, FseCTable), Error> {
    let total: u32 = count.iter().sum();
    let max_sv = count
        .iter()
        .rposition(|&c| c > 0)
        .ok_or(Error::Corruption)?;
    if count[max_sv] == total {
        return Err(Error::Corruption);
    }
    let table_log = optimal_table_log(max_log, total as usize, max_sv);
    let norm = normalize_count(&count[..=max_sv], table_log, total, use_low_prob)?;
    let header = write_ncount(&norm, table_log)?;
    let ct = FseCTable::from_norm(&norm, table_log)?;
    crate::scratch::pool_give(&SC_NORM, norm);
    Ok((header, ct))
}

/// SEQ-7: [`ncount_and_ctable`] WITHOUT the table -- the NCount header, the
/// normalised counts it was written from, and their log. The caller prices
/// the candidate with [`norm_bit_cost`] and builds the table only if it wins.
///
/// Both go to the caller's buffers; returns `(symbols in norm, header length,
/// log)`.
#[cfg(test)]
#[inline(always)]
pub(crate) fn ncount_and_norm(
    count: &[u32],
    max_log: u8,
    use_low_prob: bool,
    norm: &mut [i16],
    hdr: &mut [u8],
) -> Result<(usize, usize, u8), Error> {
    let (n, table_log) = norm_and_log(count, max_log, use_low_prob, norm)?;
    let norm = norm.get(..n).ok_or(Error::Corruption)?;
    let len = write_ncount_into(norm, table_log, hdr)?;
    Ok((n, len, table_log))
}

/// `ncount_and_norm` without the header: the normalised counts (`norm[..n]`)
/// and the table log, as `(n, log)`. Enough to price a table.
#[cfg(feature = "alloc")]
#[cfg_attr(
    all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.norm_and_log"
)]
pub(crate) fn norm_and_log(
    count: &[u32],
    max_log: u8,
    use_low_prob: bool,
    norm: &mut [i16],
) -> Result<(usize, u8), Error> {
    let total: u32 = count.iter().sum();
    let max_sv = count
        .iter()
        .rposition(|&c| c > 0)
        .ok_or(Error::Corruption)?;
    if count[max_sv] == total {
        return Err(Error::Corruption);
    }
    let table_log = optimal_table_log(max_log, total as usize, max_sv);
    let norm = norm.get_mut(..=max_sv).ok_or(Error::Corruption)?;
    normalize_count_into(&count[..=max_sv], table_log, total, use_low_prob, norm)?;
    Ok((max_sv + 1, table_log))
}

/// SEQ-7: exactly `FseCTable::from_norm(norm, table_log)?.bit_cost(counts)`,
/// read off the normalised counts instead of off a built table.
///
/// `bit_cost` needs one number per symbol -- `FSE_getMaxNbBits`, the rounded
/// `deltaNbBits` -- and `from_norm` derives that from `norm[s]` and
/// `table_log` alone: `table_log` for a probability of 1 (or the low-prob
/// -1), `table_log - highbit(norm - 1)` above that, and "cannot encode" for
/// 0. The spread, the state table and the pool traffic are 60% of a
/// candidate's build and none of it reaches the price.
#[cfg(feature = "alloc")]
#[cfg_attr(
    all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.norm_bit_cost"
)]
pub(crate) fn norm_bit_cost(norm: &[i16], table_log: u8, counts: &[u32]) -> u64 {
    let log = u32::from(table_log);
    let mut c = 0u64;
    for (s, &n) in counts.iter().enumerate() {
        if n == 0 {
            continue;
        }
        let nb = match norm.get(s).copied().unwrap_or(0) {
            // libzstd ZSTD_fseBitCost: illegal when Prob[s] == 0.
            0 => return u64::MAX / 4,
            -1 | 1 => log,
            freq => log - (31 - (freq as u32 - 1).leading_zeros()),
        };
        c += u64::from(n) * u64::from(nb.max(1));
    }
    c
}

#[cfg(feature = "alloc")]
impl FseCTable {
    /// `true` if `symbol` has a usable CTable slot (C `FSE_getMaxNbBits` <= tableLog).
    ///
    /// Zero-probability slots store `deltaNbBits = ((tableLog+1)<<16) - tableSize`.
    /// A raw `>> 16` yields `tableLog` (the subtract borrows), so C rounds with
    /// `+ 0xFFFF` before the shift (`FSE_getMaxNbBits`).
    pub(crate) fn can_encode_symbol(&self, symbol: usize) -> bool {
        if self.table_log == 0 {
            return self.delta.get(symbol).map(|d| d.nb == 0).unwrap_or(false);
        }
        match self.delta.get(symbol) {
            Some(d) => ((d.nb + 0xFFFF) >> 16) <= u32::from(self.table_log),
            None => false,
        }
    }

    pub(crate) fn bit_cost(&self, counts: &[u32]) -> u64 {
        if self.table_log == 0 {
            for (s, &n) in counts.iter().enumerate() {
                if n == 0 {
                    continue;
                }
                if !self.can_encode_symbol(s) {
                    return u64::MAX / 4;
                }
            }
            return 0;
        }
        let mut c = 0u64;
        for (s, &n) in counts.iter().enumerate() {
            if n == 0 {
                continue;
            }
            if !self.can_encode_symbol(s) {
                // libzstd ZSTD_fseBitCost: Repeat is illegal when Prob[s]==0.
                return u64::MAX / 4;
            }
            let dnb = self.delta[s].nb;
            let nb = ((dnb + 0xFFFF) >> 16).max(1);
            c += u64::from(n) * u64::from(nb);
        }
        c
    }
}

/// FSE-decompress Huffman weights (two interleaved states).
///
/// TWIN RETIRED, and the note it carried was wrong about its own frequency.
/// It read "per new-table block on the literal decode path" -- but the decode
/// path stopped calling this at W39, and dictionary load stopped at the
/// small-frame work (`huffman::read_tree_tables` parses the weights once,
/// through `decompress_weights_into`). It is now TEST-ONLY: the allocating
/// oracle the `_into` decoder is held against.
/// A twin cannot pay for itself at once-per-dictionary, and this one was not
/// even trying: `decompress_weights_inner` is `#[inline(never)]`, so the twin
/// compiled to a single `jmp` to a baseline symbol and every shift in the body
/// stayed `%cl`. The real per-block path is `decompress_weights_into` below,
/// which had no twin at all -- it has one now.
#[cfg(test)]
pub(crate) fn decompress_weights(src: &[u8], max_out: usize) -> Result<(Vec<u8>, usize), Error> {
    decompress_weights_inner(src, max_out)
}

// W31 -- a recycled FSE table for the Huffman WEIGHT decoder.
//
// `read_ncount(src, 255, 6)` built a fresh table per weight decode; the
// allocation census attributed ~1,150 allocations to it. This path has no
// `BlockState` to hang a buffer on, so it uses a thread-local scratch -- the
// same pattern `huffman.rs` already uses. Handed back only on success; an
// error fails the frame anyway.
#[cfg(feature = "std")]
std::thread_local! {
    static WEIGHT_TBL: core::cell::RefCell<Option<FseTable>> =
        const { core::cell::RefCell::new(None) };
}

/// W39 -- fill a caller-owned buffer instead of returning a `Vec`.
///
/// The only decode caller (`huffman::read_table`) copies the result into its
/// own stack buffer and drops the Vec, so the allocation is pure overhead --
/// ~800 per board, one per FSE-coded weight table. Writing straight into the
/// caller's buffer removes both the allocation and the copy.
pub(crate) fn decompress_weights_into(
    dst: &mut [u8],
    src: &[u8],
    max_out: usize,
) -> Result<(usize, usize), Error> {
    let cap = max_out.min(dst.len());
    // The twin the retired one above should have been. This IS the per-block
    // literal decode path (`huffman::read_table`), and the body is a two-state
    // FSE loop -- one `table.update` plus one `br.reload()` per weight symbol,
    // both variable-shift bit reads. That is what BMI2 `shrx`/`bzhi` exist for.
    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    if crate::simd::has_bmi2() {
        crate::kreach::hit(crate::kreach::K_FSE_WEIGHTS);
        // SAFETY: runtime CPUID guard; identical body via `weights_into_body`.
        #[allow(unsafe_code)]
        return unsafe { weights_into_bmi2(dst, src, cap) };
    }
    crate::kreach::miss(crate::kreach::K_FSE_WEIGHTS);
    weights_into_inner(dst, src, cap)
}

/// The BMI2-compiled arm. Calls the `#[inline(always)]` BODY, never the
/// `#[inline(never)]` baseline arm -- a twin that calls its sibling is a `jmp`
/// thunk and does nothing at all. See the retired twin above for the shape
/// this is deliberately not.
#[cfg(all(target_arch = "x86_64", feature = "std"))]
#[target_feature(enable = "bmi2,lzcnt")]
#[allow(unsafe_code)]
unsafe fn weights_into_bmi2(
    dst: &mut [u8],
    src: &[u8],
    max_out: usize,
) -> Result<(usize, usize), Error> {
    weights_into_body(dst, src, max_out)
}

/// The BASELINE arm. Outlined so the body is generated once for non-BMI2
/// hosts rather than inlined into every caller.
#[inline(never)]
#[cfg_attr(
    all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.weights_into_inner"
)]
fn weights_into_inner(dst: &mut [u8], src: &[u8], max_out: usize) -> Result<(usize, usize), Error> {
    weights_into_body(dst, src, max_out)
}

/// The weight decode, writing symbols straight into `dst`. Mirrors
/// `decompress_weights_inner` exactly; `n_out` replaces `out.len()`.
///
/// `#[inline(always)]` is LOAD-BEARING: it is what lets each ISA arm above
/// re-generate this body under its own feature set.
#[inline(always)]
fn weights_into_body(dst: &mut [u8], src: &[u8], max_out: usize) -> Result<(usize, usize), Error> {
    // Narrow to the caller's cap ONCE, up front. Every write below is then
    // bounded by ONE length the compiler can see, so the explicit
    // `n_out >= max_out` guards and the implicit `dst[n_out]` bounds checks
    // become the same test and merge -- four guard branches instead of eight.
    // It also turns a would-be PANIC into a clean `Corruption` if a caller ever
    // passes a buffer shorter than the cap it asked for; both existing callers
    // pass 255 with a 255-byte buffer, so this is unreachable today.
    let dst = dst.get_mut(..max_out).ok_or(Error::Corruption)?;
    #[cfg(feature = "std")]
    let recycled = WEIGHT_TBL.with(|c| c.borrow_mut().take());
    #[cfg(not(feature = "std"))]
    let recycled: Option<FseTable> = None;
    let (table, n) = read_ncount_into(recycled, src, WEIGHT_MAX_SYMBOL, 6)?;
    if n >= src.len() {
        return Err(Error::Corruption);
    }
    let rest = &src[n..];
    let mut br = BitRev::new(rest)?;
    let mut s1 = table.init_state(&mut br);
    let mut s2 = table.init_state(&mut br);
    let mut n_out = 0usize;
    // Eight symbols a reload. A weight table has an accuracy log of 6 at most
    // (`read_ncount_into(.., 6)` above), so eight states read 48 bits or fewer:
    // while the word has that many, no test for its end, and no bound a symbol.
    // The loop below resumes from the identical reader state, so output and
    // errors are unchanged.
    //
    // It was four a reload and stopped 16 bytes before the end, like C's. A
    // description is 25 to 80 bytes, so much of it was left to the loop below.
    while n_out + 8 <= dst.len() {
        let _ = br.reload();
        if br.word_bits() < 48 {
            break;
        }
        let mut word = br.word();
        let mut used = 0;
        let mut next = |e: FseEntry| {
            let nb = u32::from(e.num_bits);
            let state = (e.baseline_x4 >> 2).wrapping_add((word >> 1 >> (!nb & 63)) as u16);
            word <<= nb & 63;
            used += nb;
            state
        };
        for d in dst[n_out..n_out + 8].chunks_exact_mut(2) {
            let (e1, e2) = (table.entry(s1), table.entry(s2));
            d[0] = e1.symbol;
            d[1] = e2.symbol;
            s1 = next(e1);
            s2 = next(e2);
        }
        br.skip_bits(used);
        n_out += 8;
    }
    loop {
        if n_out >= dst.len() {
            return Err(Error::Corruption);
        }
        dst[n_out] = table.entry(s1).symbol;
        n_out += 1;
        s1 = table.update(s1, &mut br)?;
        let _ = br.reload();
        if br.overflowed() {
            if n_out < dst.len() {
                dst[n_out] = table.entry(s2).symbol;
                n_out += 1;
            }
            break;
        }
        if n_out >= dst.len() {
            return Err(Error::Corruption);
        }
        dst[n_out] = table.entry(s2).symbol;
        n_out += 1;
        s2 = table.update(s2, &mut br)?;
        let _ = br.reload();
        if br.overflowed() {
            if n_out < dst.len() {
                dst[n_out] = table.entry(s1).symbol;
                n_out += 1;
            }
            break;
        }
    }
    #[cfg(feature = "std")]
    WEIGHT_TBL.with(|c| *c.borrow_mut() = Some(table));
    Ok((n_out, n + rest.len()))
}

// `#[inline(never)]`, not `always`: this decodes the Huffman weight header -- ONCE per block,
// so a call is free at that frequency -- while inlining reproduced its
// whole body at every site, and the hosts here are twinned
// (baseline / bmi2 / avx2). Same finding as `select_seq_table`, which
// shrank `write_sequences` from 12,413 to 2,216 instructions.
#[cfg(test)]
#[inline(never)]
fn decompress_weights_inner(src: &[u8], max_out: usize) -> Result<(Vec<u8>, usize), Error> {
    #[cfg(feature = "std")]
    let recycled = WEIGHT_TBL.with(|c| c.borrow_mut().take());
    #[cfg(not(feature = "std"))]
    let recycled: Option<FseTable> = None;
    let (table, n) = read_ncount_into(recycled, src, WEIGHT_MAX_SYMBOL, 6)?;
    if n >= src.len() {
        return Err(Error::Corruption);
    }
    let rest = &src[n..];
    let mut br = BitRev::new(rest)?;
    let mut s1 = table.init_state(&mut br);
    let mut s2 = table.init_state(&mut br);
    // W29 -- pre-size the weight output.
    //
    // This was `Vec::new()` grown by `push`, so a weight table of N symbols paid
    // ~log2(N) reallocations plus their copies. The loop's own guard proves the
    // bound: it errors the moment `out.len() >= max_out`, so `max_out` is an
    // exact ceiling and one allocation replaces the whole growth chain.
    let mut out = Vec::with_capacity(max_out);
    loop {
        if out.len() >= max_out {
            return Err(Error::Corruption);
        }
        out.push(table.peek_symbol(s1)? as u8);
        s1 = table.update(s1, &mut br)?;
        let _ = br.reload();
        if br.overflowed() {
            if out.len() < max_out {
                out.push(table.peek_symbol(s2)? as u8);
            }
            break;
        }
        if out.len() >= max_out {
            return Err(Error::Corruption);
        }
        out.push(table.peek_symbol(s2)? as u8);
        s2 = table.update(s2, &mut br)?;
        let _ = br.reload();
        if br.overflowed() {
            if out.len() < max_out {
                out.push(table.peek_symbol(s1)? as u8);
            }
            break;
        }
    }
    // W31: hand the table back for the next weight decode.
    #[cfg(feature = "std")]
    WEIGHT_TBL.with(|c| *c.borrow_mut() = Some(table));
    Ok((out, n + rest.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SEC-05: the packed `u32` must carry the FIELDS, on any byte order. A
    /// native load fails this on big-endian (run it under Miri on s390x):
    /// `fse_symbol` would read `baseline`'s low byte.
    #[test]
    fn entry_u32_packs_the_fields() {
        let e = FseEntry {
            baseline_x4: 0x1234 << 2,
            symbol: 0x23,
            num_bits: 7,
        };
        let t = FseTable {
            decode: alloc::vec![e; 2],
            accuracy_log: 1,
        };
        let w = t.view().entry_u32(1);
        assert_eq!(fse_baseline(w), 0x1234);
        assert_eq!(fse_symbol(w), 0x23);
        assert_eq!(fse_nbits(w), 7);
    }

    /// The compile-time predefined tables must equal the runtime build, entry
    /// for entry -- `from_norm` is the oracle.
    #[test]
    fn predefined_tables_match_runtime_build() {
        for (got, want) in [
            (&PREDEF_LL[..], default_ll().unwrap()),
            (&PREDEF_ML[..], default_ml().unwrap()),
            (&PREDEF_OF[..], default_of().unwrap()),
        ] {
            assert_eq!(got.len(), want.decode.len());
            assert_eq!(1usize << want.accuracy_log, got.len());
            for (i, (g, w)) in got.iter().zip(&want.decode).enumerate() {
                assert_eq!(
                    (g.baseline_x4, g.symbol, g.num_bits),
                    (w.baseline_x4, w.symbol, w.num_bits),
                    "entry {i}"
                );
            }
        }
    }

    #[test]
    fn default_ll_matches_rfc_appendix() {
        let t = default_ll().unwrap();
        assert_eq!(t.accuracy_log, 6);
        assert_eq!(t.decode.len(), 64);
        // RFC 8878 Appendix A.1 (skip the duplicated header row).
        assert_eq!(t.decode[0].symbol & !SHORT, 0);
        assert_eq!(t.decode[0].num_bits, 4);
        assert_eq!(t.decode[0].baseline_x4, 0);
        assert_eq!(t.decode[1].symbol & !SHORT, 0);
        assert_eq!(t.decode[1].num_bits, 4);
        assert_eq!(t.decode[1].baseline_x4, 4 * 16);
        assert_eq!(t.decode[63].symbol, 32);
        assert_eq!(t.decode[63].num_bits, 6);
        assert_eq!(
            core::mem::size_of::<FseEntry>(),
            4,
            "C FSE_decode_t is 4 bytes"
        );
    }

    #[test]
    fn ncount_roundtrip_default_ll() {
        let bytes = write_ncount(&DEFAULT_LL_NORM, 6).unwrap();
        let (t, n) = read_ncount(&bytes, 35, 9).unwrap();
        assert!(
            n > 0 && n <= bytes.len(),
            "consumed={n} len={}",
            bytes.len()
        );
        assert_eq!(t.accuracy_log, 6);
        assert_eq!(t.decode.len(), 64);
        assert_eq!(t.decode[0].symbol & !SHORT, 0);
    }

    #[test]
    fn fse_custom_table_symbol_roundtrip() {
        let mut count = [0u32; 36];
        count[0] = 10;
        count[1] = 5;
        count[4] = 3;
        let (hdr, ct) = ncount_and_ctable(&count, 9, true).expect("ncount");
        let (dt, n) = read_ncount(&hdr, 35, 9).expect("read");
        assert_eq!(n, hdr.len());
        let syms = [0u8, 1, 4, 0, 1, 0, 4, 0, 1, 0];
        let mut bits = crate::bit::BitCStream::new();
        let last = *syms.last().unwrap();
        let mut st = ct.init_state2(last as usize);
        bits.flush();
        for &s in syms.iter().rev().skip(1) {
            ct.encode(&mut st, &mut bits, s as usize);
            bits.flush();
        }
        ct.flush(st, &mut bits);
        let stream = bits.close();
        let mut br = crate::bit::BitRev::new(&stream).expect("bitrev");
        let mut ds = dt.init_state(&mut br);
        let mut out = Vec::new();
        for i in 0..syms.len() {
            out.push(dt.peek_symbol(ds).unwrap() as u8 & !SHORT);
            if i + 1 != syms.len() {
                ds = dt.update(ds, &mut br).unwrap();
            }
        }
        assert_eq!(out, syms);
    }

    /// The parser one bit at a time, in the RFC's order and with its state.
    fn parse_as_the_format_tells_it(
        src: &[u8],
        max_symbol: usize,
        max_log: u8,
    ) -> Option<(Vec<i16>, u8, usize)> {
        let mut bytes = src[..src.len().min(256)].to_vec();
        bytes.resize(bytes.len().max(8), 0);
        let peek = |pos: usize, n: usize| {
            (pos + n <= bytes.len() * 8).then(|| {
                (0..n).fold(0i32, |v, i| {
                    let b = pos + i;
                    v | i32::from(bytes[b / 8] >> (b % 8) & 1) << i
                })
            })
        };
        if src.is_empty() {
            return None;
        }
        let log = peek(0, 4)? as u8 + 5;
        if log > max_log {
            return None;
        }
        let (mut norm, mut pos) = (Vec::new(), 4);
        let (mut remaining, mut threshold) = ((1i32 << log) + 1, 1i32 << log);
        let mut bits = log as usize + 1;
        while remaining > 1 && norm.len() <= max_symbol {
            let max = 2 * threshold - 1 - remaining;
            let v = peek(pos, bits)?;
            let count = if v & (threshold - 1) < max {
                pos += bits - 1;
                v & (threshold - 1)
            } else {
                pos += bits;
                if v >= threshold {
                    v - max
                } else {
                    v
                }
            } - 1;
            remaining -= count.abs();
            norm.push(count as i16);
            while remaining < threshold && threshold > 1 {
                threshold /= 2;
                bits -= 1;
            }
            if count == 0 && norm.len() <= max_symbol {
                loop {
                    let more = peek(pos, 2)?;
                    pos += 2;
                    norm.extend((0..more).map(|_| 0i16));
                    if more < 3 {
                        break;
                    }
                }
                if norm.len() > max_symbol {
                    return None;
                }
            }
        }
        // "There must be two or more symbols with non-zero probabilities."
        let present = norm.iter().filter(|&&c| c != 0).count();
        (remaining == 1 && present >= 2).then(|| (norm, log, pos.div_ceil(8).min(src.len())))
    }

    #[test]
    fn table_descriptions_parse_as_the_format_says() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let (mut good, mut bad) = (0, 0);
        let rounds = if cfg!(miri) { 200 } else { 200_000 };
        for round in 0..rounds {
            let len = match round % 4 {
                0 => 1 + next() as usize % 8,
                1 => 250 + next() as usize % 20,
                _ => 1 + next() as usize % 60,
            };
            // Runs of zeros and of ones, so that every kind of field comes up.
            let mut src: Vec<u8> = (0..len)
                .map(|_| match next() % 8 {
                    0 => 0,
                    1 => 0xFF,
                    _ => next() as u8,
                })
                .collect();
            let (max_symbol, max_log) = [(35, 9), (52, 9), (31, 8), (255, 6)][next() as usize % 4];
            if round % 8 != 0 {
                src[0] = src[0] & 0xF0 | (next() % (u64::from(max_log) - 4)) as u8;
            }
            let mut norm = [0i16; 256];
            let new = parse_ncount_into(&mut norm, &src, max_symbol, max_log);
            match parse_as_the_format_tells_it(&src, max_symbol, max_log) {
                Some((want, log, used)) => {
                    assert_eq!(new, Ok((want.len(), log, used)), "{src:?}");
                    assert_eq!(norm[..want.len()], want[..], "{src:?}");
                    good += 1;
                }
                None => {
                    assert_eq!(new, Err(Error::Corruption), "{src:?}");
                    bad += 1;
                }
            }
        }
        assert!(
            good > rounds / 20 && bad > rounds / 20,
            "{good} good, {bad} bad"
        );
    }

    /// The builder as RFC 8878 4.1.1 describes it: spread, then number.
    fn build_as_the_format_tells_it(
        decode: &mut Vec<FseEntry>,
        norm: &[i16],
        accuracy_log: u8,
        kind: Kind,
    ) -> Result<(), Error> {
        if !(5..=9).contains(&accuracy_log) {
            return Err(Error::Corruption);
        }
        let table_size = 1usize << accuracy_log;
        decode.clear();
        crate::grow::grow(decode, table_size)?;
        decode.resize(
            table_size,
            FseEntry {
                baseline_x4: 0,
                symbol: 0,
                num_bits: 0,
            },
        );
        // Indexed by the symbol BYTE as written ([`SHORT`] included). A symbol
        // outside the norm counts from 0 and is rejected in the final pass.
        if norm.len() > 256 {
            return Err(Error::Corruption);
        }
        let mut symbol_next = [0u16; 256];
        let mut high_threshold = table_size - 1;

        for (s, &p) in norm.iter().enumerate() {
            let sym = kind.marked(s as u8);
            if p == -1 {
                decode[high_threshold].symbol = sym;
                // Below 0 when every symbol is "less than one": then none is
                // left to spread.
                high_threshold = high_threshold.wrapping_sub(1);
                symbol_next[usize::from(sym)] = 1;
            } else if p > 0 {
                symbol_next[usize::from(sym)] = p as u16;
            }
        }

        let mask = table_size - 1;
        let step = (table_size >> 1) + (table_size >> 3) + 3;
        let mut position = 0usize;
        for (s, &p) in norm.iter().enumerate() {
            let sym = kind.marked(s as u8);
            for _ in 0..p.max(0) {
                decode[position].symbol = sym;
                position = (position + step) & mask;
                while position > high_threshold {
                    position = (position + step) & mask;
                }
            }
        }

        for item in decode.iter_mut() {
            let next = &mut symbol_next[usize::from(item.symbol)];
            let next_state = *next;
            *next = next_state.wrapping_add(1);
            if next_state == 0 {
                return Err(Error::Corruption);
            }
            let hb = 31 - (next_state as u32).leading_zeros();
            if hb > u32::from(accuracy_log) {
                return Err(Error::Corruption);
            }
            let nb = u32::from(accuracy_log) - hb;
            let baseline = ((u32::from(next_state) << nb) - table_size as u32) as u16;
            // `entry` marks a short code again, which changes nothing.
            *item = kind.entry(item.symbol, nb as u8, baseline);
        }

        Ok(())
    }

    /// Every log and kind, with and without "less than one" symbols, and
    /// counts that do not add up.
    #[test]
    fn one_pass_build_matches_the_spread() {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut below = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        let (mut good, mut bad) = (0, 0);
        let rounds = if cfg!(miri) { 60 } else { 6_000 };
        for round in 0..rounds {
            let log = 5 + below(5) as u8;
            let kinds = [
                (Kind::LitLen, 36),
                (Kind::MatchLen, 53),
                (Kind::Offset, 32),
                (Kind::Plain, 256),
            ];
            let (kind, symbols) = kinds[below(4)];
            let mut norm = vec![0i16; 1 + below(symbols)];
            let (mut left, few) = (1i32 << log, 1 + below(40));
            while left > 0 {
                let s = below(norm.len());
                if norm[s] == 0 && round % 3 != 0 && below(3) == 0 {
                    norm[s] = -1;
                    left -= 1;
                } else if norm[s] >= 0 {
                    let n = (1 + below(1 + (1 << log) / few) as i32).min(left);
                    norm[s] += n as i16;
                    left -= n;
                } else if norm.iter().all(|&p| p < 0) {
                    break;
                }
            }
            if round % 16 == 0 {
                let s = below(norm.len());
                norm[s] += 1 + below(3) as i16;
            }
            let (mut a, mut b) = (Vec::new(), Vec::new());
            let sum: i32 = norm.iter().map(|&p| i32::from(p).abs()).sum();
            let new = FseTable::from_norm_buf(&mut a, &norm, log, kind);
            if sum != 1 << log {
                assert!(new.is_err(), "{norm:?}");
                bad += 1;
                continue;
            }
            let old = build_as_the_format_tells_it(&mut b, &norm, log, kind);
            assert_eq!(new.is_ok(), old.is_ok(), "log {log} {norm:?}");
            let bytes = |t: &[FseEntry]| -> Vec<(u8, u8, u16)> {
                t.iter()
                    .map(|e| (e.num_bits, e.symbol, e.baseline_x4))
                    .collect()
            };
            if new.is_ok() {
                assert_eq!(bytes(&a), bytes(&b), "log {log} {norm:?}");
                good += 1;
            }
        }
        assert!(good > rounds * 2 / 3 && bad > rounds / 60, "{good} {bad}");
    }

    #[test]
    fn ncount_roundtrip_default_of() {
        let bytes = write_ncount(&DEFAULT_OF_NORM, 5).unwrap();
        let (t, _) = read_ncount(&bytes, 31, 8).unwrap();
        assert_eq!(t.accuracy_log, 5);
        // An offset entry: the code is in the first byte.
        assert_eq!(t.decode[0].num_bits, 0);
    }

    fn assert_init_state2_matches_dtable(ct: &FseCTable, dt: &FseTable, max_sym: usize) {
        let offsets = max_sym == 28;
        for s in 0..=max_sym {
            if !ct.can_encode_symbol(s) {
                continue;
            }
            let st = ct.init_state2(s);
            let mut bits = crate::bit::BitCStream::new();
            ct.flush(st, &mut bits);
            let stream = bits.close();
            let mut br = crate::bit::BitRev::new(&stream).unwrap();
            let ds = dt.init_state(&mut br);
            let e = dt.entry(ds);
            let got = usize::from(if offsets {
                e.num_bits
            } else {
                e.symbol & !SHORT
            });
            assert_eq!(
                got, s,
                "init_state2({s}) peeks as {got} table_log={}",
                ct.table_log
            );
        }
    }

    #[test]
    fn predefined_ctables_match_the_runtime_build() {
        for (norm, log) in [
            (&DEFAULT_LL_NORM[..], 6),
            (&DEFAULT_ML_NORM[..], 6),
            (&DEFAULT_OF_NORM[..], 5),
        ] {
            let built = FseCTable::from_norm(norm, log).unwrap();
            let fixed = default_ctable(norm, log).unwrap();
            assert_eq!(fixed.table_log, built.table_log);
            assert_eq!(&*fixed.state_table, &*built.state_table, "log {log}");
            assert_eq!(fixed.delta.len(), built.delta.len());
            for (s, (a, b)) in fixed.delta.iter().zip(built.delta.iter()).enumerate() {
                assert_eq!((a.nb, a.find), (b.nb, b.find), "log {log} symbol {s}");
            }
            // Cloning a static table shares it rather than allocating.
            let c = fixed.clone();
            assert!(matches!(c.state_table, Cow::Borrowed(_)));
            assert!(matches!(c.delta, Cow::Borrowed(_)));
        }
        // Any other norm of the same shape is refused, so the caller builds it.
        let mut other = DEFAULT_LL_NORM;
        other[0] -= 1;
        other[1] += 1;
        assert!(default_ctable(&other, 6).is_none());
        assert!(default_ctable(&DEFAULT_LL_NORM, 5).is_none());
    }

    #[test]
    fn init_state2_matches_dtable_defaults() {
        let ll_c = default_ll_ctable().unwrap();
        let ll_d = default_ll().unwrap();
        assert_init_state2_matches_dtable(&ll_c, &ll_d, 35);
        let ml_c = default_ml_ctable().unwrap();
        let ml_d = default_ml().unwrap();
        assert_init_state2_matches_dtable(&ml_c, &ml_d, 52);
        let of_c = default_of_ctable().unwrap();
        let of_d = default_of().unwrap();
        assert_init_state2_matches_dtable(&of_c, &of_d, 28);
    }

    #[test]
    fn init_state2_matches_dtable_compressed() {
        let mut count = [0u32; 36];
        count[0] = 20;
        count[1] = 8;
        count[2] = 5;
        count[4] = 2;
        count[16] = 1;
        let (hdr, ct) = ncount_and_ctable(&count, 9, false).unwrap();
        let (dt, _) = read_ncount(&hdr, 35, 9).unwrap();
        assert_init_state2_matches_dtable(&ct, &dt, 16);
        assert!(!ct.can_encode_symbol(3));
        assert!(ct.can_encode_symbol(4));
        let mut buf = count;
        buf[4] -= 1;
        let (hdr2, ct2) = ncount_and_ctable(&buf, 9, false).unwrap();
        let (dt2, _) = read_ncount(&hdr2, 35, 9).unwrap();
        assert_init_state2_matches_dtable(&ct2, &dt2, 16);
    }

    #[test]
    fn bit_cost_rejects_zero_prob_and_missing_symbol() {
        let mut count = [0u32; 8];
        count[0] = 10;
        count[1] = 5;
        count[2] = 3;
        let (_, ct) = ncount_and_ctable(&count, 9, false).expect("ncount");
        let mut ok = [0u32; 8];
        ok[0] = 4;
        ok[1] = 4;
        assert!(ct.bit_cost(&ok) < u64::MAX / 4);
        let mut missing = [0u32; 8];
        missing[0] = 3;
        missing[7] = 1;
        assert_eq!(ct.bit_cost(&missing), u64::MAX / 4);
        let mut zero_prob = [0u32; 8];
        zero_prob[4] = 1;
        assert_eq!(ct.bit_cost(&zero_prob), u64::MAX / 4);
        assert!(ct.can_encode_symbol(0));
        assert!(!ct.can_encode_symbol(4));
        assert!(!ct.can_encode_symbol(7));
    }

    #[test]
    fn last_symbol_init_only_roundtrips_when_in_table() {
        let mut count = [0u32; 36];
        count[0] = 10;
        count[1] = 5;
        count[4] = 3;
        let mut buf = count;
        if buf[4] > 1 {
            buf[4] -= 1;
        }
        let (hdr, ct) = ncount_and_ctable(&buf, 9, false).expect("ncount");
        assert!(ct.can_encode_symbol(4));
        let (dt, n) = read_ncount(&hdr, 35, 9).expect("read");
        assert_eq!(n, hdr.len());
        let syms = [0u8, 1, 0, 1, 0, 0, 1, 0, 4];
        let mut bits = crate::bit::BitCStream::new();
        let last = *syms.last().unwrap();
        let mut st = ct.init_state2(last as usize);
        bits.flush();
        for &s in syms.iter().rev().skip(1) {
            ct.encode(&mut st, &mut bits, s as usize);
            bits.flush();
        }
        ct.flush(st, &mut bits);
        let stream = bits.close();
        let mut br = crate::bit::BitRev::new(&stream).expect("bitrev");
        let mut ds = dt.init_state(&mut br);
        let mut out = Vec::new();
        for i in 0..syms.len() {
            out.push(dt.peek_symbol(ds).unwrap() as u8 & !SHORT);
            if i + 1 != syms.len() {
                ds = dt.update(ds, &mut br).unwrap();
            }
        }
        assert_eq!(out, syms);
    }

    /// SEQ-7: the price read off the normalised counts must be the price the
    /// built table gives -- for the histogram the table was built from, for
    /// the same histogram with one more of a symbol (the sequence coder
    /// builds from `counts - last` and prices `counts`), and for a histogram
    /// holding a symbol the table gave no probability (both must say "cannot
    /// encode"). Every alphabet and log the sequence coder uses, with and
    /// without low-probability symbols.
    /// `compress_weights` is the header and stream that the general writers
    /// made for a tree's weights, byte for byte, and it decodes to them.
    #[test]
    fn compress_weights_matches_the_general_writers() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let (mut coded, mut refused) = (0u32, 0u32);
        let rounds = if cfg!(miri) { 100 } else { 40_000 };
        for round in 0..rounds {
            let n = 3 + (next() % 253) as usize;
            let kinds = 1 + next() % 12;
            let skew = next() % 40;
            let mut w: Vec<u8> = (0..n)
                .map(|_| {
                    if next() % 40 < skew {
                        0
                    } else {
                        (next() % kinds) as u8
                    }
                })
                .collect();
            if round % 7 == 0 {
                // All one weight but for a single other.
                w.fill((kinds % 12) as u8);
                w[(next() % n as u64) as usize] = (next() % 12) as u8;
            }
            let top = usize::from(*w.iter().max().unwrap());
            let mut count = vec![0u32; top + 1];
            for &v in &w {
                count[usize::from(v)] += 1;
            }
            if count.contains(&(n as u32)) {
                refused += 1;
                continue; // one weight throughout: the caller refuses it
            }
            let log = optimal_table_log(6, n, top).min(6);
            let norm = normalize_count(&count, log, n as u32, false).unwrap();
            let mut want = write_ncount(&norm, log).unwrap();
            let ct = FseCTable::from_norm(&norm, log).unwrap();
            want.extend_from_slice(&compress_using_ctable(&w, &ct).unwrap());
            // Whatever the buffer held before must not show.
            let mut out = [0xA5u8; WEIGHTS_MAX - 1];
            let len = compress_weights(&w, &count, &mut out).unwrap();
            assert_eq!(&out[..len], &want[..], "round {round} n {n}");
            let mut plain = [0x5Au8; WEIGHTS_MAX - 1];
            assert_eq!(compress_weights_body(&w, &count, &mut plain).unwrap(), len);
            assert_eq!(&plain[..len], &want[..], "baseline, round {round} n {n}");
            let mut back = [0u8; 256];
            let (m, _) = decompress_weights_into(&mut back, &out[..len], 255).unwrap();
            assert_eq!(&back[..m], &w[..], "round {round} n {n}");
            coded += 1;
        }
        assert!(coded > 0 && (cfg!(miri) || refused > 0));
    }

    #[test]
    fn norm_bit_cost_matches_built_table() {
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let mut checked = 0u32;
        let mut refused = 0u32;
        for round in 0..4000u32 {
            let (alphabet, max_log) = [(36usize, 9u8), (32, 8), (53, 9)][round as usize % 3];
            let mut count = vec![0u32; alphabet];
            // From two live symbols to all of them, flat to steeply skewed.
            let live = 2 + (next() as usize) % (alphabet - 1);
            let skew = 1 + (next() % 12) as u32;
            for _ in 0..live {
                let sym = (next() as usize) % alphabet;
                count[sym] += 1 + ((next() % 4000) as u32 >> (next() as u32 % skew));
            }
            let use_low = round % 2 == 0;
            let (mut norm, mut hdr) = ([0i16; 64], [0u8; 128]);
            let Ok((n, _, table_log)) =
                ncount_and_norm(&count, max_log, use_low, &mut norm, &mut hdr)
            else {
                continue; // a single live symbol: RLE, never priced
            };
            let norm = &norm[..n];
            let ct = FseCTable::from_norm(norm, table_log).expect("table");
            assert_eq!(
                norm_bit_cost(norm, table_log, &count),
                ct.bit_cost(&count),
                "round {round} log {table_log}"
            );
            let mut plus = count.clone();
            let bump = plus.iter().position(|&c| c > 0).unwrap();
            plus[bump] += 1;
            assert_eq!(norm_bit_cost(norm, table_log, &plus), ct.bit_cost(&plus));
            checked += 1;
            if let Some(absent) = count.iter().position(|&c| c == 0) {
                let mut other = count.clone();
                other[absent] = 3;
                let want = ct.bit_cost(&other);
                assert_eq!(want, u64::MAX / 4);
                assert_eq!(norm_bit_cost(norm, table_log, &other), want);
                refused += 1;
            }
        }
        assert!(checked > 3000 && refused > 1000, "{checked} {refused}");
    }
    /// NZ: `[8 x 7, 1 x 8]` (64 sequences, so log 5) used to normalise to
    /// `[1, 4 x 6, 1 x 8]`, 33 slots of 32. The fallback's floors of one slot
    /// asked for 36, and the largest symbol had only 3 to give back.
    /// `from_norm` refused the result, so the encoder silently dropped the
    /// Compressed candidate.
    #[test]
    fn fallback_flat_top_fills_the_table_exactly() {
        let mut count = [8u32; 15];
        count[7..].fill(1);
        let total: u32 = count.iter().sum();
        let log = optimal_table_log(9, total as usize, count.len() - 1);
        assert_eq!((total, log), (64, 5));
        for use_low in [false, true] {
            let mut buf = [0i16; 64];
            let norm = &mut buf[..count.len()];
            normalize_count_into(&count, log, total, use_low, norm).expect("normalise");
            assert_eq!(norm[..], [3, 3, 3, 3, 4, 4, 4, 1, 1, 1, 1, 1, 1, 1, 1]);
            let hdr = write_ncount(norm, log).expect("header");
            let (table, used) = read_ncount(&hdr, 35, 9).expect("description parses");
            assert_eq!((table.accuracy_log, used), (5, hdr.len()));
            FseCTable::from_norm(norm, log).expect("table");
        }
    }

    /// NZ: flat tops over rare symbols, at the table logs the encoder really
    /// uses (`optimal_table_log` lowers them by sequence count). Every
    /// distribution must fill its table exactly, keep every present symbol
    /// and build. 0.5.6 over-filled at every LL, ML and OF log from 64
    /// sequences up.
    #[test]
    fn normalised_tables_always_fill_exactly() {
        let mut checked = 0u32;
        for (max_sv, max_log) in [(35usize, 9u8), (52, 9), (31, 8)] {
            for total in [
                20u32, 31, 40, 63, 64, 100, 200, 512, 513, 700, 1024, 1025, 1500, 2048, 2049, 3000,
            ] {
                for k in 1..=16usize {
                    for tiny in [1u32, 2, 4] {
                        for z in (0..=max_sv + 1 - k).step_by(3) {
                            let Some(rest) = total.checked_sub(z as u32 * tiny) else {
                                continue;
                            };
                            if rest < 2 * k as u32 || k + z < 2 {
                                continue;
                            }
                            let mut count = alloc::vec![0u32; max_sv + 1];
                            for (i, c) in count.iter_mut().take(k).enumerate() {
                                *c = rest / k as u32 + u32::from((i as u32) < rest % k as u32);
                            }
                            count[k..k + z].fill(tiny);
                            let last = count.iter().rposition(|&c| c > 0).unwrap();
                            let count = &count[..=last];
                            let t: u32 = count.iter().sum();
                            let log = optimal_table_log(max_log, t as usize, last);
                            for use_low in [false, true] {
                                let mut buf = [0i16; 64];
                                let norm = &mut buf[..count.len()];
                                normalize_count_into(count, log, t, use_low, norm)
                                    .expect("feasible");
                                assert_eq!(norm_slots(norm), 1 << log, "{count:?} log {log}");
                                for (&c, &n) in count.iter().zip(norm.iter()) {
                                    assert_eq!(c == 0, n == 0, "{count:?} log {log}");
                                }
                                FseCTable::from_norm(norm, log).expect("table");
                                checked += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(checked > 10_000, "{checked}");
    }

    /// A description may give every offset code "less than 1": 32 of them
    /// at log 5 fill the table exactly, and libzstd accepts it (in a
    /// dictionary, for one). A check on the sum must count each "-1" as
    /// one slot.
    #[test]
    fn all_less_than_one_fills_the_table() {
        let norm = [-1i16; 32];
        assert_eq!(norm_slots(&norm), 32);
        FseCTable::from_norm(&norm, 5).expect("encode table");
        FseTable::from_norm(&norm, 5, Kind::Offset).expect("decode table");
        let hdr = write_ncount(&norm, 5).expect("header");
        let (table, used) = read_ncount(&hdr, 31, 8).expect("description parses");
        assert_eq!((table.accuracy_log, used), (5, hdr.len()));
    }
}
