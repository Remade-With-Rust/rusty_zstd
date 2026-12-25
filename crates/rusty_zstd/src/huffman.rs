//! Huffman tree description and stream decode (RFC 8878 section 4.2).

use crate::bit::{BitRev, SeqBits};
use crate::error::Error;
use crate::fse;
use crate::hufasm::{self, Wide};

#[cfg(all(feature = "alloc", test))]
use alloc::vec;
#[cfg(feature = "alloc")]
use alloc::vec::Vec;

const MAX_BITS: u8 = 11;
/// C `HUF_DECODER_FAST_TABLELOG`. X1/X2 DTables are stretched to this so the
/// fast 4X2 loop can index with `bits >> 53`.
const FAST_TABLELOG: u8 = 11;

#[derive(Clone, Debug)]
pub(crate) struct HuffmanTable {
    /// `1 << max_bits` entries: low 8 = symbol, high 8 = nbits. X1 oracle.
    table: Vec<u16>,
    /// C `HUF_DEltX2`: `seq16 | nbits<<16 | length<<24`. length is 1 or 2.
    table_x2: Vec<u32>,
    max_bits: u8,
    /// Instead of the other two, where there is one: every section is then
    /// decoded with it.
    wide: Wide,
}

/// Which tables to decode a section with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tables {
    X1,
    /// X1 and X2.
    X2,
    /// `hufasm.rs`, with so many bits of index.
    Wide(u8),
}

/// The quickest tables for a section, their build included.
pub(crate) fn tables_for(dst_size: usize, src_size: usize) -> Tables {
    if let Some(bits) = hufasm::width(dst_size, src_size) {
        Tables::Wide(bits)
    } else if want_x2(dst_size, src_size) {
        Tables::X2
    } else {
        Tables::X1
    }
}

/// N13 probe: `[calls, sum of n, sum of n^2]` for n present symbols.
/// n^2 was the work proxy of the old tree merge ((n-1) adaptive sorts and
/// `Vec::remove(0)` memmoves). The in-place builder is linear after a radix
/// sort, so n now measures the work; n^2 stays so older boards compare.
#[cfg(feature = "profile")]
pub static N13_STATS: [crate::census64::AtomicU64; 3] = [
    crate::census64::AtomicU64::new(0),
    crate::census64::AtomicU64::new(0),
    crate::census64::AtomicU64::new(0),
];
/// Read and clear the N13 probe.
#[cfg(feature = "profile")]
pub fn take_n13_stats() -> [u64; 3] {
    use core::sync::atomic::Ordering;
    [
        N13_STATS[0].swap(0, Ordering::Relaxed),
        N13_STATS[1].swap(0, Ordering::Relaxed),
        N13_STATS[2].swap(0, Ordering::Relaxed),
    ]
}

/// N2 instrument: `[X2 tables BUILT, X2 tables actually USED]`.
///
/// N1's entire value is this ratio. `x2_from_x1_into` runs on every Huffman
/// table build -- 2,048 x u32 (8 KiB) through a data-dependent gather -- but the
/// result is only read when `use_x2` passes. Harvest before writing the lazy
/// build; the same discipline the 64-byte copy tier followed, where the
/// histogram chose the width and the mean would have chosen wrong.
#[cfg(feature = "profile")]
/// `fast_4x2` outcomes: [bailed, succeeded].
#[cfg(feature = "profile")]
pub static F4X2_ARM: [crate::census64::AtomicU64; 2] = [
    crate::census64::AtomicU64::new(0),
    crate::census64::AtomicU64::new(0),
];

/// Read and clear the `fast_4x2` outcome census.
#[cfg(feature = "profile")]
pub fn take_f4x2_arm() -> (u64, u64) {
    use core::sync::atomic::Ordering;
    (
        F4X2_ARM[0].swap(0, Ordering::Relaxed),
        F4X2_ARM[1].swap(0, Ordering::Relaxed),
    )
}

/// Sections that took `decode_4x`'s X1 arm.
#[cfg(feature = "profile")]
pub static X4_X1_CALLS: crate::census64::AtomicU64 = crate::census64::AtomicU64::new(0);

/// Sections that took `decode_4x`'s X2 arm.
///
/// A SEPARATE COUNTER because the doc line here used to read "the x2 arm is
/// `X2_STATS[1]`" and that was not true: `X2_STATS[1]` is incremented by BOTH
/// `decode_stream` (the ONE-stream path) and `decode_4x_inner` (the FOUR-stream
/// path). The two sites are different decisions, so the ratio
/// `X4_X1_CALLS / X2_STATS[1]` has a denominator containing sections the
/// numerator can never count -- it understates the 4-stream X1 share by
/// however many 1-stream X2 sections the run happened to contain.
///
/// This matters because that ratio is the evidence `decode_4x_x1`'s
/// "OUTLINED, on a census" note rests on, and a conflated counter cannot
/// support it in either direction.
#[cfg(feature = "profile")]
pub static X4_X2_CALLS: crate::census64::AtomicU64 = crate::census64::AtomicU64::new(0);

/// Read and clear the X1-arm count.
#[cfg(feature = "profile")]
pub fn take_x4_x1_calls() -> u64 {
    X4_X1_CALLS.swap(0, core::sync::atomic::Ordering::Relaxed)
}

/// Read and clear the 4-stream arm split: `(x1, x2)`. Both counters are
/// incremented at exactly one site each, so this ratio is readable.
#[cfg(feature = "profile")]
pub fn take_x4_arms() -> (u64, u64) {
    use core::sync::atomic::Ordering;
    (
        X4_X1_CALLS.swap(0, Ordering::Relaxed),
        X4_X2_CALLS.swap(0, Ordering::Relaxed),
    )
}

#[cfg(feature = "profile")]
pub static X2_STATS: [crate::census64::AtomicU64; 2] = [
    crate::census64::AtomicU64::new(0),
    crate::census64::AtomicU64::new(0),
];
/// Read and clear the N2 instrument: `(builds, uses)`.
#[cfg(feature = "profile")]
pub fn take_x2_stats() -> (u64, u64) {
    use core::sync::atomic::Ordering;
    (
        X2_STATS[0].swap(0, Ordering::Relaxed),
        X2_STATS[1].swap(0, Ordering::Relaxed),
    )
}

/// X2 tables built LATE by `HuffmanTable::ensure_x2` (a treeless section
/// reusing an X1-only table). Also counted in `X2_STATS[0]`.
#[cfg(feature = "profile")]
pub static X2_LAZY_FILLS: crate::census64::AtomicU64 = crate::census64::AtomicU64::new(0);

/// Read and clear `X2_LAZY_FILLS`.
#[cfg(feature = "profile")]
pub fn take_x2_lazy_fills() -> u64 {
    X2_LAZY_FILLS.swap(0, core::sync::atomic::Ordering::Relaxed)
}

impl HuffmanTable {
    #[inline(always)]
    pub(crate) fn decode_stream(&self, src: &[u8], dst: &mut [u8]) -> Result<(), Error> {
        if dst.is_empty() {
            // No symbol to decode, but RFC 8878 4.2.2 still wants the stream
            // "entirely and exactly consumed": its final-bit flag and nothing
            // else. This returned `Ok` unread, so a one-stream section of 0
            // literals took any stream, where libzstd refuses one with bits
            // left over.
            return if BitRev::new(src)?.finished_exactly() {
                Ok(())
            } else {
                Err(Error::Corruption)
            };
        }
        if self.wide.ready() {
            return self.wide.decode1(src, dst);
        }
        let mut br = BitRev::new(src)?;
        if self.use_x2(dst.len(), src.len()) {
            #[cfg(feature = "profile")]
            X2_STATS[1].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            self.decode_into_x2(&mut br, dst)
        } else {
            self.decode_into_x1(&mut br, dst)
        }
    }

    /// Per-symbol reload + look + read. Oracle for the unroll / skip_bits path.
    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn decode_stream_scalar(&self, src: &[u8], dst: &mut [u8]) -> Result<(), Error> {
        if dst.is_empty() {
            return Ok(());
        }
        let mut br = BitRev::new(src)?;
        let max = u32::from(self.max_bits);
        let dt = self.table.as_slice();
        // Required by `decode_one`/`write_x2`: `saturating_sub` would turn an
        // empty table into `mask == 0` and then index it. Checked once per call.
        if dt.is_empty() {
            return Err(Error::Corruption);
        }
        let mask = dt.len() - 1;
        for slot in dst.iter_mut() {
            let _ = br.reload();
            let e = dt[br.look_bits(max) as usize & mask];
            let nbits = (e >> 8) as u8;
            if nbits == 0 {
                return Err(Error::Corruption);
            }
            br.read_bits(u32::from(nbits));
            *slot = e as u8;
        }
        Ok(())
    }

    /// SAFETY for the lookup below (and the same argument serves `write_x2`):
    /// `mask` is `dt.len() - 1` and every DTable is built `1 << table_log`
    /// entries -- a non-empty power of two -- so `idx & mask < dt.len()`. The
    /// callers check `dt.is_empty()` once per call, because `saturating_sub`
    /// would otherwise turn an empty table into `mask == 0` and index it.
    ///
    /// This runs once per LITERAL, which is why it is worth proving: it was 7 of
    /// the 63 bounds checks on the Huffman decode path.
    #[inline(always)]
    #[allow(unsafe_code)]
    fn decode_one(br: &mut BitRev<'_>, dt: &[u16], mask: usize, max: u32) -> Result<u8, Error> {
        debug_assert!(!dt.is_empty() && dt.len().is_power_of_two() && mask == dt.len() - 1);
        let e = *unsafe { dt.get_unchecked(br.look_bits_fast(max) as usize & mask) };
        let nbits = (e >> 8) as u8;
        if nbits == 0 {
            return Err(Error::Corruption);
        }
        br.skip_bits(u32::from(nbits));
        Ok(e as u8)
    }

    fn use_x2(&self, dst_size: usize, src_size: usize) -> bool {
        self.table_x2.len() == self.table.len() && select_x2(dst_size, src_size)
    }

    /// Build the X2 table now, if this table was read without it.
    ///
    /// A treeless literals section (type 3) reuses the previous block's table,
    /// which `read_table` may have built X1-only because ITS section was too
    /// small for X2. This fills it in with exactly the two steps
    /// `table_from_weights(.., want_x2 = true)` runs, so a section decodes with
    /// the same tables it would have had when X2 was always built.
    ///
    /// Both buffers grow BEFORE either is taken: the decode loops index the
    /// table unchecked, so an allocation failure must not leave it empty for a
    /// caller that decodes again after the error.
    pub(crate) fn ensure_x2(&mut self) -> Result<(), Error> {
        if !self.table_x2.is_empty() && self.table_x2.len() == self.table.len() {
            return Ok(());
        }
        let want = self.table.len().max(1usize << FAST_TABLELOG);
        let have = self.table.len();
        crate::grow::grow(&mut self.table, want - have)?;
        self.table_x2.clear();
        crate::grow::grow(&mut self.table_x2, want)?;
        let (table, table_log) = upsample_dtable(core::mem::take(&mut self.table), self.max_bits);
        #[cfg(feature = "profile")]
        {
            X2_STATS[0].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            X2_LAZY_FILLS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        self.table_x2 = x2_from_x1_into(core::mem::take(&mut self.table_x2), &table, table_log);
        self.table = table;
        self.max_bits = table_log;
        Ok(())
    }

    /// Have the tables for a treeless section, which reuses an earlier one's
    /// or a dictionary's.
    pub(crate) fn ensure(&mut self, tables: Tables, dst_size: usize) -> Result<(), Error> {
        match tables {
            _ if self.wide.ready() => Ok(()),
            Tables::X1 => Ok(()),
            Tables::X2 => self.ensure_x2(),
            // X2 costs nothing here if it is there already.
            Tables::Wide(_) if !self.table_x2.is_empty() && dst_size < WIDE_OVER_X2 => Ok(()),
            Tables::Wide(bits) => {
                let mut weights = [0u8; 256];
                let mut at = 0usize;
                while let Some(&e) = self.table.get(at) {
                    let nb = (e >> 8) as u8;
                    if nb == 0 || nb > self.max_bits {
                        return Err(Error::Corruption);
                    }
                    weights[usize::from(e as u8)] = self.max_bits + 1 - nb;
                    at += 1 << (self.max_bits - nb);
                }
                match self.wide.build(&weights, 256, self.max_bits, bits) {
                    // The tables that are here can decode it too.
                    Err(crate::grow::ALLOC_FAILED) => Ok(()),
                    r => r,
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn wide(&self) -> &Wide {
        &self.wide
    }

    /// Fallible `Clone`, for the per-frame copy of a dictionary's table.
    pub(crate) fn try_clone(&self) -> Result<Self, Error> {
        Ok(Self {
            table: crate::grow::try_to_vec(&self.table)?,
            table_x2: crate::grow::try_to_vec(&self.table_x2)?,
            max_bits: self.max_bits,
            // A dictionary's table has none: it does not know its sections.
            wide: Wide::NONE,
        })
    }

    /// The heap memory of its tables.
    #[cfg(feature = "std")]
    pub(crate) fn heap_bytes(&self) -> usize {
        2 * self.table.capacity() + 4 * self.table_x2.capacity() + self.wide.heap_bytes()
    }

    /// [`Self::try_clone`] into an earlier table's allocations, when there is one.
    pub(crate) fn try_clone_into(&self, donor: Option<Self>) -> Result<Self, Error> {
        let Some(mut d) = donor else {
            return self.try_clone();
        };
        d.table.clear();
        crate::grow::grow(&mut d.table, self.table.len())?;
        d.table.extend_from_slice(&self.table);
        d.table_x2.clear();
        crate::grow::grow(&mut d.table_x2, self.table_x2.len())?;
        d.table_x2.extend_from_slice(&self.table_x2);
        d.max_bits = self.max_bits;
        // As `try_clone`: a dictionary's table has no wide table. The donor's,
        // built for an earlier frame's tree, would otherwise decode this one.
        d.wide.clear();
        Ok(d)
    }

    // `#[inline(never)]`, not `always`. `decode_4x_inner` calls this at EIGHT
    // sites (four streams, on both the `fast_4x2` tail path and the fallback),
    // and that function has THREE twins -- so the body existed ~24 times. It
    // runs once per STREAM, not per symbol: the per-symbol loop is INSIDE it,
    // so the call is amortised over the whole tail it decodes.
    #[inline(never)]
    fn decode_into_x1(&self, br: &mut BitRev<'_>, dst: &mut [u8]) -> Result<(), Error> {
        let max = u32::from(self.max_bits);
        let dt = self.table.as_slice();
        // Required by `decode_one`/`write_x2`: `saturating_sub` would turn an
        // empty table into `mask == 0` and then index it. Checked once per call.
        if dt.is_empty() {
            return Err(Error::Corruption);
        }
        let mask = dt.len() - 1;
        let n = dst.len();
        let mut i = 0usize;
        // The loop guard is `i + 5 <= n`, so `i + 4 <= n - 1`: all five writes
        // are in range by the condition that admitted the iteration.
        // D12 REVERTED -- same reason as D9.
        while i + 5 <= n {
            let _ = br.reload();
            debug_assert!(i + 4 < n);
            for k in 0..5 {
                let v = Self::decode_one(br, dt, mask, max)?;
                #[allow(unsafe_code)]
                unsafe {
                    *dst.get_unchecked_mut(i + k) = v;
                }
            }
            i += 5;
        }
        while i < n {
            let _ = br.reload();
            dst[i] = Self::decode_one(br, dt, mask, max)?;
            i += 1;
        }
        // SEC-03: every stream -- single, and each of the four (fast path and
        // fallback alike) -- finishes here, so this is the one end-of-stream
        // check for X1. Once per stream.
        if !br.finished_exactly() {
            return Err(Error::Corruption);
        }
        Ok(())
    }

    /// C `HUF_decodeStreamX2`: one peek can emit 1 or 2 symbols.
    // `#[inline(never)]`, not `always`. `decode_4x_inner` calls this at EIGHT
    // sites (four streams, on both the `fast_4x2` tail path and the fallback),
    // and that function has THREE twins -- so the body existed ~24 times. It
    // runs once per STREAM, not per symbol: the per-symbol loop is INSIDE it,
    // so the call is amortised over the whole tail it decodes.
    #[inline(never)]
    fn decode_into_x2(&self, br: &mut BitRev<'_>, dst: &mut [u8]) -> Result<(), Error> {
        let max = u32::from(self.max_bits);
        let dt = self.table_x2.as_slice();
        // Required by `decode_one`/`write_x2`: `saturating_sub` would turn an
        // empty table into `mask == 0` and then index it. Checked once per call.
        if dt.is_empty() {
            return Err(Error::Corruption);
        }
        let mask = dt.len() - 1;
        let n = dst.len();
        let mut i = 0usize;
        while i + 10 <= n {
            let _ = br.reload();
            i += Self::write_x2(br, dt, mask, max, dst, i);
            i += Self::write_x2(br, dt, mask, max, dst, i);
            i += Self::write_x2(br, dt, mask, max, dst, i);
            i += Self::write_x2(br, dt, mask, max, dst, i);
            i += Self::write_x2(br, dt, mask, max, dst, i);
        }
        while i + 2 <= n {
            let _ = br.reload();
            i += Self::write_x2(br, dt, mask, max, dst, i);
        }
        while i < n {
            let _ = br.reload();
            dst[i] = Self::decode_one(
                br,
                self.table.as_slice(),
                self.table.len().saturating_sub(1),
                max,
            )?;
            i += 1;
        }
        // SEC-03: the X2 twin of `decode_into_x1`'s end-of-stream check.
        if !br.finished_exactly() {
            return Err(Error::Corruption);
        }
        Ok(())
    }

    /// Peek X2, skip `nbits`, write 2 bytes (C memcpy of `sequence`). Advance by `length`.
    /// Caller: `i + 2 <= dst.len()`. A length-1 extra byte is overwritten by the next write
    /// or by the X1 tail.
    #[inline(always)]
    fn write_x2(
        br: &mut BitRev<'_>,
        dt: &[u32],
        mask: usize,
        max: u32,
        dst: &mut [u8],
        i: usize,
    ) -> usize {
        // SAFETY: same masked-table argument as `decode_one`. For the two
        // output bytes, every caller advances `i` under a `i + 10 <= dst.len()`
        // loop guard and emits at most 5 symbols of 2 bytes per stream per pass,
        // so `i <= dst.len() - 2` at every write -- that 10-byte headroom is
        // exactly what the guard reserves.
        debug_assert!(!dt.is_empty() && mask == dt.len() - 1);
        debug_assert!(i + 1 < dst.len());
        #[allow(unsafe_code)]
        let e = *unsafe { dt.get_unchecked(br.look_bits_fast(max) as usize & mask) };
        debug_assert!(((e >> 16) & 0xff) != 0);
        br.skip_bits((e >> 16) & 0xff);
        #[allow(unsafe_code)]
        unsafe {
            *dst.get_unchecked_mut(i) = e as u8;
            *dst.get_unchecked_mut(i + 1) = (e >> 8) as u8;
        }
        (e >> 24) as usize
    }

    /// C `HUF_decompress4X2`: four readers, X2 DTable, independent output cursors.
    /// Sequential 4x `decode_stream` is the oracle (`decode_4x_matches_sequential`).
    pub(crate) fn decode_4x(
        &self,
        s0: &[u8],
        s1: &[u8],
        s2: &[u8],
        s3: &[u8],
        d0: &mut [u8],
        d1: &mut [u8],
        d2: &mut [u8],
        d3: &mut [u8],
    ) -> Result<(), Error> {
        // SIMD-4 AVX2 ARM RETIRED. It was chosen by a 17-twin sweep as the one
        // meaningful avx2 win (6,436 -> 6,311, **-125**) and at the right
        // frequency -- per literal byte, not per block. Both halves of that
        // have since stopped being true, and the emitted asm says so:
        //
        //   decode_4x_bmi2   702 instrs   36 BMI2 ops   0 ymm   0 VEX
        //   decode_4x_avx2   702 instrs   36 BMI2 ops   0 ymm   0 VEX
        //
        // Identical -- the avx2 arm emits **zero** VEX instructions now. Its
        // 83 VEX ops lived in `decode_4x_x1` and the post-`fast_4x2` ladder,
        // both of which are now outlined shared symbols on their own censuses
        // (1.55% and 0.00% of sections). The vectorisable code left the body,
        // so the twin that was compiled to vectorise it has nothing to do.
        //
        // The BMI2 arm below STAYS: 36 real ISA ops in 702 instructions, on
        // the per-literal-byte path. That one earns its place.
        //
        // (`hufasm.rs`, first in line below, is another matter: written for AVX2
        // and BMI2, and it asks for both.)
        //
        // The retired guard tested `has_avx2() && has_bmi2()` deliberately --
        // a twin compiled with avx2 but dispatched on bmi2 alone would execute
        // VEX on Skylake Pentium/Celeron parts that ship BMI2 with AVX2 fused
        // off. With the arm gone that hazard goes with it.
        if self.wide.ready() {
            crate::kreach::hit(crate::kreach::K_HUF_WIDE);
            return self.wide.decode4([s0, s1, s2, s3], [d0, d1, d2, d3]);
        }
        if hufasm::takes(d0.len() + d1.len() + d2.len() + d3.len()) {
            crate::kreach::miss(crate::kreach::K_HUF_WIDE);
        }
        #[cfg(all(target_arch = "x86_64", feature = "std"))]
        if crate::simd::has_bmi2() {
            crate::kreach::hit(crate::kreach::K_HUF_DEC4X);
            // SAFETY: guarded by runtime CPUID; the body is identical.
            #[allow(unsafe_code)]
            return unsafe { self.decode_4x_bmi2(s0, s1, s2, s3, d0, d1, d2, d3) };
        }
        crate::kreach::miss(crate::kreach::K_HUF_DEC4X);
        self.decode_4x_inner::<false>(s0, s1, s2, s3, d0, d1, d2, d3)
    }

    // ATTRIBUTE HIJACK, repaired. Retiring the AVX2 arm deleted its `fn` line
    // and body but left its attribute block above the doc comment below, so
    // `#[target_feature(enable = "avx2,...")]` re-parented onto the BMI2 twin:
    // a function compiled with AVX2 enabled, dispatched on `has_bmi2()` alone.
    // That is verbatim the hazard the retirement note two screens up says went
    // away with the arm -- VEX on a Skylake Pentium/Celeron that ships BMI2
    // with AVX2 fused off. It did not go away; it moved. No test can see this
    // (the twin is byte-identical to its sibling on any host that runs the
    // suite) and the census reads vex=0 only because LLVM declined the
    // opportunity, not because it lacked it.

    /// The BMI2-compiled twin of `decode_4x_inner`.
    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    #[target_feature(enable = "bmi2,lzcnt")]
    #[allow(clippy::too_many_arguments)]
    #[allow(unsafe_code)]
    unsafe fn decode_4x_bmi2(
        &self,
        s0: &[u8],
        s1: &[u8],
        s2: &[u8],
        s3: &[u8],
        d0: &mut [u8],
        d1: &mut [u8],
        d2: &mut [u8],
        d3: &mut [u8],
    ) -> Result<(), Error> {
        self.decode_4x_inner::<true>(s0, s1, s2, s3, d0, d1, d2, d3)
    }

    /// `BMI2` is a CONST, not a runtime flag: the arm selection below folds at
    /// compile time, so each of the two monomorphisations contains only its own
    /// call. It exists because a `#[target_feature]` function cannot be inlined
    /// into a baseline caller (Law 1), so the ONLY way to get BMI2 into an
    /// outlined helper is to call a different symbol -- and the choice of which
    /// has to be made where the ISA is already known.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn decode_4x_inner<const BMI2: bool>(
        &self,
        s0: &[u8],
        s1: &[u8],
        s2: &[u8],
        s3: &[u8],
        d0: &mut [u8],
        d1: &mut [u8],
        d2: &mut [u8],
        d3: &mut [u8],
    ) -> Result<(), Error> {
        if s0.is_empty() || s1.is_empty() || s2.is_empty() || s3.is_empty() {
            return Err(Error::Corruption);
        }
        let dst_size = d0.len() + d1.len() + d2.len() + d3.len();
        let src_size = s0.len() + s1.len() + s2.len() + s3.len();
        if !self.use_x2(dst_size, src_size) {
            // PATH CENSUS: `X2_STATS[1]` counts the x2 arm below; nothing
            // counted this one, so the x1/x2 split -- which decides whether
            // `decode_4x_x1`'s share of three ISA twins is code anyone runs --
            // was unmeasurable. `X4_X1_CALLS` closes that.
            #[cfg(feature = "profile")]
            X4_X1_CALLS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            #[cfg(all(target_arch = "x86_64", feature = "std"))]
            if BMI2 {
                crate::kreach::hit(crate::kreach::K_HUF_DEC4X1);
                // SAFETY: `BMI2 == true` is reached only from `decode_4x_bmi2`,
                // which is itself entered under the `has_bmi2()` CPUID guard and
                // carries the same `#[target_feature]` set.
                #[allow(unsafe_code)]
                return unsafe { self.decode_4x_x1_bmi2(s0, s1, s2, s3, d0, d1, d2, d3) };
            }
            crate::kreach::miss(crate::kreach::K_HUF_DEC4X1);
            return self.decode_4x_x1(s0, s1, s2, s3, d0, d1, d2, d3);
        }
        // N2: the 4-stream X2 use. Instrumenting only the 1-stream site read
        // zero and would have "confirmed" N1 for the wrong reason.
        //
        // `X4_X2_CALLS` is the ARM counter; `X2_STATS[1]` stays because other
        // readers use it, but it is shared with `decode_stream`'s 1-stream site
        // and therefore cannot express this arm's share on its own.
        #[cfg(feature = "profile")]
        X4_X2_CALLS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        #[cfg(feature = "profile")]
        X2_STATS[1].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let fast = self.fast_4x2(s0, s1, s2, s3, d0, d1, d2, d3)?;
        #[cfg(feature = "profile")]
        F4X2_ARM[usize::from(fast.is_some())].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if let Some(st) = fast {
            let mut b0 = BitRev::from_window(s0, st.ip0, st.c0)?;
            let mut b1 = BitRev::from_window(s1, st.ip1, st.c1)?;
            let mut b2 = BitRev::from_window(s2, st.ip2, st.c2)?;
            let mut b3 = BitRev::from_window(s3, st.ip3, st.c3)?;
            // D17: four bounds checks and their panic pads, on the HOT path --
            // `fast_4x2` succeeds on 100% of x2 sections, so every 4-stream
            // literals section lands here. `st.opN <= dN.len()` holds by
            // construction (`fast_4x2` advances `opN` only under a
            // `.min(dN.len().saturating_sub(opN) / 10)` guard) but the value
            // reaches this scope through the `Fast4x2` struct, where LLVM
            // cannot follow it.
            //
            // `get_mut` states the bound as a branch instead of a panic -- and
            // makes the decoder RETURN on a violation rather than unwind, which
            // is the better contract for parsing untrusted input regardless of
            // the instruction count.
            let (t0, t1, t2, t3) = match (
                d0.get_mut(st.op0..),
                d1.get_mut(st.op1..),
                d2.get_mut(st.op2..),
                d3.get_mut(st.op3..),
            ) {
                (Some(a), Some(b), Some(c), Some(d)) => (a, b, c, d),
                _ => return Err(Error::Corruption),
            };
            self.decode_into_x2(&mut b0, t0)?;
            self.decode_into_x2(&mut b1, t1)?;
            self.decode_into_x2(&mut b2, t2)?;
            self.decode_into_x2(&mut b3, t3)?;
            return Ok(());
        }
        // COLD FALLBACK, on a census: `fast_4x2` returned `Some` on **509 of
        // 509** x2 sections over five Silesia corpora at L1/L3/L9/L19 -- it
        // did not bail once. Everything below it (four `BitRev::new`, the
        // dtable setup and the 20-way unrolled `write_x2` ladder) was
        // `#[inline(always)]` into all THREE ISA twins for a path that never
        // ran on the board. It stays correct and reachable -- an adversarial
        // stream can still land here -- it just no longer costs three copies.
        self.decode_4x_x2_slow(s0, s1, s2, s3, d0, d1, d2, d3)
    }

    /// The non-pipelined X2 ladder: `decode_4x_inner`'s fallback when
    /// `fast_4x2` declines. See the census at the call site.
    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn decode_4x_x2_slow(
        &self,
        s0: &[u8],
        s1: &[u8],
        s2: &[u8],
        s3: &[u8],
        d0: &mut [u8],
        d1: &mut [u8],
        d2: &mut [u8],
        d3: &mut [u8],
    ) -> Result<(), Error> {
        // E1-E3 REFUTED, recorded: routing this arm's `BitRev::new` (x4),
        // `reload` (x4) and `write_x2` (x4) through single `#[cold]`
        // `#[inline(never)]` wrappers -- four expansions of each becoming one
        // -- measured **+32** crate-wide.
        //
        // The arm did shrink, 587 -> 502. The three wrappers cost 117
        // (bitrev 50, reload 41, write_x2 26), and 117 > 85. Each wrapper
        // carries its own prologue, epilogue and argument shuffling, and at
        // four sites that overhead exceeds three saved expansions of bodies
        // this small.
        //
        // The rule this adds to the outlining law: **(copies - 1) x body must
        // beat the wrapper's own frame.** For a 200-instruction body at 48
        // copies (`fast_finder_epilogue`) that is trivially true; for a
        // 40-line helper at four copies it is not. Outlining has a floor.
        let mut b0 = BitRev::new(s0)?;
        let mut b1 = BitRev::new(s1)?;
        let mut b2 = BitRev::new(s2)?;
        let mut b3 = BitRev::new(s3)?;
        // D10 REFUTED, and the corpus gate is why this note exists.
        //
        // I deleted the interleaved ladder here, arguing the four
        // `decode_into_x2` calls below were "the general per-stream decoder,
        // correct from index 0" and that per-stream decoding must be
        // byte-identical because the four streams are independent. The 173
        // unit tests PASSED. `simdparity` came back **DIFFERS** on the
        // 144-pair corpus.
        //
        // The argument was wrong somewhere real -- the ladder and
        // `decode_into_x2` do not consume the bitstream identically -- and no
        // amount of reasoning about stream independence substitutes for the
        // gate. Restored verbatim. Do not retry without first proving the
        // equivalence against the corpus, not against the unit suite.
        let max = u32::from(self.max_bits);
        let dt = self.table_x2.as_slice();
        if dt.is_empty() {
            return Err(Error::Corruption);
        }
        let mask = dt.len() - 1;
        let mut i0 = 0usize;
        let mut i1 = 0usize;
        let mut i2 = 0usize;
        let mut i3 = 0usize;
        while i0 + 10 <= d0.len()
            && i1 + 10 <= d1.len()
            && i2 + 10 <= d2.len()
            && i3 + 10 <= d3.len()
        {
            let _ = b0.reload();
            let _ = b1.reload();
            let _ = b2.reload();
            let _ = b3.reload();
            for _ in 0..5 {
                i0 += Self::write_x2(&mut b0, dt, mask, max, d0, i0);
                i1 += Self::write_x2(&mut b1, dt, mask, max, d1, i1);
                i2 += Self::write_x2(&mut b2, dt, mask, max, d2, i2);
                i3 += Self::write_x2(&mut b3, dt, mask, max, d3, i3);
            }
        }
        // D18: same as D17 one screen up -- `iN <= dN.len()` holds by the loop
        // guard (`iN + 10 <= dN.len()` to enter, advancing by at most 10), but
        // the four `&mut dN[iN..]` slices each carried a bounds test and a
        // panic pad. `get_mut` states the bound as a branch and returns
        // `Corruption` instead of unwinding.
        let (t0, t1, t2, t3) = match (
            d0.get_mut(i0..),
            d1.get_mut(i1..),
            d2.get_mut(i2..),
            d3.get_mut(i3..),
        ) {
            (Some(a), Some(b), Some(c), Some(d)) => (a, b, c, d),
            _ => return Err(Error::Corruption),
        };
        self.decode_into_x2(&mut b0, t0)?;
        self.decode_into_x2(&mut b1, t1)?;
        self.decode_into_x2(&mut b2, t2)?;
        self.decode_into_x2(&mut b3, t3)?;
        Ok(())
    }

    /// C `HUF_decompress4X2_usingDTable_internal_fast_c_loop`.
    /// Left-justified container, peek `bits >> 53` (tableLog=11), reload via CTZ.
    /// `None` = use the BIT_DStream X2 loop (short streams / not 64-bit).
    #[inline(always)]
    fn fast_4x2(
        &self,
        s0: &[u8],
        s1: &[u8],
        s2: &[u8],
        s3: &[u8],
        d0: &mut [u8],
        d1: &mut [u8],
        d2: &mut [u8],
        d3: &mut [u8],
    ) -> Result<Option<Fast4x2>, Error> {
        if !cfg!(target_pointer_width = "64") {
            return Ok(None);
        }
        if self.max_bits != FAST_TABLELOG || self.table_x2.len() != 1 << FAST_TABLELOG {
            return Ok(None);
        }
        if s0.len() < 8 || s1.len() < 8 || s2.len() < 8 || s3.len() < 8 {
            return Ok(None);
        }
        let dt = self.table_x2.as_slice();
        let mut ip0 = s0.len() - 8;
        let mut ip1 = s1.len() - 8;
        let mut ip2 = s2.len() - 8;
        let mut ip3 = s3.len() - 8;
        let mut bits0 = init_fast_dstream(s0, ip0);
        let mut bits1 = init_fast_dstream(s1, ip1);
        let mut bits2 = init_fast_dstream(s2, ip2);
        let mut bits3 = init_fast_dstream(s3, ip3);
        let mut op0 = 0usize;
        let mut op1 = 0usize;
        let mut op2 = 0usize;
        let mut op3 = 0usize;
        loop {
            let mut iters = ip0 / 7;
            iters = iters.min(ip1 / 7).min(ip2 / 7).min(ip3 / 7);
            iters = iters
                .min(d0.len().saturating_sub(op0) / 10)
                .min(d1.len().saturating_sub(op1) / 10)
                .min(d2.len().saturating_sub(op2) / 10)
                .min(d3.len().saturating_sub(op3) / 10);
            if iters == 0 {
                break;
            }
            let olimit = op3 + iters * 5;
            while op3 < olimit {
                // 5 X2 symbols from streams 0..=2 (stream 3 during reload).
                x2_fast_sym(&mut bits0, &mut op0, d0, dt);
                x2_fast_sym(&mut bits1, &mut op1, d1, dt);
                x2_fast_sym(&mut bits2, &mut op2, d2, dt);
                x2_fast_sym(&mut bits0, &mut op0, d0, dt);
                x2_fast_sym(&mut bits1, &mut op1, d1, dt);
                x2_fast_sym(&mut bits2, &mut op2, d2, dt);
                x2_fast_sym(&mut bits0, &mut op0, d0, dt);
                x2_fast_sym(&mut bits1, &mut op1, d1, dt);
                x2_fast_sym(&mut bits2, &mut op2, d2, dt);
                x2_fast_sym(&mut bits0, &mut op0, d0, dt);
                x2_fast_sym(&mut bits1, &mut op1, d1, dt);
                x2_fast_sym(&mut bits2, &mut op2, d2, dt);
                x2_fast_sym(&mut bits0, &mut op0, d0, dt);
                x2_fast_sym(&mut bits1, &mut op1, d1, dt);
                x2_fast_sym(&mut bits2, &mut op2, d2, dt);
                x2_fast_sym(&mut bits3, &mut op3, d3, dt);
                x2_fast_sym(&mut bits3, &mut op3, d3, dt);
                reload_fast(&mut bits0, &mut ip0, s0);
                x2_fast_sym(&mut bits3, &mut op3, d3, dt);
                reload_fast(&mut bits1, &mut ip1, s1);
                x2_fast_sym(&mut bits3, &mut op3, d3, dt);
                reload_fast(&mut bits2, &mut ip2, s2);
                x2_fast_sym(&mut bits3, &mut op3, d3, dt);
                reload_fast(&mut bits3, &mut ip3, s3);
            }
        }
        Ok(Some(Fast4x2 {
            op0,
            op1,
            op2,
            op3,
            ip0,
            ip1,
            ip2,
            ip3,
            c0: bits0.trailing_zeros(),
            c1: bits1.trailing_zeros(),
            c2: bits2.trailing_zeros(),
            c3: bits3.trailing_zeros(),
        }))
    }

    /// OUTLINED, on a census. `decode_4x`'s two arms are not equal: over five
    /// Silesia corpora at L1/L3/L9/L19, `use_x2` sent **509 of 517 literals
    /// sections (98.45%) to the X2 arm and 8 (1.55%) here**. This body was
    /// `#[inline(always)]` and therefore stamped into all THREE ISA twins
    /// (`decode_4x`, `_bmi2`, `_avx2`) for a path that runs on one section in
    /// sixty-five.
    ///
    /// The trade is stated rather than assumed: as one shared symbol this arm
    /// loses `shrx`/`lzcnt` on its bit reader. It keeps them for 1.55% of
    /// sections at a cost of two full copies of the body -- the same shape as
    /// `copy_literals_cold` and `count_match_sub8` elsewhere in this campaign.
    /// The X2 arm, which serves the other 98.45%, is untouched and still
    /// compiled into every twin.
    ///
    /// NEUTRAL, recorded: adding `#[cold]` here measured **+3** and was
    /// reverted. The body's cost is the explicit `for k in 0..4`, which LLVM
    /// fully unrolls on its own regardless of the hint. Contrast
    /// `decode_4x_x2_slow`, where rolling the hand-written 5x4 ladder back up
    /// gave -399 -- the win was removing the SOURCE unroll, not the hint.
    ///
    /// CENSUS CORRECTED, 2026-08-27. The "1.55% / one section in sixty-five"
    /// figure above is STALE, and it is the entire basis of the trade this
    /// doc-block describes. Re-measured with `x1arm.rs` over twelve Silesia
    /// corpora at L1/L3/L9/L19:
    ///
    /// ```text
    /// cap  1 MiB    x1=110  x2=292   x1_share 27.36%
    /// cap 16 MiB    x1=1004 x2=3044  x1_share 24.80%
    /// ```
    ///
    /// One section in FOUR, not one in sixty-five -- stable across a 16x change
    /// in input size, and rising with level (6.97% at L1 to 38.72% at L19).
    ///
    /// The old number could not have been read correctly even in principle: it
    /// was taken as `X4_X1_CALLS / X2_STATS[1]`, and `X2_STATS[1]` is
    /// incremented by BOTH this function's caller and `decode_stream`'s
    /// one-stream path, so its denominator contains sections the numerator can
    /// never count. `X4_X2_CALLS` now counts this arm's sibling at exactly one
    /// site, which is what makes the ratio above readable.
    ///
    /// So the arm stays OUTLINED (that trade was about I-cache and is
    /// unaffected) but it no longer runs at baseline ISA beneath a BMI2 caller:
    /// 532 instructions of duplicated body converting 20 variable shifts is
    /// 26.6 per op, which clears the ~40 screen comfortably, and it now earns
    /// that on a quarter of sections rather than one in sixty-five.
    #[inline(never)]
    fn decode_4x_x1(
        &self,
        s0: &[u8],
        s1: &[u8],
        s2: &[u8],
        s3: &[u8],
        d0: &mut [u8],
        d1: &mut [u8],
        d2: &mut [u8],
        d3: &mut [u8],
    ) -> Result<(), Error> {
        self.decode_4x_x1_body(s0, s1, s2, s3, d0, d1, d2, d3)
    }

    /// The BMI2-compiled arm of `decode_4x_x1`. Calls the `#[inline(always)]`
    /// BODY, never the baseline sibling -- a twin that calls its sibling is a
    /// `jmp` thunk and does nothing at all.
    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    #[target_feature(enable = "bmi2,lzcnt")]
    #[allow(clippy::too_many_arguments)]
    #[allow(unsafe_code)]
    #[inline(never)]
    unsafe fn decode_4x_x1_bmi2(
        &self,
        s0: &[u8],
        s1: &[u8],
        s2: &[u8],
        s3: &[u8],
        d0: &mut [u8],
        d1: &mut [u8],
        d2: &mut [u8],
        d3: &mut [u8],
    ) -> Result<(), Error> {
        self.decode_4x_x1_body(s0, s1, s2, s3, d0, d1, d2, d3)
    }

    /// `#[inline(always)]` is LOAD-BEARING: it is what lets each ISA arm above
    /// re-generate this body under its own feature set.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn decode_4x_x1_body(
        &self,
        s0: &[u8],
        s1: &[u8],
        s2: &[u8],
        s3: &[u8],
        d0: &mut [u8],
        d1: &mut [u8],
        d2: &mut [u8],
        d3: &mut [u8],
    ) -> Result<(), Error> {
        let mut b0 = BitRev::new(s0)?;
        let mut b1 = BitRev::new(s1)?;
        let mut b2 = BitRev::new(s2)?;
        let mut b3 = BitRev::new(s3)?;
        let max = u32::from(self.max_bits);
        let dt = self.table.as_slice();
        // Required by `decode_one`/`write_x2`: `saturating_sub` would turn an
        // empty table into `mask == 0` and then index it. Checked once per call.
        if dt.is_empty() {
            return Err(Error::Corruption);
        }
        let mask = dt.len() - 1;
        let n = d0.len().min(d1.len()).min(d2.len()).min(d3.len());
        let mut i = 0usize;
        // Until a stream comes within 8 bytes of its start: five symbols of at
        // most 11 bits from every 56-bit refill, on the reader whose word does
        // not move. The loops below finish from exactly where this stops.
        if max <= X1_BLIND_BITS {
            let mut q0 = SeqBits::from_rev(&b0);
            let mut q1 = SeqBits::from_rev(&b1);
            let mut q2 = SeqBits::from_rev(&b2);
            let mut q3 = SeqBits::from_rev(&b3);
            while i + 5 <= n && q0.roomy() && q1.roomy() && q2.roomy() && q3.roomy() {
                q0.refill();
                q1.refill();
                q2.refill();
                q3.refill();
                for k in i..i + 5 {
                    // SAFETY: `k < i + 5 <= n`, the shortest output's length.
                    #[allow(unsafe_code)]
                    unsafe {
                        *d0.get_unchecked_mut(k) = x1_sym(&mut q0, dt, mask, max);
                        *d1.get_unchecked_mut(k) = x1_sym(&mut q1, dt, mask, max);
                        *d2.get_unchecked_mut(k) = x1_sym(&mut q2, dt, mask, max);
                        *d3.get_unchecked_mut(k) = x1_sym(&mut q3, dt, mask, max);
                    }
                }
                i += 5;
            }
            b0 = q0.into_rev();
            b1 = q1.into_rev();
            b2 = q2.into_rev();
            b3 = q3.into_rev();
        }
        // D9 REVERTED -- see the ledger. The census that justified deleting
        // this loop was wrong by 16x.
        while i + 4 <= n {
            let _ = b0.reload();
            let _ = b1.reload();
            let _ = b2.reload();
            let _ = b3.reload();
            // `n` is the MINIMUM of the four output lengths and the guard is
            // `i + 4 <= n`, so `i + 3` is in range for every stream. Stream
            // order within each k is preserved exactly (b0, b1, b2, b3), which
            // is what keeps the four bit readers in step.
            debug_assert!(i + 3 < n);
            for k in 0..4 {
                let v0 = Self::decode_one(&mut b0, dt, mask, max)?;
                let v1 = Self::decode_one(&mut b1, dt, mask, max)?;
                let v2 = Self::decode_one(&mut b2, dt, mask, max)?;
                let v3 = Self::decode_one(&mut b3, dt, mask, max)?;
                #[allow(unsafe_code)]
                unsafe {
                    *d0.get_unchecked_mut(i + k) = v0;
                    *d1.get_unchecked_mut(i + k) = v1;
                    *d2.get_unchecked_mut(i + k) = v2;
                    *d3.get_unchecked_mut(i + k) = v3;
                }
            }
            i += 4;
        }
        while i < n {
            let _ = b0.reload();
            let _ = b1.reload();
            let _ = b2.reload();
            let _ = b3.reload();
            d0[i] = Self::decode_one(&mut b0, dt, mask, max)?;
            d1[i] = Self::decode_one(&mut b1, dt, mask, max)?;
            d2[i] = Self::decode_one(&mut b2, dt, mask, max)?;
            d3[i] = Self::decode_one(&mut b3, dt, mask, max)?;
            i += 1;
        }
        self.decode_into_x1(&mut b0, &mut d0[n..])?;
        self.decode_into_x1(&mut b1, &mut d1[n..])?;
        self.decode_into_x1(&mut b2, &mut d2[n..])?;
        self.decode_into_x1(&mut b3, &mut d3[n..])?;
        Ok(())
    }
}

/// Longest code the blind X1 loops take: five of them fit a 56-bit refill.
const X1_BLIND_BITS: u32 = 11;

/// One X1 symbol. The caller has at least `max` unread bits in the word.
///
/// No test for a zero length: `table_from_weights` accepts only weights whose
/// codes fill the table completely, so every slot was written with a length
/// of at least 1 (`write_x2` rests on the same fact).
#[inline(always)]
fn x1_sym(q: &mut SeqBits<'_>, dt: &[u16], mask: usize, max: u32) -> u8 {
    debug_assert!(!dt.is_empty() && mask == dt.len() - 1);
    // SAFETY: masked to the table's power-of-two length.
    #[allow(unsafe_code)]
    let e = *unsafe { dt.get_unchecked(q.peek(max) as usize & mask) };
    debug_assert!(e >> 8 != 0);
    q.consume(u32::from(e >> 8));
    e as u8
}

/// Parse Huffman_Tree_Description at the start of `src`. Returns (table, bytes used).
///
/// W36: `recycle` is the previous block's table, donated for its buffers.
///
/// OUTLINED. This was `#[inline(always)]` across shipping call sites in three
/// different frequency classes -- `decode_literals` (per BLOCK),
/// `Dictionary::from_bytes` and `seed_from_dict` (once per dictionary) -- so
/// the tree parser was stamped into the cold dictionary paths as well as the
/// hot one. At most once per block, a call is free; the note below the
/// attribute was also sitting BELOW it, which is why the two doc blocks had
/// drifted apart.
///
/// `tables`: which ones to build ([`tables_for`]). X2 costs an upsample to
/// `FAST_TABLELOG` plus a 2,048-entry gather, which dwarfs decoding a small
/// section. A table read without it decodes on X1, and
/// [`HuffmanTable::ensure`] can add what a later reuse needs.
#[inline(never)]
pub(crate) fn read_table(
    recycle: Option<HuffmanTable>,
    src: &[u8],
    tables: Tables,
) -> Result<(HuffmanTable, usize), Error> {
    let mut wbuf = [0u8; 256];
    let (wlen, used) = read_weights(src, &mut wbuf)?;
    let table = if let Tables::Wide(bits) = tables {
        let (_, max_bits) = complete_weights(&mut wbuf, wlen)?;
        let mut t = recycle.unwrap_or(HuffmanTable {
            table: Vec::new(),
            table_x2: Vec::new(),
            max_bits,
            wide: Wide::NONE,
        });
        t.table.clear();
        t.table_x2.clear();
        t.max_bits = max_bits;
        t.wide.build(&wbuf, wlen + 1, max_bits, bits)?;
        t
    } else {
        table_from_weights(recycle, &mut wbuf, wlen, tables == Tables::X2)?
    };
    Ok((table, used))
}

/// Parse a Huffman_Tree_Description's weights (direct 4-bit, or FSE-coded)
/// into `wbuf`: `(weights written, description bytes used)`. The last
/// symbol's weight is implied and is NOT written; [`complete_weights`] derives
/// it.
#[inline(always)]
fn read_weights(src: &[u8], wbuf: &mut [u8; 256]) -> Result<(usize, usize), Error> {
    if src.is_empty() {
        return Err(Error::Corruption);
    }
    let header = src[0];
    // W38 -- the DIRECT-weights arm writes to the STACK.
    //
    // `nsym == header - 127` with `header <= 255`, so it never exceeds 128 --
    // the buffer is bounded and small. The FSE arm copies its (already
    // pre-sized, W29) output in, which trades one memcpy of <=255 bytes for one
    // heap allocation per direct-weights table.
    if header >= 128 {
        let nsym = header as usize - 127;
        let nbytes = nsym.div_ceil(2);
        if 1 + nbytes > src.len() {
            return Err(Error::Corruption);
        }
        let w = &mut wbuf[..nsym];
        for (i, slot) in w.iter_mut().enumerate() {
            // SAFETY: guarded directly above -- `nbytes == nsym.div_ceil(2)` and
            // `i < nsym` give `1 + i / 2 < 1 + nbytes <= src.len()`.
            debug_assert!(1 + i / 2 < src.len());
            #[allow(unsafe_code)]
            let b = *unsafe { src.get_unchecked(1 + i / 2) };
            *slot = if i % 2 == 0 { b >> 4 } else { b & 0x0F };
        }
        Ok((nsym, 1 + nbytes))
    } else {
        let csize = header as usize;
        if csize == 0 || 1 + csize > src.len() {
            return Err(Error::Corruption);
        }
        // W39: decode straight into the stack buffer -- no Vec, no copy.
        let (wlen, _) = fse::decompress_weights_into(wbuf, &src[1..1 + csize], 255)?;
        Ok((wlen, 1 + csize))
    }
}

/// Check a tree's `n_wo` weights and put the last one, which is implied, after
/// them. Returns how many symbols have each weight, and the longest code's
/// length.
fn complete_weights(wbuf: &mut [u8; 256], n_wo: usize) -> Result<([u32; 13], u8), Error> {
    let weights_wo_last = &wbuf[..n_wo];
    if weights_wo_last.is_empty() {
        return Err(Error::Corruption);
    }
    let mut rank = [0u32; 13];
    for &w in weights_wo_last {
        if w > MAX_BITS {
            return Err(Error::Corruption);
        }
        // SAFETY: `w > MAX_BITS` (11) was rejected just above; `rank` is [_; 13].
        debug_assert!((w as usize) < rank.len());
        #[allow(unsafe_code)]
        unsafe {
            *rank.get_unchecked_mut(w as usize) += 1;
        }
    }
    let weight_total: u32 = (1..13).map(|w| rank[w] << (w - 1)).sum();
    if weight_total == 0 {
        return Err(Error::Corruption);
    }
    let table_log = (31 - weight_total.leading_zeros() + 1) as u8;
    if table_log > MAX_BITS {
        return Err(Error::Corruption);
    }
    let total = 1u32 << table_log;
    let rest = total - weight_total;
    if rest == 0 || (rest & (rest - 1)) != 0 {
        return Err(Error::Corruption);
    }
    let last_weight = (31 - rest.leading_zeros() + 1) as u8;
    if last_weight > MAX_BITS {
        return Err(Error::Corruption);
    }
    // W40 -- append the last weight on the STACK, not via a heap copy.
    //
    // This was `Vec::from(weights_wo_last)` followed by one `push`: a heap
    // allocation and a copy of up to 255 bytes, per Huffman table build, purely
    // to append a single byte. It was the largest remaining allocation class in
    // the decode census (769 of 1,660, the 200..299-byte bucket). Weights are
    // indexed by symbol, so the count is bounded by 256.
    if n_wo + 1 > 256 {
        return Err(Error::Corruption);
    }
    // W42: append in place -- no second buffer, no copy.
    wbuf[n_wo] = last_weight;
    // SAFETY: `last_weight > MAX_BITS` was rejected above; `rank` is [_; 13].
    debug_assert!((last_weight as usize) < rank.len());
    #[allow(unsafe_code)]
    unsafe {
        *rank.get_unchecked_mut(last_weight as usize) += 1;
    }
    if rank[1] < 2 || rank[1] % 2 != 0 {
        return Err(Error::Corruption);
    }
    Ok((rank, table_log))
}

// STACKED-ATTRIBUTE HAZARD, third sighting: an `#[inline(always)]` sat here,
// ABOVE the doc block, while the outlining note and `#[inline(never)]` were
// added below it. Both applied to the same item, rustc warned "unused
// attribute" rather than erroring, and only the asm said which had won.
// Removed: its doc block justifies buffer reuse and a dead_code allowance,
// never an ISA context, so nothing here depended on inlining.
/// W36: `recycle` donates the previous table's two buffers so the X1 and X2
/// tables (up to 4 KiB and 8 KiB) are rebuilt in place instead of reallocated.
/// W42: the weights arrive in the caller's 256-byte stack buffer with `n_wo`
/// entries filled; the last weight is appended IN PLACE. Previously this copied
/// the whole slice into a second 256-byte buffer just to add one byte -- a
/// memcpy of up to 255 bytes per Huffman table build (~800 per board).
/// `want_x2 = false` skips the X2 build entirely.
///
/// HUFF-1: `HuffCTable.table` is the "Decode twin kept as the test oracle".
/// Release encode code read only its X1 half, at build time, to derive
/// `entry[]` and `code[]`; the X2 half is read solely by `HuffmanTable`'s
/// DECODE methods, which the encoder never calls. (P7: the twin is now
/// test-only, and `ctable_from_nbits` derives a complete code's codes without
/// building this table at all; `ctable_from_weights` still reads its X1 half.)
///
/// Measured: **665-754 X2 tables built per 88 MiB encoded, and 0 used** -- each
/// a 2048-entry data-dependent gather, ~1.5M wasted gather operations per
/// encode. The encoder's two call sites now pass `cfg!(test)`, so the oracle
/// still exists in test builds (where `ct.table.decode_stream` is asserted
/// against) and costs nothing in release.
///
/// OUTLINED. A 195-line Huffman DTable builder that LLVM was inlining at all
/// three of its call sites -- `read_table` (per BLOCK on the decode path) and
/// two dictionary-load paths -- with no symbol of its own. It runs at most
/// once per block and once per dictionary, so a call is free at that rate,
/// and the two cold stamps were not.
#[inline(never)]
pub(crate) fn table_from_weights(
    recycle: Option<HuffmanTable>,
    wbuf: &mut [u8; 256],
    n_wo: usize,
    want_x2: bool,
) -> Result<HuffmanTable, Error> {
    let (rec_x1, rec_x2, mut wide) = match recycle {
        Some(h) => (h.table, h.table_x2, h.wide),
        // ALLOC-10: the encoder's call sites pass `None`; take from the pool
        // rather than allocating two fresh table buffers per build.
        #[cfg(all(feature = "std", feature = "alloc"))]
        None => {
            let (x1, x2) = huff_pool::take();
            (x1, x2, Wide::NONE)
        }
        #[cfg(not(all(feature = "std", feature = "alloc")))]
        None => (Vec::new(), Vec::new(), Wide::NONE),
    };
    wide.clear();
    let (rank, table_log) = complete_weights(wbuf, n_wo)?;
    let weights = &wbuf[..n_wo + 1];

    // C HUF_readDTableX1: fill consecutive slots by increasing weight.
    let table_size = 1usize << table_log;
    // W35 -- allocate at the WIDTH `upsample_dtable` will need.
    //
    // The X1 table is built at `1 << table_log`, then `upsample_dtable` widens
    // it to `1 << FAST_TABLELOG`. With W34 doing that expansion in place, an
    // initial allocation sized for the final width makes the widening a pure
    // `set_len` -- one allocation for the pair instead of two.
    let mut table: Vec<u16> = rec_x1;
    table.clear();
    crate::grow::grow(&mut table, table_size.max(1usize << FAST_TABLELOG))?;
    // REFUTED (small-frame decode, 2026-10-14): dropping this zero-fill and
    // growing the table with `resize(pos + length, entry)` per symbol (each
    // slot written once). Callgrind, rusty_alloc 2.2.6: rows 96-384 B +0.7% to
    // +2.5% (many short runs; a `resize` call per symbol beats a small memset),
    // rows 4-16 KiB -1.2% to -1.9%, dictionary load -1.4%. Opposite signs, and
    // the small-frame target lost.
    table.resize(table_size, 0);
    // W32 -- `symbols` on the STACK. Bounded by 256: it is indexed by symbol
    // value, and symbols are `u8`. Same bounded-buffer move as `symbol_next`
    // and `norm` in fse.rs, which removed 4,496 allocations between them.
    let nsym_s = weights.len();
    if nsym_s > 256 {
        return Err(Error::Corruption);
    }
    let mut symbols_buf = [0u8; 256];
    let symbols = &mut symbols_buf[..nsym_s];
    let mut rank_start = [0usize; 13];
    let mut acc = 0usize;
    // SAFETY for the weight-indexed arrays here and below: every weight was
    // rejected above unless `w <= MAX_BITS` (11); `table_log > MAX_BITS` is
    // rejected; so is `last_weight > MAX_BITS`. All three arrays are `[_; 13]`,
    // so an index of at most 11 is in range. LLVM cannot carry three separate
    // validations this far.
    debug_assert!(table_log as usize <= MAX_BITS as usize);
    for w in 0..=table_log as usize {
        #[allow(unsafe_code)]
        unsafe {
            *rank_start.get_unchecked_mut(w) = acc;
            acc += *rank.get_unchecked(w) as usize;
        }
    }
    let mut rs = rank_start;
    for (s, &w) in weights.iter().enumerate() {
        if w == 0 {
            continue;
        }
        debug_assert!((w as usize) < rs.len());
        #[allow(unsafe_code)]
        let slot = *unsafe { rs.get_unchecked(w as usize) };
        if slot >= symbols.len() {
            return Err(Error::Corruption);
        }
        symbols[slot] = s as u8;
        #[allow(unsafe_code)]
        unsafe {
            *rs.get_unchecked_mut(w as usize) += 1;
        }
    }

    let mut pos = 0usize;
    // Walk `symbols` with an ITERATOR rather than an index. The counting
    // argument that keeps `sym_i` in range -- `rank[0] + sum(rank[1..]) ==
    // weights.len() == symbols.len()` -- is true but spans the whole function,
    // so LLVM re-checks it on every symbol. An iterator states it structurally
    // and needs no unsafe; a malformed table now yields Corruption instead of a
    // panic, which is the better failure anyway.
    let mut syms = symbols.get(rank[0] as usize..).unwrap_or(&[]).iter();
    for w in 1..=table_log {
        debug_assert!((w as usize) < rank.len());
        #[allow(unsafe_code)]
        let count = *unsafe { rank.get_unchecked(w as usize) } as usize;
        let length = 1usize << (w - 1);
        let nb_bits = table_log + 1 - w;
        for _ in 0..count {
            let sym = *syms.next().ok_or(Error::Corruption)?;
            if pos + length > table.len() {
                return Err(Error::Corruption);
            }
            // D1 (inline-execution): this is a `memset` of a u16, and it was
            // written as a scalar store chain. The stored value is
            // loop-INVARIANT, but it was rebuilt inside the body from two
            // `u16::from` conversions against a runtime `pos + length` bound
            // that LLVM re-proved per iteration through `get_unchecked_mut` --
            // so it emitted one store per entry. `length` is `1 << (w-1)` and
            // reaches 1024 at table_log 11.
            //
            // Hoisting the entry and using `slice::fill` lowers to a vector
            // store loop, needs no intrinsics, and REMOVES the unsafe: the
            // range check three lines up already proved `pos + length <=
            // table.len()`, which is exactly what the safe index wants.
            let entry = u16::from(sym) | (u16::from(nb_bits) << 8);
            table[pos..pos + length].fill(entry);
            pos += length;
        }
    }
    if pos != table.len() {
        return Err(Error::Corruption);
    }
    // C HUF_readDTableX2: fill at targetLog=11 so one peek can pair more symbols
    // and the fast loop's `bits >> 53` is legal. nbits in each entry stay native;
    // encode codes (`idx >> (max-nb)`) are unchanged (see ctable_from_weights).
    // HUFF-2: the upsample exists so ONE decoder peek can pair more symbols --
    // a decode concern. The encoder derives `code[sym] = idx >> (max - nb)`,
    // which the source already notes is "unchanged" across the upsample, and
    // `max_nbits` comes from the `nbits` array rather than `table.max_bits`.
    // So skip the 2048-entry replication too when X2 is not wanted.
    let (table, table_log) = if want_x2 {
        upsample_dtable(table, table_log)
    } else {
        (table, table_log)
    };
    let table_x2 = if want_x2 {
        #[cfg(feature = "profile")]
        X2_STATS[0].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let mut rec_x2 = rec_x2;
        rec_x2.clear();
        crate::grow::grow(&mut rec_x2, table.len())?;
        x2_from_x1_into(rec_x2, &table, table_log)
    } else {
        // Hand the (possibly pooled) buffer straight back rather than filling it.
        let mut v = rec_x2;
        v.clear();
        v
    };
    Ok(HuffmanTable {
        table,
        table_x2,
        max_bits: table_log,
        wide,
    })
}

// `#[inline(never)]`, not `always`: this builds the X1 decode table -- ONCE per Huffman table,
// so a call is free at that frequency -- while inlining reproduced its
// whole body at every site, and the hosts here are twinned
// (baseline / bmi2 / avx2). Same finding as `select_seq_table`, which
// shrank `write_sequences` from 12,413 to 2,216 instructions.
#[inline(never)]
fn upsample_dtable(table: Vec<u16>, table_log: u8) -> (Vec<u16>, u8) {
    if table_log >= FAST_TABLELOG {
        return (table, table_log);
    }
    let scale = FAST_TABLELOG - table_log;
    let factor = 1usize << scale;
    // W34 -- upsample IN PLACE, reusing the caller's allocation.
    //
    // This allocated a fresh `1 << FAST_TABLELOG` table (4 KiB at
    // FAST_TABLELOG 11) on every Huffman table build and dropped the input --
    // the >=4096 size class, 1,641 of the decode's remaining allocations. The
    // expansion is order-safe backwards: source entry `i` lands in
    // `[i << scale, (i+1) << scale)`, and since `scale >= 1` that range starts
    // at or after `i`, so walking i DOWNWARD never overwrites a source entry
    // that has not yet been read. `resize` keeps the allocation whenever
    // capacity already suffices.
    let src_len = table.len();
    let mut wide = table;
    // N4 (inline-execution): `resize(_, 0)` ZERO-FILLS the tail and the loop
    // below then overwrites every one of those slots -- `base + factor` covers
    // `[0, src_len << scale) == [0, 1 << FAST_TABLELOG)` exactly. That is up to
    // 4 KiB of dead memset per Huffman table build, ~1,400 builds per corpus
    // run. Grow the length without writing; the loop is the initialiser.
    let want = 1usize << FAST_TABLELOG;
    if wide.len() < want {
        wide.reserve(want - wide.len());
    }
    // SAFETY: capacity is at least `want` after the reserve, and every slot in
    // `[0, want)` is written by the expansion loop below before any read --
    // source entry `i` fills `[i << scale, (i+1) << scale)` and `i` runs over
    // all of `0..src_len` with `src_len << scale == want`. `u16` has no drop
    // glue, so the slots being logically uninitialised here is not observable.
    #[allow(unsafe_code)]
    unsafe {
        wide.set_len(want);
    }
    // SAFETY: `i < src_len == 1 << table_log` and `scale ==
    // FAST_TABLELOG - table_log`, so `base = i << scale < 1 << FAST_TABLELOG`;
    // `k < factor == 1 << scale` keeps `base + k` inside the same bound, and
    // `wide` is exactly `1 << FAST_TABLELOG` long after the resize.
    // D2 (inline-execution): same shape as D1, one level up. The OUTER walk
    // cannot vectorise -- it is a reverse walk over overlapping in-place ranges
    // and LLVM's dependence analysis cannot prove source and destination
    // disjoint -- but the INNER loop is a pure broadcast of one `u16` across
    // `factor` slots, and that vectorises regardless of what the outer walk
    // does. `fill` is the whole fix.
    for i in (0..src_len).rev() {
        debug_assert!(i < wide.len());
        #[allow(unsafe_code)]
        let e = unsafe { *wide.get_unchecked(i) };
        let base = i << scale;
        // SAFETY: `base + factor == (i + 1) << scale <= src_len << scale ==
        // 1 << FAST_TABLELOG == wide.len()` after the resize above.
        debug_assert!(base + factor <= wide.len());
        #[allow(unsafe_code)]
        unsafe { wide.get_unchecked_mut(base..base + factor) }.fill(e);
    }
    (wide, FAST_TABLELOG)
}

struct Fast4x2 {
    op0: usize,
    op1: usize,
    op2: usize,
    op3: usize,
    ip0: usize,
    ip1: usize,
    ip2: usize,
    ip3: usize,
    c0: u32,
    c1: u32,
    c2: u32,
    c3: u32,
}

/// C `HUF_initFastDStream`: left-justify, sentinel `1` in the LSB after the shift.
#[inline(always)]
fn init_fast_dstream(src: &[u8], ip: usize) -> u64 {
    debug_assert!(ip + 8 <= src.len());
    let last = src[ip + 7];
    let skip = if last == 0 {
        0
    } else {
        8 - (31 - (last as u32).leading_zeros())
    };
    (crate::simd::load_u64_le(src, ip) | 1) << skip
}

#[inline(always)]
fn x2_fast_sym(bits: &mut u64, op: &mut usize, dst: &mut [u8], dt: &[u32]) {
    // SAFETY. `bits >> 53` is an 11-bit value, 0..=2047, and the caller refuses
    // the whole fast path unless `table_x2.len() == 1 << FAST_TABLELOG` (2048) --
    // `upsample_dtable` widens any narrower table to exactly that. For the
    // output, `iters` is floored at `(dst.len() - op) / 10` and each pass emits
    // 5 symbols of at most 2 bytes per stream, so `op <= dst.len() - 2` at every
    // write.
    //
    // This is the hottest of the lot: 48 of the 63 Huffman bounds checks were in
    // this one unrolled loop.
    debug_assert!(dt.len() == 1 << FAST_TABLELOG);
    debug_assert!(*op + 1 < dst.len());
    #[allow(unsafe_code)]
    let e = *unsafe { dt.get_unchecked((*bits >> 53) as usize) };
    #[allow(unsafe_code)]
    unsafe {
        *dst.get_unchecked_mut(*op) = e as u8;
        *dst.get_unchecked_mut(*op + 1) = (e >> 8) as u8;
    }
    *bits <<= (e >> 16) & 0x3F;
    *op += (e >> 24) as usize;
}

#[inline(always)]
fn reload_fast(bits: &mut u64, ip: &mut usize, src: &[u8]) {
    let ctz = bits.trailing_zeros();
    let nb_bytes = (ctz >> 3) as usize;
    *ip -= nb_bytes;
    debug_assert!(*ip + 8 <= src.len());
    *bits = crate::simd::load_u64_le(src, *ip) | 1;
    *bits <<= ctz & 7;
}

/// Below this many regenerated bytes `select_x2` never picks X2 (C's `D256`
/// is 0), so an X2 table built for such a section is never read.
const X2_MIN_DST: usize = 256;

/// Can `select_x2` pick X2 for a section regenerating `dst_size` bytes? When
/// it cannot, building the X2 table is pure cost.
///
/// Measured before this existed (SpaceDB-shaped rows, L3, callgrind): every
/// row of 384 bytes or less built an X2 table and none read one, and the
/// build -- `x2_from_x1_into` alone -- was 70.7% of decoding a ~183-byte row.
pub(crate) fn x2_reachable(dst_size: usize) -> bool {
    dst_size >= X2_MIN_DST
}

/// C `HUF_selectDecoder` decode half, for a table whose X2 is ALREADY built:
/// its table time is sunk, and counting it would pick X1 too often. X2 still
/// pays the 1/32 cache penalty. `dst < 256` stays X1 (D256 = 0).
fn select_x2(dst_size: usize, src_size: usize) -> bool {
    if !x2_reachable(dst_size) {
        return false;
    }
    let (q, d256) = select_q_d256(dst_size, src_size);
    let (_, d0, _, d1) = ALGO_TIME[q];
    let time0 = d0.saturating_mul(d256);
    let mut time1 = d1.saturating_mul(d256);
    time1 += time1 >> 5;
    time1 < time0
}

/// Smallest section that builds the X2 table. Below it, decoding on X1 is
/// cheaper than building X2 and decoding on it, in instructions AND in time.
///
/// Chosen by sweep (SpaceDB-shaped rows at L3, 6 silesia slices x L1/L3/L19,
/// libzstd 1.5.7 frames). Callgrind Ir per frame, threshold vs 4096:
///
/// ```text
///               1024     2048     4096     8192    16384    32768
///   4 KiB row  +44.1%    +0.0%      0     +0.0%    +0.0%    +0.0%
///   16 KiB row  +5.4%    +5.4%      0     +0.0%    +0.0%    +0.0%
///   64 KiB row  +0.7%    +0.7%      0     +0.0%   +11.2%   +11.2%
///   bulk        +0.2%    +0.1%      0     +0.02%   +0.8%    +2.7%
/// ```
///
/// and wall clock (pinned, rotated rounds, global min; null arm 0.93-1.03):
/// 1024 took 1.41x as long on 4 KiB rows and 1.14x on 16 KiB rows, 2048
/// 1.15x on 16 KiB rows, 8192 tied 4096 everywhere. 4096 is also the low end
/// of the tie, which favours X2 on bulk data.
///
/// REFUTED, recorded: C's whole `HUF_selectDecoder` (table time included) as
/// the build decision. It agreed with 4096 on rows and lost +2.9% Ir on bulk
/// (it keeps large high-Q sections on X1), with no wall-clock gain anywhere.
const X2_BUILD_MIN: usize = 4096;

/// A dictionary's tree comes with an X2 table. From this many literals on, a
/// table of `hufasm.rs` built on top of it pays.
pub(crate) const WIDE_OVER_X2: usize = 6144;

/// Should a section build the X2 table? Only when it is large enough for the
/// build to pay (`X2_BUILD_MIN`) AND `select_x2` would then decode with it --
/// building a table the selector declines is pure cost. So a table built for
/// X2 is always decoded with X2, and which decoder runs for a given section is
/// exactly what it was when X2 was always built, from 4096 bytes up. (All this
/// for the sections `hufasm.rs` does not take: [`tables_for`].)
fn want_x2(dst_size: usize, src_size: usize) -> bool {
    dst_size >= X2_BUILD_MIN && select_x2(dst_size, src_size)
}

/// C `HUF_selectDecoder`'s inputs: the compression quantile `Q` (0..=15) and
/// the output size in 256-byte units.
fn select_q_d256(dst_size: usize, src_size: usize) -> (usize, u32) {
    let q = if src_size >= dst_size {
        15
    } else {
        ((src_size * 16) / dst_size).min(15)
    };
    (q, (dst_size >> 8) as u32)
}

/// C `algoTime[Q][single, double]` as `(tableTime, decode256Time)` pairs.
const ALGO_TIME: [(u32, u32, u32, u32); 16] = [
    (0, 0, 1, 1),
    (0, 0, 1, 1),
    (150, 216, 381, 119),
    (170, 205, 514, 112),
    (177, 199, 539, 110),
    (197, 194, 644, 107),
    (221, 192, 735, 107),
    (256, 189, 881, 106),
    (359, 188, 1167, 109),
    (582, 187, 1570, 114),
    (688, 187, 1712, 122),
    (825, 186, 1965, 136),
    (976, 185, 2131, 150),
    (1180, 186, 2070, 175),
    (1377, 185, 1731, 202),
    (1412, 185, 1695, 202),
];

/// C `HUF_DEltX2` composed from the X1 DTable: one peek of `table_log` bits can
/// emit two symbols when `n1 + n2 <= table_log`. Pack: `seq16 | nbits<<16 | length<<24`.
// `#[inline(never)]`, not `always`: this derives the X2 table from X1 -- ONCE per Huffman table,
// so a call is free at that frequency -- while inlining reproduced its
// whole body at every site, and the hosts here are twinned
// (baseline / bmi2 / avx2). Same finding as `select_seq_table`, which
// shrank `write_sequences` from 12,413 to 2,216 instructions.
#[inline(never)]
/// W36 -- build the X2 table into a RECYCLED buffer.
///
/// This allocated `vec![0u32; n]` per Huffman table build, n up to
/// `1 << FAST_TABLELOG` = 8 KiB -- the >=4096 size class, 1,641 of the decode's
/// remaining allocations. The caller holds the previous table's buffer, so pass
/// it in: `resize` keeps the allocation once capacity suffices.
//
// (The `#[inline(never)]` above this doc block is the live one and is what the
// comment above it argues for; a second `#[inline(always)]` sat here and was
// discarded by rustc. Removed -- codegen is unchanged.)
fn x2_from_x1_into(recycle: Vec<u32>, table: &[u16], table_log: u8) -> Vec<u32> {
    let n = table.len();
    let log = u32::from(table_log);
    debug_assert_eq!(n, 1usize << log);
    let mut out = recycle;
    out.clear();
    // Filled run by run. A code of `n1` bits owns `2^(log - n1)` consecutive
    // slots; they share the first symbol and differ only in the bits after
    // it, which index the table at stride `2^n1`. Deciding all of that again
    // for each of 2,048 slots was most of this function.
    let mut at = 0usize;
    while let Some(&e1) = table.get(at) {
        let n1 = u32::from(e1 >> 8);
        let leftover = log.saturating_sub(n1);
        let run = 1usize << leftover;
        // `symbol | nbits << 16`; one symbol unless a second code also fits.
        let first = u32::from(e1 & 0xff) | (n1 << 16);
        // An X1 entry is `symbol | nbits << 8`, so shifted up by 8 it lands on
        // the second symbol and ADDS its length to the first's: the pair is
        // one shift and one add. It fits while its length is <= `leftover`.
        let limit = (leftover + 1) << 8;
        // `table` is complete, so `at` is always the start of a run and the
        // take()s bound a malformed one rather than indexing past it.
        for &e2 in table.iter().step_by(1usize << n1).take(run) {
            let e2 = u32::from(e2);
            out.push(if e2 < limit {
                first + (e2 << 8) + (2 << 24)
            } else {
                first + (1 << 24)
            });
        }
        at += run;
    }
    debug_assert_eq!(out.len(), n);
    out
}

/// ALLOC-10: a bounded free list for the Huffman table buffers.
///
/// `table_from_weights` ALREADY takes a `recycle: Option<HuffmanTable>` and
/// reuses its two buffers -- and the decoder passes one while **both encoder
/// call sites pass `None`**. The mechanism existed and the encoder did not use
/// it, for the fourth time in this campaign (V1, N9, ALLOC-2, this).
///
/// `HuffmanTable` itself cannot carry the `Drop` that would close the loop --
/// `table_from_weights` MOVES its two fields out (`Some(h) => (h.table,
/// h.table_x2)`), and Rust forbids moving out of a type with `Drop`. `HuffCTable`
/// owns it and is never destructured, so the impl goes there and reaches the
/// buffers with `mem::take`, which is a mutation rather than a move-out.
///
/// The buffers are `1 << FAST_TABLELOG` entries: 4 KiB of `u16` plus 8 KiB of
/// `u32` per table. Bounded at 4 tables per thread.
#[cfg(all(feature = "std", feature = "alloc"))]
mod huff_pool {
    use alloc::vec::Vec;
    use core::cell::RefCell;
    const CAP: usize = 4;
    thread_local! {
        static X1: RefCell<Vec<Vec<u16>>> = const { RefCell::new(Vec::new()) };
        static X2: RefCell<Vec<Vec<u32>>> = const { RefCell::new(Vec::new()) };
        static W: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
    }
    /// ALLOC-17: `HuffCTable`'s third owned buffer, `weights_wo_last`. Built by
    /// `ctable_from_nbits` and MOVED into the table by `finish_ctable`, so it
    /// escapes its constructor -- same shape as the two above, same cure.
    pub(super) fn take_w() -> Vec<u8> {
        let mut v = W
            .try_with(|c| c.try_borrow_mut().ok().and_then(|mut p| p.pop()))
            .ok()
            .flatten()
            .unwrap_or_default();
        v.clear();
        v
    }
    pub(super) fn give_w(v: Vec<u8>) {
        if v.capacity() == 0 {
            return;
        }
        let _ = W.try_with(|c| {
            if let Ok(mut p) = c.try_borrow_mut() {
                if p.len() < CAP {
                    p.push(v)
                }
            }
        });
    }
    pub(super) fn take() -> (Vec<u16>, Vec<u32>) {
        let a = X1
            .try_with(|c| c.try_borrow_mut().ok().and_then(|mut p| p.pop()))
            .ok()
            .flatten()
            .unwrap_or_default();
        let b = X2
            .try_with(|c| c.try_borrow_mut().ok().and_then(|mut p| p.pop()))
            .ok()
            .flatten()
            .unwrap_or_default();
        (a, b)
    }
    pub(super) fn give(a: Vec<u16>, b: Vec<u32>) {
        if a.capacity() != 0 {
            let _ = X1.try_with(|c| {
                if let Ok(mut p) = c.try_borrow_mut() {
                    if p.len() < CAP {
                        p.push(a)
                    }
                }
            });
        }
        if b.capacity() != 0 {
            let _ = X2.try_with(|c| {
                if let Ok(mut p) = c.try_borrow_mut() {
                    if p.len() < CAP {
                        p.push(b)
                    }
                }
            });
        }
    }
}

#[cfg(all(feature = "std", feature = "alloc"))]
impl Drop for HuffCTable {
    fn drop(&mut self) {
        #[cfg(test)]
        huff_pool::give(
            core::mem::take(&mut self.table.table),
            core::mem::take(&mut self.table.table_x2),
        );
        huff_pool::give_w(core::mem::take(&mut self.weights_wo_last));
    }
}

/// Huffman encode table (codes + nbits) plus the DTable used as an oracle.
#[cfg(feature = "alloc")]
#[derive(Clone, Debug)]
pub(crate) struct HuffCTable {
    /// Per-symbol: low 16 = code, bits 16..24 = nbits (0 = missing).
    entry: [u32; 256],
    /// The same codes as C's `HUF_CElt`: the code LEFT-aligned in the top
    /// `nbits` bits, `nbits` itself in the low byte, 0 = missing. One load
    /// feeds all three operations of a symbol -- see `emit_celt`.
    celt: [u64; 256],
    /// Decode twin kept as the test oracle (`ct.table.decode_stream`). Test
    /// builds only: a shipping build derives the codes without it (P7, see
    /// `canonical_codes`), so nothing there would read it.
    #[cfg(test)]
    table: HuffmanTable,
    weights_wo_last: Vec<u8>,
    /// Longest code in this table (`tableLog`); picks `emit_celt`'s unroll.
    max_nbits: u8,
}

#[cfg(feature = "alloc")]
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum HuffUpdate {
    Unchanged,
    New(HuffCTable),
}

#[cfg(feature = "alloc")]
/// E11 census: `(literal bytes the old O(n) `covers` walk would have read,
/// calls)`. `profile`-gated; the shipping build carries nothing.
#[cfg(feature = "profile")]
pub static E11_WALKED: (crate::census64::AtomicU64, crate::census64::AtomicU64) = (
    crate::census64::AtomicU64::new(0),
    crate::census64::AtomicU64::new(0),
);

/// Read and clear the E11 census.
#[cfg(feature = "profile")]
pub fn take_e11_walked() -> (u64, u64) {
    use core::sync::atomic::Ordering;
    (
        E11_WALKED.0.swap(0, Ordering::Relaxed),
        E11_WALKED.1.swap(0, Ordering::Relaxed),
    )
}

impl HuffCTable {
    /// ALLOC-2: `encode_stream` with a recycled output buffer. Mirrors the
    /// arm dispatch below exactly -- same arms, same order, same bytes.
    fn encode_stream_into(&self, src: &[u8], buf: Vec<u8>) -> Result<Vec<u8>, Error> {
        if crate::encode::huff_fast_enabled() {
            #[cfg(all(target_arch = "x86_64", feature = "std"))]
            if crate::simd::has_bmi2() {
                crate::kreach::hit(crate::kreach::K_HUF_ENC);
                // SAFETY: guarded by runtime CPUID; the body is identical.
                #[allow(unsafe_code)]
                return unsafe { self.encode_stream_unrolled_bmi2_into(src, buf) };
            }
            crate::kreach::miss(crate::kreach::K_HUF_ENC);
            self.encode_stream_unrolled_into(src, buf)
        } else {
            crate::kreach::miss(crate::kreach::K_HUF_ENC);
            self.encode_stream_scalar_into(src, buf)
        }
    }

    #[allow(dead_code)] // PHASE C re-adjudication arm (`RZSTD_HUFF_FAST`); kept as the
                        // allocating twin of the `_into` route that ships.
    fn encode_stream(&self, src: &[u8]) -> Result<Vec<u8>, Error> {
        // PHASE C re-adjudication switch. `RZSTD_HUFF_FAST=0` routes the
        // Huffman literal emit through the scalar twin, disabling bricks 16
        // (packed LUT + 4-symbol unroll), 29 (`covers` once, no per-symbol
        // `Result`) and 32 (K-from-max + fill dispatch) as ONE batch.
        //
        // codec-measurement 15: batch bricks behind one switch and let the
        // BATCH carry the timing verdict, where the effect is resolvable.
        // Each brick keeps its own byte-identity gate
        // (`encode_stream_unrolled_matches_scalar`) regardless of the switch.
        if crate::encode::huff_fast_enabled() {
            // The last untwinned high-traffic bitstream loop: per-LITERAL
            // add_bits chains at every level (the 621a140 pattern; same
            // body, shrx/shlx available, runtime CPUID guard).
            #[cfg(all(target_arch = "x86_64", feature = "std"))]
            if crate::simd::has_bmi2() {
                // SAFETY: guarded by runtime CPUID; the body is identical.
                #[allow(unsafe_code)]
                return unsafe { self.encode_stream_unrolled_bmi2(src) };
            }
            self.encode_stream_unrolled(src)
        } else {
            self.encode_stream_scalar(src)
        }
    }

    /// The BMI2-compiled twin of `encode_stream_unrolled`.
    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    #[target_feature(enable = "bmi2,lzcnt")]
    #[allow(unsafe_code)]
    #[inline(never)]
    unsafe fn encode_stream_unrolled_bmi2(&self, src: &[u8]) -> Result<Vec<u8>, Error> {
        self.encode_stream_unrolled_body(src, Vec::new())
    }

    /// ALLOC-2: the BMI2 twin's recycled-buffer form. Kept a separate
    /// `#[target_feature]` function for the same reason the twin exists at all.
    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    // `lzcnt` ADDED. This is the arm that SHIPS (`encode_stream_into` is the
    // route `write_literals` takes; the allocating sibling above is
    // `#[allow(dead_code)]`), and it was the only BMI2 twin in the crate
    // enabling `bmi2` alone -- its own non-shipping twin already had both.
    // Without `lzcnt`, `leading_zeros` in the bit-width chain lowers to `bsr`
    // plus its zero-input fixup instead of one instruction.
    #[target_feature(enable = "bmi2,lzcnt")]
    #[allow(unsafe_code)]
    #[inline(never)]
    unsafe fn encode_stream_unrolled_bmi2_into(
        &self,
        src: &[u8],
        buf: Vec<u8>,
    ) -> Result<Vec<u8>, Error> {
        // Calls the BODY, not the baseline wrapper: calling the wrapper is
        // what made this a `jmp` thunk. See `encode_stream_unrolled_body`.
        self.encode_stream_unrolled_body(src, buf)
    }

    /// True iff every byte in `src` has a code. Treeless reuse of `prev` must
    /// check this before the emit loop — missing symbols are a fallback, not a bug.
    /// Does every symbol PRESENT in the block have a code in this table?
    ///
    /// E11 (inline-execution V2): this is the same predicate `covers` answers,
    /// read off the histogram instead of the literals. `encode_literals_section`
    /// walked the literal buffer FOUR times per block on the table-reuse path,
    /// and this was the fourth -- an O(n) scan asking a question the `freq`
    /// array computed twenty lines earlier already answers, in **256 iterations
    /// instead of n**. On mozilla that is 256 loads instead of 24.4 MB.
    ///
    /// Byte-identical by construction: symbol `s` occurs in the block iff
    /// `freq[s] != 0`, so the two loops quantify over exactly the same symbol
    /// set and apply exactly the same test to each. `covers` is retained below
    /// as the oracle and the two are gated against each other.
    ///
    /// Why it matters here rather than elsewhere: `Huff` reaches 86.7% of
    /// encode at L1 on `x-ray`, and this is the stage where whole-twin AVX2
    /// widening measured **+5.0% SLOWER**. The stage does not need wider
    /// instructions, it needs fewer passes.
    #[inline]
    fn covers_freq(&self, freq: &[u32; 256]) -> bool {
        for (s, &c) in freq.iter().enumerate() {
            if c != 0 && self.entry[s] >> 16 == 0 {
                return false;
            }
        }
        true
    }

    /// Oracle for [`covers_freq`], and the definition of the predicate.
    /// Test-only since E11: the shipping path answers this from the histogram.
    #[cfg(test)]
    fn covers(&self, src: &[u8]) -> bool {
        for &b in src {
            if self.entry[b as usize] >> 16 == 0 {
                return false;
            }
        }
        true
    }

    /// Per-byte `add_bits` oracle. Same symbols, same bits as the unrolled path.
    ///
    /// Compiled in release as well as test: it is both the byte-identity
    /// oracle AND the `RZSTD_HUFF_FAST=0` arm used to re-adjudicate bricks
    /// 16 / 29 / 32 on the repaired instrument.
    fn encode_stream_scalar(&self, src: &[u8]) -> Result<Vec<u8>, Error> {
        self.encode_stream_scalar_into(src, Vec::new())
    }

    /// ALLOC-2: `BitCStream::from_vec` already existed -- "Frame-scratch
    /// constructor: reuse a caller-kept buffer so the per-block bitstream costs
    /// no allocation after warm-up" -- and had exactly ONE caller, the sequence
    /// bitstream. The two Huffman literal-stream sites called `with_capacity`
    /// and allocated fresh, four times per 4-stream block. The right helper
    /// existed and nothing here called it; the same shape as N9 and V1.
    ///
    /// `#[cold] #[inline(never)]`: this is the `RZSTD_HUFF_FAST=0`
    /// re-adjudication arm, and `huff_fast_enabled()` defaults TRUE -- so on
    /// every shipping run this body is not executed even once. Inlined, it made
    /// the DISPATCHER `encode_stream_into` 457 instructions, of which ~430 were
    /// this arm sitting in the I-cache line the hot path walks through on its
    /// way to the twin. Same finding as `decode_4x_x2_slow`, whose census read
    /// 0 of 509 sections: a fallback that stays correct and reachable does not
    /// have to stay resident.
    #[cold]
    #[inline(never)]
    fn encode_stream_scalar_into(&self, src: &[u8], buf: Vec<u8>) -> Result<Vec<u8>, Error> {
        if src.is_empty() {
            return Err(Error::Corruption);
        }
        let mut bits = crate::bit::BitCStream::from_vec(buf, src.len() + 8);
        for &b in src.iter().rev() {
            let e = self.entry[b as usize];
            let nb = e >> 16;
            if nb == 0 {
                return Err(Error::Corruption);
            }
            bits.add_bits(u64::from(e & 0xFFFF), nb);
        }
        Ok(bits.close())
    }

    /// C `HUF_compress1X` body: flush, then K symbols without a container check.
    /// `K` from `max_nbits` so `K*max + 7 leftover < 64` (16/8/6/5 analog of 4×4/8×8/16×16).
    #[inline(always)]
    fn encode_stream_unrolled(&self, src: &[u8]) -> Result<Vec<u8>, Error> {
        // The BODY, not the baseline wrapper -- this fn is `inline(always)`,
        // so routing it through an `inline(never)` wrapper would re-create the
        // thunk for its own BMI2 twin below.
        self.encode_stream_unrolled_body(src, Vec::new())
    }

    /// The literal emit body. **`#[inline(always)]` is LOAD-BEARING** -- see
    /// `m7-anatomy.md` 3(h).
    ///
    /// This body used to BE `encode_stream_unrolled_into`, a plain function
    /// with no inline hint and ~1,983 instructions. Its `#[target_feature]`
    /// twins therefore could not inline it, and a function without
    /// `target_feature` is generated at the crate's BASELINE ISA no matter who
    /// calls it -- so the twins collapsed to `jmp` thunks and the emitted body
    /// carried **118 variable `%cl` shifts and zero BMI2 ops**. The runtime
    /// `has_bmi2()` dispatch fired and bought nothing.
    ///
    /// As an `#[inline(always)]` body with one thin `#[inline(never)]` wrapper
    /// per ISA, each twin instantiates its own copy and gets its own
    /// `shrx`/`shlx`. That is exactly the shape `decode_4x_inner` uses in this
    /// same file -- and why `decode_4x_bmi2` reads 40 BMI2 ops and 0 CL.
    ///
    /// The duplicated body is the deliberate price (section 10.5's build-cost
    /// budget): one extra copy per ISA, against a per-LITERAL-BYTE loop in a
    /// stage that is 86.7% of encode at L1 on `x-ray`.
    #[inline(always)]
    fn encode_stream_unrolled_body(&self, src: &[u8], buf: Vec<u8>) -> Result<Vec<u8>, Error> {
        if src.is_empty() {
            return Err(Error::Corruption);
        }
        Ok(self.encode_rev_into(src, buf))
    }

    /// ALLOC-2, unrolled twin -- the BASELINE arm. See `encode_stream_scalar_into`.
    #[inline(never)]
    fn encode_stream_unrolled_into(&self, src: &[u8], buf: Vec<u8>) -> Result<Vec<u8>, Error> {
        self.encode_stream_unrolled_body(src, buf)
    }

    /// The literal emit loop, in C's shape (`HUF_compress1X_usingCTable_internal_body_loop`,
    /// libzstd 1.5.7): an MSB-first container fed straight from `celt`.
    ///
    /// Per symbol the work is one byte load, one `celt` load and three ALU ops
    /// -- `c >>= nb` (`shrx` reads only the low six bits, so the whole element
    /// is the count), `c |= elt` (the code sits in the top `nb` bits; `nb`
    /// itself lands in the low four bits as noise below the live bits) and
    /// `pos += elt` (only the low byte of `pos` is read). The LSB-first
    /// `add_bits_huff` this replaces split the packed `entry` into code and
    /// length first: movzwl, shr, shlx, or, add -- and its `fill` arm kept the
    /// container in the `BitCStream` in MEMORY, two stores per symbol.
    ///
    /// Measured (callgrind, Linux build, whole file, anchors identical), this
    /// function: x-ray L1 135.1M -> 59.3M (libzstd 1.5.7's
    /// `HUF_compress1X_usingCTable_internal_bmi2`: 59.4M), mozilla L1 256.1M
    /// -> 114.4M, dickens L1 63.5M -> 28.4M. 16 instructions per literal -> 7.
    ///
    /// BYTE-IDENTICAL by construction: the bit sequence is the same codes in
    /// the same order (last literal first) and a flush only decides WHEN
    /// whole bytes leave the container, never what they hold.
    /// `encode_stream_unrolled_matches_scalar` gates it against the per-byte
    /// `add_bits` oracle at every `max_nbits` from 1 to 11.
    #[inline(always)]
    fn encode_rev_into(&self, src: &[u8], mut buf: Vec<u8>) -> Vec<u8> {
        buf.clear();
        self.encode_rev_append(src, &mut buf);
        buf
    }

    /// `encode_rev_into`, appending the stream to `buf`; returns its length.
    #[inline(always)]
    fn encode_rev_append(&self, src: &[u8], buf: &mut Vec<u8>) -> usize {
        // C's unroll table for 64-bit targets. `K * max + 7` must leave the
        // live bits clear of the low-byte noise: when it cannot, the group's
        // last symbol is masked (`LAST_FAST = false`), as in C.
        match self.max_nbits {
            11 => self.emit_celt::<5, false>(src, buf),
            10 => self.emit_celt::<5, true>(src, buf),
            9 => self.emit_celt::<6, false>(src, buf),
            8 => self.emit_celt::<7, false>(src, buf),
            7 => self.emit_celt::<8, false>(src, buf),
            _ => self.emit_celt::<9, true>(src, buf),
        }
    }

    /// One literal stream appended to `dst`, by the same arm dispatch as
    /// `encode_stream_into` -- same arms, same order, same bytes. Returns the
    /// stream's length. The scalar arm (`RZSTD_HUFF_FAST=0`) stages through
    /// its own buffer.
    fn encode_stream_append(&self, src: &[u8], dst: &mut Vec<u8>) -> Result<usize, Error> {
        if src.is_empty() {
            return Err(Error::Corruption);
        }
        if crate::encode::huff_fast_enabled() {
            #[cfg(all(target_arch = "x86_64", feature = "std"))]
            if crate::simd::has_bmi2() {
                crate::kreach::hit(crate::kreach::K_HUF_ENC);
                // SAFETY: guarded by runtime CPUID; the body is identical.
                #[allow(unsafe_code)]
                return Ok(unsafe { self.encode_stream_append_bmi2(src, dst) });
            }
            crate::kreach::miss(crate::kreach::K_HUF_ENC);
            Ok(self.encode_stream_append_plain(src, dst))
        } else {
            crate::kreach::miss(crate::kreach::K_HUF_ENC);
            let s = self.encode_stream_scalar_into(src, Vec::new())?;
            dst.extend_from_slice(&s);
            Ok(s.len())
        }
    }

    /// The BMI2 twin of `encode_stream_append_plain`.
    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    #[target_feature(enable = "bmi2,lzcnt")]
    #[allow(unsafe_code)]
    #[inline(never)]
    unsafe fn encode_stream_append_bmi2(&self, src: &[u8], dst: &mut Vec<u8>) -> usize {
        self.encode_rev_append(src, dst)
    }

    /// The BASELINE arm of `encode_stream_append`.
    #[inline(never)]
    fn encode_stream_append_plain(&self, src: &[u8], dst: &mut Vec<u8>) -> usize {
        self.encode_rev_append(src, dst)
    }

    /// See `encode_rev_into`. Two containers, as in C: each round codes `K`
    /// symbols into `c0`, flushes, codes the next `K` into a zeroed `c1`
    /// (no dependency on the flush) and merges.
    ///
    /// SAFETY of the unchecked accesses: `n` starts at `src.len()` and every
    /// read is `src[n - u]` with `1 <= u <= K <= n` (the loop keeps `n` a
    /// multiple of `K` once the remainder is coded), and every store is an
    /// 8-byte write at `op`, which never passes the committed length plus 8
    /// bytes; the reservation covers `ceil((len * max_nbits + 1) / 8) + 8`.
    #[allow(unsafe_code)]
    #[inline(always)]
    fn emit_celt<const K: usize, const LAST_FAST: bool>(
        &self,
        src: &[u8],
        buf: &mut Vec<u8>,
    ) -> usize {
        let len = src.len();
        let max = usize::from(self.max_nbits.clamp(1, MAX_BITS));
        let base = buf.len();
        buf.reserve(((len * max) >> 3) + 16);
        // SAFETY: `base <= len()`; the stream is written from `base` on.
        let out = unsafe { buf.as_mut_ptr().add(base) };
        let ct = &self.celt;
        let sp = src.as_ptr();
        // `nb` <= 11 < 16, so only the low four bits of an element are noise.
        const VALUE: u64 = !0xFF;
        #[inline(always)]
        fn add(c: &mut u64, p: &mut u64, e: u64, fast: bool) {
            *c = (*c >> (e & 63)) | if fast { e } else { e & VALUE };
            *p = p.wrapping_add(e);
        }
        let mut op = 0usize;
        let (mut c0, mut p0) = (0u64, 0u64);
        // Only the low byte of `p0` is meaningful; it never exceeds 64 here.
        let flush = |c0: u64, p0: &mut u64, op: &mut usize| {
            let nbits = *p0 & 0xFF;
            debug_assert!(nbits <= 64);
            // `nbits == 0` shifts by 64 & 63 = 0 and commits nothing.
            let v = c0.wrapping_shr((64 - nbits) as u32);
            debug_assert!(base + *op + 8 <= buf.capacity());
            // SAFETY: see the function note -- 8 bytes at `op` are reserved.
            unsafe { core::ptr::write_unaligned(out.add(*op).cast::<u64>(), v.to_le()) };
            *op += (nbits >> 3) as usize;
            *p0 &= 7;
        };
        let sym = |i: usize| -> u64 {
            debug_assert!(i < len);
            // SAFETY: `i < len` (see the function note); `u8` indexes `[u64; 256]`.
            unsafe { *ct.get_unchecked(usize::from(*sp.add(i))) }
        };
        let mut n = len;
        let rem = n % K;
        if rem > 0 {
            for _ in 0..rem {
                n -= 1;
                add(&mut c0, &mut p0, sym(n), false);
            }
            flush(c0, &mut p0, &mut op);
        }
        if n % (2 * K) != 0 {
            for u in 1..K {
                add(&mut c0, &mut p0, sym(n - u), true);
            }
            add(&mut c0, &mut p0, sym(n - K), LAST_FAST);
            flush(c0, &mut p0, &mut op);
            n -= K;
        }
        while n > 0 {
            for u in 1..K {
                add(&mut c0, &mut p0, sym(n - u), true);
            }
            add(&mut c0, &mut p0, sym(n - K), LAST_FAST);
            flush(c0, &mut p0, &mut op);
            let (mut c1, mut p1) = (0u64, 0u64);
            for u in 1..K {
                add(&mut c1, &mut p1, sym(n - K - u), true);
            }
            add(&mut c1, &mut p1, sym(n - 2 * K), LAST_FAST);
            c0 = (c0 >> (p1 & 0xFF)) | c1;
            p0 = p0.wrapping_add(p1);
            flush(c0, &mut p0, &mut op);
            n -= 2 * K;
        }
        // The end mark: one bit of value 1, masked like C's `HUF_endMark`.
        add(&mut c0, &mut p0, (1u64 << 63) | 1, false);
        flush(c0, &mut p0, &mut op);
        let total = op + usize::from(p0 & 0xFF != 0);
        debug_assert!(base + total <= buf.capacity());
        // SAFETY: every byte in `base..base + total` was written by a flush above.
        unsafe { buf.set_len(base + total) };
        total
    }
}

#[cfg(feature = "alloc")]
// `#[inline(never)]`, not `always`: this builds Huffman code lengths from a literal histogram -- ONCE per block,
// so a call is free at that frequency -- while inlining reproduced its
// whole body at every site, and the hosts here are twinned
// (baseline / bmi2 / avx2). Same finding as `select_seq_table`, which
// shrank `write_sequences` from 12,413 to 2,216 instructions.
#[inline(never)]
fn huffman_nbits(freq: &[u32; 256]) -> Result<[u8; 256], Error> {
    // P9: the lengths of the same code the two-queue merge built (N13), found
    // in one array instead of a node arena and a walk of it. Same lengths, so
    // the same bitstream; `huffman_nbits_tree` in the tests is the old builder,
    // kept as the oracle.
    //
    // The indices below that come from data are masked with `& 255` into
    // 256-entry arrays: each is below 256 anyway (`n <= 256`), so the mask
    // changes nothing and the loops carry no bounds checks for them.
    //
    // The present symbols with their counts, in symbol order: `count << 8 |
    // symbol`. Every symbol of a group of eight with any count is written and
    // only a present one is kept, so the loop has no branch per symbol; small
    // blocks leave whole groups empty, and those are skipped.
    let mut key = [0u64; 256];
    let mut n = 0usize;
    let max = freq.iter().copied().max().unwrap_or(0);
    for (g, group) in (0u64..).step_by(8).zip(freq.chunks_exact(8)) {
        if group.iter().fold(0, |acc, &f| acc | f) == 0 {
            continue;
        }
        for (s, &f) in (g..).zip(group) {
            key[n & 255] = (u64::from(f) << 8) | s;
            n += usize::from(f != 0);
        }
    }
    if n < 2 {
        return Err(Error::Corruption);
    }
    let mut nbits = [0u8; 256];
    if n == 2 {
        nbits[(key[0] & 0xFF) as usize] = 1;
        nbits[(key[1] & 0xFF) as usize] = 1;
        return Ok(nbits);
    }
    #[cfg(feature = "profile")]
    {
        // N13 probe: calls, symbols and symbols squared (see `N13_STATS`).
        let m = n as u64;
        N13_STATS[0].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        N13_STATS[1].fetch_add(m, core::sync::atomic::Ordering::Relaxed);
        N13_STATS[2].fetch_add(m * m, core::sync::atomic::Ordering::Relaxed);
    }
    // `a`: the leaves' weights, lightest first, ties in symbol order -- the
    // order the merge takes them in. `key` keeps their symbols.
    let mut a = [0u64; 256];
    sort_by_count(&mut key, &mut a, n, max);
    for (w, &k) in a.iter_mut().zip(&key[..n]) {
        *w = k >> 8;
    }

    // Moffat and Katajainen, "In-Place Calculation of Minimum-Redundancy
    // Codes" (WADS 1995). Phase 1 is the two-queue merge: leaves from
    // `leaf` on, internal nodes from `root` up to `next`, each internal node's
    // weight stored at its own index until a parent takes it, which then
    // stores the parent's index there. A leaf's slot is free by the time
    // `next` reaches it, because two items go into every node.
    //
    // The tie rule is N13's: on equal weights the LEAF is taken (the internal
    // node only when it is strictly lighter). The queues are otherwise FIFO,
    // so this is the same tree, node for node.
    //
    // The picks are branches. Taken as masks instead they ran no mispredicts
    // under cachegrind but some 27 instructions each on one serial chain, and
    // were 20% slower by the clock on 20,000 histograms of 100 B to 4 KiB
    // windows.
    a[0] += a[1];
    let (mut root, mut leaf) = (0usize, 2usize);
    for next in 1..n - 1 {
        // `root < next` holds for the first pick: the node made in the step
        // before has no parent yet.
        let w = if leaf >= n || a[root & 255] < a[leaf & 255] {
            let w = a[root & 255];
            a[root & 255] = next as u64;
            root += 1;
            w
        } else {
            leaf += 1;
            a[(leaf - 1) & 255]
        };
        let v = if leaf >= n || (root < next && a[root & 255] < a[leaf & 255]) {
            let v = a[root & 255];
            a[root & 255] = next as u64;
            root += 1;
            v
        } else {
            leaf += 1;
            a[(leaf - 1) & 255]
        };
        a[next & 255] = w + v;
    }
    // Phase 2: each internal node's depth, from the root (node n - 2) down.
    // A parent's index is above its child's, so it already holds a depth.
    a[(n - 2) & 255] = 0;
    for next in (0..n - 2).rev() {
        a[next & 255] = a[(a[next & 255] as usize) & 255] + 1;
    }
    // Phase 3: the leaves' depths. The `inner[d]` internal nodes at depth d
    // have `2 * inner[d]` children at depth d + 1, and those that are not
    // internal are leaves. A lighter leaf is never shallower in this tree
    // (both queues are taken in order), so the leaves take the depths
    // heaviest first: these are the depths a walk of the tree finds.
    let mut inner = [0u16; 256];
    for &d in &a[..n - 1] {
        inner[(d as usize) & 255] += 1;
    }
    // Node 0 is the parent of the two lightest leaves: the deepest internal
    // node, one level above the deepest leaves.
    let deepest_inner = a[0] as usize;
    let mut next = n;
    for d in 1..=deepest_inner + 1 {
        let leaves = 2 * usize::from(inner[(d - 1) & 255]) - usize::from(inner[d & 255]);
        let lo = next.saturating_sub(leaves);
        for w in &mut a[lo..next] {
            *w = d as u64;
        }
        next = lo;
    }
    if next != 0 {
        return Err(Error::Corruption);
    }
    for (&k, &d) in key[..n].iter().zip(&a[..n]) {
        // At most n - 1 <= 255 bits: the deepest a tree of n leaves can be.
        nbits[(k & 0xFF) as usize] = d as u8;
    }
    // The lightest leaf is the deepest. A tree no deeper than the cap is a
    // complete code within it, which `limit_nbits` would return unchanged.
    if a[0] > u64::from(MAX_BITS) {
        let mut present = [0u8; 256];
        let mut m = 0usize;
        for (s, &f) in (0u8..=255).zip(freq.iter()) {
            present[m & 255] = s;
            m += usize::from(f != 0);
        }
        limit_nbits(&mut nbits, &present[..m], MAX_BITS);
    }
    Ok(nbits)
}

/// Sort the first `n` keys (`count << 8 | symbol`, in symbol order) by count,
/// keeping symbol order among equal counts: a least-significant-digit radix
/// sort over the count's bytes, one stable pass per byte up to the largest
/// count's last. `tmp` is scratch.
#[cfg(feature = "alloc")]
fn sort_by_count(key: &mut [u64; 256], tmp: &mut [u64; 256], n: usize, max: u32) {
    let mut shift = 8u32;
    let mut rest = max;
    while rest != 0 {
        // At most 256 keys, so a bucket's count and offset fit in a u16.
        let mut hist = [0u16; 256];
        for &k in &key[..n] {
            hist[((k >> shift) & 0xFF) as usize] += 1;
        }
        // Only the buckets up to the largest count's digit can be non-empty
        // in the last pass.
        let top = if rest < 256 { rest as usize } else { 255 };
        let mut sum = 0u16;
        for h in &mut hist[..=top] {
            let c = *h;
            *h = sum;
            sum += c;
        }
        for &k in &key[..n] {
            let d = ((k >> shift) & 0xFF) as usize;
            tmp[usize::from(hist[d]) & 255] = k;
            hist[d] += 1;
        }
        key[..n].copy_from_slice(&tmp[..n]);
        rest >>= 8;
        shift += 8;
    }
}

/// E12 ceiling probe: `(calls, total inner-scan element visits, adjustment steps)`.
#[cfg(feature = "profile")]
pub static E12_SCAN: [crate::census64::AtomicU64; 3] = [
    crate::census64::AtomicU64::new(0),
    crate::census64::AtomicU64::new(0),
    crate::census64::AtomicU64::new(0),
];
/// Read and clear the E12 ceiling probe.
#[cfg(feature = "profile")]
pub fn take_e12_scan() -> [u64; 3] {
    use core::sync::atomic::Ordering;
    [
        E12_SCAN[0].swap(0, Ordering::Relaxed),
        E12_SCAN[1].swap(0, Ordering::Relaxed),
        E12_SCAN[2].swap(0, Ordering::Relaxed),
    ]
}

#[cfg(feature = "alloc")]
// `#[inline(never)]`, not `always`: this clamps code lengths to the table log -- ONCE per block,
// so a call is free at that frequency -- while inlining reproduced its
// whole body at every site, and the hosts here are twinned
// (baseline / bmi2 / avx2). Same finding as `select_seq_table`, which
// shrank `write_sequences` from 12,413 to 2,216 instructions.
#[inline(never)]
fn limit_nbits(nbits: &mut [u8; 256], present: &[u8], max_bits: u8) {
    // ONE STEP AT A TIME, AS BEFORE -- ONLY THE SEARCH CHANGED. Each step of
    // the two repair loops asked "which present symbol has the shortest
    // (longest) code, first in symbol order on a tie?" by scanning all of
    // `present`: O(alphabet) per step, and a deep tree takes hundreds of steps
    // a block. Callgrind, mozilla L1: 102.7M instructions in this function,
    // 4.2% of the whole encode, against 15.4M for libzstd's entire
    // `HUF_buildCTable_wksp`.
    //
    // The same question is answered by one bit set per code length: the
    // shortest (longest) non-empty length, then its lowest set bit -- the
    // first such symbol in `present` order, because `present` is ascending.
    // Same choice, same order of steps, so the same `nbits`, by construction;
    // `limit_nbits_matches_scan` gates it against the scan, kept as the oracle.
    #[cfg(feature = "profile")]
    E12_SCAN[0].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    debug_assert!((1..=15).contains(&max_bits));
    let mb = usize::from(max_bits.min(15));
    let max = i32::from(max_bits);
    let mut kraft = 0i32;
    // `lv[nb]` = the present symbols whose code is `nb` bits long.
    let mut lv = [[0u64; 4]; 16];
    for &s in present {
        let s = usize::from(s);
        if nbits[s] > max_bits || nbits[s] == 0 {
            nbits[s] = max_bits;
        }
        kraft += 1 << (max - i32::from(nbits[s]));
        lv[usize::from(nbits[s])][s >> 6] |= 1u64 << (s & 63);
    }
    fn lowest(set: &[u64; 4]) -> Option<usize> {
        set.iter()
            .position(|&w| w != 0)
            .map(|i| i * 64 + set[i].trailing_zeros() as usize)
    }
    let target = 1 << max;
    while kraft > target {
        #[cfg(feature = "profile")]
        {
            E12_SCAN[1].fetch_add(present.len() as u64, core::sync::atomic::Ordering::Relaxed);
            E12_SCAN[2].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        // Shortest code below the cap.
        let Some((nb, s)) = (1..mb).find_map(|nb| lowest(&lv[nb]).map(|s| (nb, s))) else {
            break;
        };
        kraft -= 1 << (max - nb as i32 - 1);
        lv[nb][s >> 6] &= !(1u64 << (s & 63));
        lv[nb + 1][s >> 6] |= 1u64 << (s & 63);
        nbits[s] += 1;
    }
    while kraft < target {
        #[cfg(feature = "profile")]
        {
            E12_SCAN[1].fetch_add(present.len() as u64, core::sync::atomic::Ordering::Relaxed);
            E12_SCAN[2].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        // Longest code above one bit.
        let Some((nb, s)) = (2..=mb)
            .rev()
            .find_map(|nb| lowest(&lv[nb]).map(|s| (nb, s)))
        else {
            break;
        };
        kraft += 1 << (max - nb as i32);
        lv[nb][s >> 6] &= !(1u64 << (s & 63));
        lv[nb - 1][s >> 6] |= 1u64 << (s & 63);
        nbits[s] -= 1;
    }
}

/// The scan `limit_nbits` replaced: the definition of its choice, and its
/// oracle.
#[cfg(all(feature = "alloc", test))]
fn limit_nbits_scan(nbits: &mut [u8; 256], present: &[u8], max_bits: u8) {
    let max = i32::from(max_bits);
    let mut kraft = 0i32;
    for &s in present {
        if nbits[s as usize] > max_bits || nbits[s as usize] == 0 {
            nbits[s as usize] = max_bits;
        }
        kraft += 1 << (max - i32::from(nbits[s as usize]));
    }
    let target = 1 << max;
    while kraft > target {
        let mut best: Option<usize> = None;
        let mut best_nb = 0u8;
        for &s in present {
            let nb = nbits[s as usize];
            if nb < max_bits && (best.is_none() || nb < best_nb) {
                best = Some(s as usize);
                best_nb = nb;
            }
        }
        let Some(s) = best else {
            break;
        };
        kraft -= 1 << (max - i32::from(nbits[s]) - 1);
        nbits[s] += 1;
    }
    while kraft < target {
        let mut best: Option<usize> = None;
        let mut best_nb = 0u8;
        for &s in present {
            let nb = nbits[s as usize];
            if nb > 1 && (best.is_none() || nb > best_nb) {
                best = Some(s as usize);
                best_nb = nb;
            }
        }
        let Some(s) = best else {
            break;
        };
        kraft += 1 << (max - i32::from(nbits[s]));
        nbits[s] -= 1;
    }
}

#[cfg(feature = "alloc")]
// `#[inline(never)]`, not `always`: this builds the encode table from code lengths -- ONCE per block,
// so a call is free at that frequency -- while inlining reproduced its
// whole body at every site, and the hosts here are twinned
// (baseline / bmi2 / avx2). Same finding as `select_seq_table`, which
// shrank `write_sequences` from 12,413 to 2,216 instructions.
#[inline(never)]
fn ctable_from_nbits(nbits: &[u8; 256], freq: Option<&[u32; 256]>) -> Result<HuffCTable, Error> {
    let max_symbol = nbits
        .iter()
        .rposition(|&nb| nb > 0)
        .ok_or(Error::Corruption)?;
    let huff_log = nbits.iter().copied().max().unwrap_or(0);
    if huff_log == 0 || huff_log > MAX_BITS {
        return Err(Error::Corruption);
    }
    if max_symbol == 0 {
        return Err(Error::Corruption);
    }
    // ALLOC-17: recycled via `HuffCTable`'s Drop -- see `huff_pool::take_w`.
    // The pool is `thread_local!`, so it is `std`-only; `no_std + alloc` (a
    // supported target -- see lib.rs) allocates fresh, as it does at every
    // other pool site in this file.
    #[cfg(all(feature = "std", feature = "alloc"))]
    let mut weights = huff_pool::take_w();
    #[cfg(not(all(feature = "std", feature = "alloc")))]
    let mut weights = Vec::new();
    weights.resize(max_symbol, 0u8);
    for (s, slot) in weights.iter_mut().enumerate() {
        // SAFETY: `max_symbol` is an `rposition` INDEX into a `[u8; 256]`, so it
        // is at most 255, and `s < weights.len() == max_symbol`.
        debug_assert!(s < nbits.len());
        #[allow(unsafe_code)]
        let nb = *unsafe { nbits.get_unchecked(s) };
        *slot = if nb == 0 { 0 } else { huff_log + 1 - nb };
    }
    let mut wtmp = [0u8; 256];
    if weights.len() > 255 {
        return Err(Error::Corruption);
    }
    wtmp[..weights.len()].copy_from_slice(&weights);
    // P7: a complete code -- every code this crate's builder makes -- needs no
    // decode table to find its codes; `canonical_codes` counts them out
    // directly. An incomplete one still goes through the table, which fills
    // the gap with the implied last weight exactly as a decoder would.
    if let Some(code) = canonical_codes(nbits, max_symbol, huff_log) {
        #[cfg(test)]
        let table = {
            let table = table_from_weights(None, &mut wtmp, weights.len(), true)?;
            let (want_nbits, want_code) = codes_from_dtable(&table);
            assert_eq!((&want_nbits[..], &want_code[..]), (&nbits[..], &code[..]));
            table
        };
        return Ok(finish_ctable(
            pack_huff_entries(nbits, &code),
            #[cfg(test)]
            table,
            weights,
            nbits,
            freq,
        ));
    }
    let table = table_from_weights(None, &mut wtmp, weights.len(), cfg!(test))?;
    let (out_nbits, code) = codes_from_dtable(&table);
    // The twin is not kept outside tests: its buffers go back to the pool
    // here, as `HuffCTable`'s Drop hands them back when it is.
    #[cfg(all(feature = "std", not(test)))]
    huff_pool::give(table.table, table.table_x2);
    Ok(finish_ctable(
        pack_huff_entries(&out_nbits, &code),
        #[cfg(test)]
        table,
        weights,
        &out_nbits,
        freq,
    ))
}

#[cfg(feature = "alloc")]
pub(crate) fn ctable_from_weights(weights: &[u8]) -> Result<HuffCTable, Error> {
    let mut wtmp = [0u8; 256];
    if weights.len() > 255 {
        return Err(Error::Corruption);
    }
    wtmp[..weights.len()].copy_from_slice(weights);
    let table = table_from_weights(None, &mut wtmp, weights.len(), cfg!(test))?;
    let (out_nbits, code) = codes_from_dtable(&table);
    // The twin is not kept outside tests: its buffers go back to the pool
    // here, as `HuffCTable`'s Drop hands them back when it is.
    #[cfg(all(feature = "std", not(test)))]
    huff_pool::give(table.table, table.table_x2);
    Ok(finish_ctable(
        pack_huff_entries(&out_nbits, &code),
        #[cfg(test)]
        table,
        weights.to_vec(),
        &out_nbits,
        None,
    ))
}

/// The prefix codes of a complete code with these lengths (`nbits[s]` bits for
/// symbol `s`, 0 = absent), or `None` if the code is not complete.
///
/// RFC 8878 section 4.2.1.1: symbols are sorted by weight -- shortest codes
/// last -- and by symbol within a weight, and the codes are handed out in that
/// order, counting up from 0 and dropping a bit at each step to a shorter
/// length. The first code of each length is therefore the count of longer codes
/// before it, scaled to its length, and in a complete code that count is a
/// whole number of codes: the Kraft sum of the lengths at or below `n` bits is
/// a multiple of `2^(huff_log - n)`, and so is the whole sum, `2^huff_log`.
/// That is the same code a decode table built from these weights assigns, at
/// `first slot >> (huff_log - nbits)`, without building one.
///
/// It is the canonical code of RFC 1951 section 3.2.2 (`next_code`) taken from
/// the other end: DEFLATE starts at its shortest codes and adds a bit at each
/// longer length, zstd starts at its longest and drops one.
///
/// Complete means `sum 2^(huff_log - nbits) == 2^huff_log`. It is also what a
/// Huffman_Tree_Description requires of the weights it states plus the one it
/// implies, so an incomplete code here cannot be written as stated anyway.
#[cfg(feature = "alloc")]
fn canonical_codes(nbits: &[u8; 256], max_symbol: usize, huff_log: u8) -> Option<[u16; 256]> {
    let log = u32::from(huff_log);
    // Index by `nb & 15`: `nb <= huff_log <= MAX_BITS` (11), checked by the
    // caller, so the mask changes nothing and removes the bounds checks.
    let mut count = [0u32; 16];
    for &nb in nbits.get(..=max_symbol)? {
        count[usize::from(nb & 15)] += 1;
    }
    let mut kraft = 0u32;
    for nb in 1..=log {
        kraft += count[nb as usize & 15] << (log - nb);
    }
    if kraft != 1 << log {
        return None;
    }
    let mut next = [0u32; 16];
    let mut first = 0u32;
    for nb in (1..=log).rev() {
        next[nb as usize & 15] = first;
        first = (first + count[nb as usize & 15]) >> 1;
    }
    let mut code = [0u16; 256];
    // No branch on whether a byte occurs: which ones do changes with every
    // section, so that branch mispredicted. An absent symbol (`nb == 0`)
    // reads `next[0]`, which the loop above never sets, so it gets code 0
    // as before, and does not advance it.
    for (c, &nb) in code.iter_mut().zip(&nbits[..=max_symbol]) {
        let slot = &mut next[usize::from(nb & 15)];
        *c = *slot as u16;
        *slot += u32::from(nb != 0);
    }
    Some(code)
}

/// The `(nbits, code)` of every symbol in a decode table: its first slot,
/// shifted down to its length.
#[cfg(feature = "alloc")]
fn codes_from_dtable(table: &HuffmanTable) -> ([u8; 256], [u16; 256]) {
    let mut out_nbits = [0u8; 256];
    let mut code = [0u16; 256];
    let max = table.max_bits;
    for (idx, &e) in table.table.iter().enumerate() {
        let sym = e as u8;
        let nb = (e >> 8) as u8;
        if nb == 0 {
            continue;
        }
        // SAFETY: `sym` is a `u8` and `out_nbits`/`code` are `[_; 256]` --
        // in range BY TYPE, for every possible value.
        #[allow(unsafe_code)]
        unsafe {
            if *out_nbits.get_unchecked(sym as usize) == 0 {
                *out_nbits.get_unchecked_mut(sym as usize) = nb;
                let shift = u32::from(max.saturating_sub(nb));
                *code.get_unchecked_mut(sym as usize) = (idx >> shift) as u16;
            }
        }
    }
    (out_nbits, code)
}

/// Read a Huffman_Tree_Description ONCE and build both of a dictionary's
/// tables from it: the decode table (with X2 -- it serves every frame that
/// uses the dictionary) and the encoder's code table. `(decode, encode,
/// description bytes used)`.
///
/// This replaced `read_ctable`, which re-read the description to build the
/// encode table after `Dictionary::from_bytes` had already read it for the
/// decode table: two weight parses and THREE table builds per load, one of
/// them a full X2 build whose only output was the byte count
/// (docs/plans/small-frame-decode.md, Finding 2). Validation is unchanged:
/// both tables still go through `table_from_weights`.
#[cfg(feature = "alloc")]
pub(crate) fn read_tree_tables(src: &[u8]) -> Result<(HuffmanTable, HuffCTable, usize), Error> {
    let mut wbuf = [0u8; 256];
    let (wlen, used) = read_weights(src, &mut wbuf)?;
    // Before `table_from_weights`, which appends the implied last weight.
    let ct = ctable_from_weights(&wbuf[..wlen])?;
    let dt = table_from_weights(None, &mut wbuf, wlen, true)?;
    Ok((dt, ct, used))
}

#[cfg(feature = "alloc")]
fn pack_huff_entries(nbits: &[u8; 256], code: &[u16; 256]) -> [u32; 256] {
    let mut entry = [0u32; 256];
    for i in 0..256 {
        entry[i] = u32::from(code[i]) | (u32::from(nbits[i]) << 16);
    }
    entry
}

#[cfg(feature = "alloc")]
/// Whole-input convenience wrapper. The SHIPPING path no longer uses this:
/// brick 74 derives the frequencies from the per-segment histograms it
/// already builds, so calling this would walk the literals a second time.
/// Retained as the oracle the histogram tests compare against.
#[cfg(test)]
pub(crate) fn build_ctable(src: &[u8]) -> Result<HuffCTable, Error> {
    let mut freq = [0u32; 256];
    for &b in src {
        freq[b as usize] += 1;
    }
    build_ctable_from_freq(&freq)
}

#[cfg(feature = "alloc")]
#[inline(always)]
pub(crate) fn build_ctable_from_freq(freq: &[u32; 256]) -> Result<HuffCTable, Error> {
    let nbits = huffman_nbits(freq)?;
    ctable_from_nbits(&nbits, Some(freq))
}

#[cfg(all(feature = "alloc", test))]
fn huff_mean_nbits_x10(nbits: &[u8; 256], freq: Option<&[u32; 256]>) -> u8 {
    let mut acc = 0u64;
    let mut n = 0u64;
    if let Some(freq) = freq {
        for i in 0..256 {
            let nb = nbits[i];
            if nb != 0 {
                let f = u64::from(freq[i]);
                acc += f * u64::from(nb);
                n += f;
            }
        }
    } else {
        for &nb in nbits {
            if nb != 0 {
                acc += u64::from(nb);
                n += 1;
            }
        }
    }
    if n == 0 {
        return 110;
    }
    ((acc * 10 + n / 2) / n) as u8
}

#[cfg(all(feature = "alloc", test))]
mod nbits_census {
    use std::cell::{Cell, RefCell};

    thread_local! {
        static ON: Cell<bool> = const { Cell::new(false) };
        static ROWS: RefCell<Vec<(u8, u8)>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn note(max_nbits: u8, mean_nbits_x10: u8) {
        if ON.with(Cell::get) {
            ROWS.with(|r| r.borrow_mut().push((max_nbits, mean_nbits_x10)));
        }
    }

    pub(super) fn start() {
        ON.with(|c| c.set(true));
        ROWS.with(|r| r.borrow_mut().clear());
    }

    pub(super) fn take() -> Vec<(u8, u8)> {
        ON.with(|c| c.set(false));
        ROWS.with(|r| core::mem::take(&mut *r.borrow_mut()))
    }
}

#[cfg(feature = "alloc")]
fn finish_ctable(
    entry: [u32; 256],
    #[cfg(test)] table: HuffmanTable,
    weights_wo_last: Vec<u8>,
    nbits: &[u8; 256],
    freq: Option<&[u32; 256]>,
) -> HuffCTable {
    let max_nbits = nbits.iter().copied().max().unwrap_or(0);
    // The freq-weighted mean chose the old `fill` emitter; `emit_celt` has no
    // such arm, so only the nbits census still reads it.
    #[cfg(test)]
    nbits_census::note(max_nbits, huff_mean_nbits_x10(nbits, freq));
    #[cfg(not(test))]
    let _ = freq;
    let mut celt = [0u64; 256];
    // The last symbol with a code is the one `weights_wo_last` leaves out, so
    // every entry past it is 0 and its word stays the 0 it starts at.
    let used = (weights_wo_last.len() + 1).min(256);
    debug_assert!(entry[used..].iter().all(|&e| e == 0));
    for (c, &e) in celt[..used].iter_mut().zip(&entry[..used]) {
        let nb = e >> 16;
        debug_assert!(nb <= u32::from(MAX_BITS) && (nb == 0 || (e & 0xFFFF) >> nb == 0));
        // No branch on absent symbols, as in `canonical_codes`. An absent
        // symbol's entry is 0 (code 0, length 0), so its word comes out 0
        // with no mask. The shift is taken mod 64 only so that `64 - 0` does
        // not overflow it (a panic in debug builds).
        debug_assert!(nb != 0 || e == 0);
        *c = (u64::from(e & 0xFFFF) << ((64 - nb) & 63)) | u64::from(nb);
    }
    HuffCTable {
        entry,
        celt,
        #[cfg(test)]
        table,
        weights_wo_last,
        max_nbits,
    }
}

#[cfg(feature = "alloc")]
#[inline(always)]
fn write_tree_raw(weights: &[u8]) -> Result<Vec<u8>, Error> {
    if weights.is_empty() || weights.len() > 128 {
        return Err(Error::Corruption);
    }
    let nsym = weights.len();
    // ALLOC-15: both tree encodings are built and the LOSER is dropped inside
    // `write_tree`; the winner dies at the end of `encode_literals_section`.
    // Pooled, with give-backs at both death sites.
    let mut out = crate::scratch::pool_take(&SC_TREE);
    out.reserve(1 + nsym.div_ceil(2));
    out.push(128 + (nsym as u8 - 1));
    let mut i = 0usize;
    while i < nsym {
        let hi = weights[i];
        let lo = if i + 1 < nsym { weights[i + 1] } else { 0 };
        if hi > 15 || lo > 15 {
            return Err(Error::Corruption);
        }
        out.push((hi << 4) | (lo & 0x0F));
        i += 2;
    }
    Ok(out)
}

#[cfg(feature = "alloc")]
// `#[inline(never)]`, not `always`: this writes the weight tree -- ONCE per block,
// so a call is free at that frequency -- while inlining reproduced its
// whole body at every site, and the hosts here are twinned
// (baseline / bmi2 / avx2). Same finding as `select_seq_table`, which
// shrank `write_sequences` from 12,413 to 2,216 instructions.
#[inline(never)]
fn write_tree_fse(weights: &[u8]) -> Result<Vec<u8>, Error> {
    if weights.len() <= 2 {
        return Err(Error::Corruption);
    }
    let mut count = [0u32; 13];
    for &w in weights {
        if w as usize >= count.len() {
            return Err(Error::Corruption);
        }
        count[w as usize] += 1;
    }
    let total = weights.len() as u32;
    if count.contains(&total) {
        return Err(Error::Corruption);
    }
    let max_sv = count
        .iter()
        .rposition(|&c| c > 0)
        .ok_or(Error::Corruption)?;
    let table_log = fse::optimal_table_log(6, weights.len(), max_sv).min(6);
    let norm = fse::normalize_count(&count[..=max_sv], table_log, total, false)?;
    let ncount = fse::write_ncount(&norm, table_log)?;
    let ct = fse::FseCTable::from_norm(&norm, table_log)?;
    // `normalize_count` hands out a POOLED buffer. `ncount_and_ctable` closes
    // that loop at its own death site; this caller uses `normalize_count`
    // directly, so it has to. Without it every call here drained the pool by
    // one and the next take allocated.
    fse::give_norm_buf(norm);
    let payload = fse::compress_using_ctable(weights, &ct)?;
    let csize = ncount.len() + payload.len();
    if csize == 0 || csize >= 128 {
        return Err(Error::Corruption);
    }
    let mut out = Vec::with_capacity(1 + csize);
    out.push(csize as u8);
    out.extend_from_slice(&ncount);
    out.extend_from_slice(&payload);
    // Both of these are POOLED buffers that die here, and neither loop was
    // closed: `write_ncount` takes from `SC_NCOUNT` and
    // `compress_using_ctable` allocates its payload. Same defect as the `norm`
    // buffer above -- a caller that uses the low-level builders directly owns
    // the give-back that `ncount_and_ctable` performs for its own callers.
    fse::give_ncount_buf(ncount);
    Ok(out)
}

/// Pick the shorter of direct 4-bit weights (header >= 128) and FSE-compressed
/// weights (header < 128), matching libzstd `HUF_writeCTable`.
#[cfg(feature = "alloc")]
#[inline(always)]
pub(crate) fn write_tree(ct: &HuffCTable) -> Result<Vec<u8>, Error> {
    let weights = &ct.weights_wo_last;
    let raw = write_tree_raw(weights).ok();
    let fse = match write_tree_fse(weights) {
        Ok(fse) if fse.len() > 2 && fse[0] < 128 && fse.len() == 1 + usize::from(fse[0]) => {
            // ALLOC-18: verify into a STACK buffer. `decompress_weights_into`
            // already existed and the decoder already used it ("W39: decode
            // straight into the stack buffer -- no Vec, no copy"); this
            // verification called the allocating twin and threw the Vec away
            // one line later. Fifth time in this campaign that the mechanism
            // was already there and this caller did not use it.
            let mut wbuf = [0u8; 256];
            match fse::decompress_weights_into(&mut wbuf, &fse[1..], 255) {
                Ok((wlen, _)) if wbuf[..wlen] == **weights => Some(fse),
                _ => None,
            }
        }
        _ => None,
    };
    match (raw, fse) {
        (Some(r), Some(f)) if f.len() < r.len() => {
            crate::scratch::pool_give(&SC_TREE, r);
            Ok(f)
        }
        (Some(r), Some(f)) => {
            crate::scratch::pool_give(&SC_TREE, f);
            Ok(r)
        }
        (Some(r), None) => Ok(r),
        (None, Some(f)) => Ok(f),
        _ => Err(Error::Corruption),
    }
}

/// ALLOC-15: give a tree buffer back once it has been copied into a section.
#[cfg(feature = "alloc")]
fn give_tree_buf(v: Vec<u8>) {
    crate::scratch::pool_give(&SC_TREE, v);
}

#[cfg(feature = "alloc")]
#[allow(dead_code)] // superseded by the in-place writer; kept as its reference shape.
fn write_lit_huff_header(
    lit_type: u8,
    n_streams: u32,
    regen: u32,
    csize: u32,
) -> Result<Vec<u8>, Error> {
    write_lit_huff_header_into(lit_type, n_streams, regen, csize, Vec::new())
}

/// ALLOC-13: the section header is 3-5 bytes and was a fresh `Vec::new()` grown
/// by `push` -- and it is the buffer the whole section is then built on top of,
/// so handing it the pooled buffer removes the section allocation as well.
fn write_lit_huff_header_into(
    lit_type: u8,
    n_streams: u32,
    regen: u32,
    csize: u32,
    outbuf: Vec<u8>,
) -> Result<Vec<u8>, Error> {
    // C11: TWELVE `Vec::push` sites became ONE `extend_from_slice`. The header
    // is at most five bytes, but each `push` inlined a capacity test and a
    // grow path, so the site count was the code size. Staging into a fixed
    // `[u8; 5]` and publishing once emits one grow path for all four arms.
    //
    // Identical bytes and identical errors: the arms are tested in the same
    // order (`n_streams == 1` first, then the three size classes), each writes
    // the same fields, and both `Corruption` exits are unchanged.
    let mut h = outbuf;
    h.clear();
    let mut b = [0u8; 5];
    let n = lit_huff_header_bytes(lit_type, n_streams, regen, csize, &mut b)?;
    h.extend_from_slice(&b[..n]);
    Ok(h)
}

/// The header bytes themselves, shared by the `Vec` and append forms so the
/// format arithmetic cannot drift between them.
fn lit_huff_header_bytes(
    lit_type: u8,
    n_streams: u32,
    regen: u32,
    csize: u32,
    b: &mut [u8; 5],
) -> Result<usize, Error> {
    let n: usize = if n_streams == 1 {
        if regen > 0x3FF || csize > 0x3FF {
            return Err(Error::Corruption);
        }
        b[0] = lit_type | ((regen & 0xF) << 4) as u8;
        b[1] = (((regen >> 4) & 0x3F) as u8) | (((csize & 3) as u8) << 6);
        b[2] = (csize >> 2) as u8;
        3
    } else if regen <= 0x3FF && csize <= 0x3FF {
        b[0] = lit_type | (1 << 2) | ((regen & 0xF) << 4) as u8;
        b[1] = (((regen >> 4) & 0x3F) as u8) | (((csize & 3) as u8) << 6);
        b[2] = (csize >> 2) as u8;
        3
    } else if regen <= 0x3FFF && csize <= 0x3FFF {
        b[0] = lit_type | (2 << 2) | ((regen & 0xF) << 4) as u8;
        b[1] = (regen >> 4) as u8;
        b[2] = (((regen >> 12) & 3) as u8) | (((csize & 0x3F) as u8) << 2);
        b[3] = (csize >> 6) as u8;
        4
    } else if regen <= 0x3FFFF && csize <= 0x3FFFF {
        let lhc = u32::from(lit_type) | (3 << 2) | (regen << 4) | (csize << 22);
        b[0..4].copy_from_slice(&lhc.to_le_bytes());
        b[4] = (csize >> 10) as u8;
        5
    } else {
        return Err(Error::Corruption);
    };
    Ok(n)
}

#[cfg(feature = "alloc")]
/// BRICK 61: exact encoded BODY size without encoding.
///
/// `close()` appends a 1-bit end sentinel, so a stream is
/// `ceil((sum nbits + 1) / 8)` bytes; a 4-stream body is `6 + sum_i` over
/// segments of `ceil(n/4)` (mirroring `encode_4_streams` exactly, including its
/// `> 65535` per-stream failure). `None` = this table cannot encode this data,
/// or the encode would fail -- the caller must then fall back to trying it.
///
/// Segment histograms make this EXACT rather than approximate:
/// `sum_i ceil(bits_i/8) != ceil(sum bits/8)` (up to 3 bytes apart), and 3 bytes
/// is enough to flip the winner and move the bitstream.
#[cfg(feature = "alloc")]
fn body_bytes_exact(ct: &HuffCTable, seg: &[[u32; 256]], n_streams: u32) -> Option<usize> {
    let mut total = if n_streams == 4 { 6 } else { 0 };
    for h in seg.iter() {
        let mut bits: u64 = 0;
        let mut any = false;
        for (sym, &f) in h.iter().enumerate() {
            if f == 0 {
                continue;
            }
            any = true;
            // SAFETY: `h` is a `[u32; 256]` (from `seg: &[[u32; 256]]`) and
            // `ct.entry` is `[u32; 256]`, so the enumeration index is in range
            // for both by type.
            debug_assert!(sym < ct.entry.len());
            #[allow(unsafe_code)]
            let nb = *unsafe { ct.entry.get_unchecked(sym) } >> 16;
            if nb == 0 {
                return None;
            }
            bits += u64::from(f) * u64::from(nb);
        }
        if !any {
            // `encode_4_streams` rejects an empty piece.
            return None;
        }
        let bytes = (bits + 1).div_ceil(8) as usize;
        if n_streams == 4 && bytes > 65535 {
            return None;
        }
        total += bytes;
    }
    Some(total)
}

/// Per-segment symbol histograms matching `encode_4_streams`' split, in ONE
/// pass. For `n_streams == 1` this is a single whole-input histogram.
#[cfg(feature = "alloc")]
/// ALLOC-6: fill a caller-owned buffer instead of returning a fresh `Vec`.
///
/// The result is 1-4 x `[u32; 256]` (1-4 KiB) built once per block and dropped
/// at the end of `encode_literals_section`, so the caller can lease it. The
/// returning form is kept as a thin wrapper for the tests.
#[allow(dead_code)] // superseded histogram shape; kept as the reference.
fn segment_histograms_into(lits: &[u8], n_streams: u32, out: &mut Vec<[u32; 256]>) {
    out.clear();
    if n_streams != 4 {
        let mut h = [0u32; 256];
        hist_count(lits, &mut h);
        out.push(h);
        return;
    }
    out.resize(4, [0u32; 256]);
    segment_histograms_fill(lits, out);
}

#[cfg(test)]
#[allow(dead_code)] // reference shape for the `_into` writer; not every test uses it.
fn segment_histograms(lits: &[u8], n_streams: u32) -> Vec<[u32; 256]> {
    let mut v = Vec::new();
    segment_histograms_into(lits, n_streams, &mut v);
    v
}

/// P10: the four segments are counted in lockstep, each into its own table.
/// That is what `hist_count`'s four sub-tables are for -- consecutive equal
/// bytes increment different tables, so no increment waits on the one before
/// -- with the segments' own tables as the four: no sub-tables to zero (3 KiB
/// a segment) and none to fold in (768 adds a segment). The fourth segment is
/// the shortest; the first three's last bytes are counted after the lockstep.
/// Counts are counts, so the histograms are the same.
fn segment_histograms_fill(lits: &[u8], segs: &mut [[u32; 256]]) {
    debug_assert_eq!(segs.len(), 4);
    let [h0, h1, h2, h3] = segs else {
        return;
    };
    // As RFC 8878's Jump_Table sizes the streams: three segments of
    // `(n + 3) / 4`, the last takes the rest.
    let chunk = lits.len().div_ceil(4);
    let (s0, rest) = lits.split_at(chunk.min(lits.len()));
    let (s1, rest) = rest.split_at(chunk.min(rest.len()));
    let (s2, s3) = rest.split_at(chunk.min(rest.len()));
    for (((&a, &b), &c), &d) in s0.iter().zip(s1).zip(s2).zip(s3) {
        h0[usize::from(a)] += 1;
        h1[usize::from(b)] += 1;
        h2[usize::from(c)] += 1;
        h3[usize::from(d)] += 1;
    }
    let m = s3.len();
    for (h, seg) in [(h0, s0), (h1, s1), (h2, s2)] {
        for &x in seg.get(m..).unwrap_or(&[]) {
            h[usize::from(x)] += 1;
        }
    }
}

/// C's `HIST_count_parallel` shape: a single count table serializes on the
/// store-to-load forward of the SAME slot whenever bytes repeat -- on runs,
/// every increment waits ~5 cycles for the previous one. Four independent
/// sub-tables round-robin the increments so consecutive equal bytes hit
/// different slots; the final fold is 256 adds x 3. Counts are IDENTICAL by
/// commutativity, so this is byte-exact by construction.
#[cfg(feature = "alloc")]
fn hist_count(bytes: &[u8], h: &mut [u32; 256]) {
    let mut h1 = [0u32; 256];
    let mut h2 = [0u32; 256];
    let mut h3 = [0u32; 256];
    let mut it = bytes.chunks_exact(4);
    for c in &mut it {
        h[c[0] as usize] += 1;
        h1[c[1] as usize] += 1;
        h2[c[2] as usize] += 1;
        h3[c[3] as usize] += 1;
    }
    for &b in it.remainder() {
        h[b as usize] += 1;
    }
    for i in 0..256 {
        h[i] += h1[i] + h2[i] + h3[i];
    }
}

crate::scratch::scratch_slot!(SC_STREAMS: Vec<u8>);
crate::scratch::scratch_slot!(SC_SEGS: [u32; 256]);
#[cfg(feature = "alloc")]
crate::scratch::pool_slot!(SC_TREE: u8);

#[allow(dead_code)] // superseded by the in-place writer; kept as its reference shape.
fn encode_4_streams(ct: &HuffCTable, src: &[u8]) -> Result<Vec<u8>, Error> {
    encode_4_streams_into(ct, src, Vec::new())
}

/// ALLOC-12: build the 4-stream section into a caller-supplied buffer.
#[cfg(feature = "alloc")]
fn encode_4_streams_into(ct: &HuffCTable, src: &[u8], outbuf: Vec<u8>) -> Result<Vec<u8>, Error> {
    // ALLOC-2: six allocations per call became one. `streams` itself and the
    // four buffers `encode_stream` returned were all dropped at the end of this
    // function, so they recycle: the pool hands each stream its previous
    // buffer, and the pool is handed back on every exit including the `?`s.
    // Only `out` still allocates, and it is the value returned.
    let chunk = src.len().div_ceil(4);
    let mut streams = crate::scratch::lease_pool(&SC_STREAMS);
    let mut off = 0usize;
    for i in 0..4 {
        let end = if i == 3 {
            src.len()
        } else {
            (off + chunk).min(src.len())
        };
        let piece = &src[off..end];
        if piece.is_empty() {
            return Err(Error::Corruption);
        }
        // Reuse slot `i`'s buffer from the previous block if the pool kept it.
        let reuse = streams.get_mut(i).map(core::mem::take).unwrap_or_default();
        let s = ct.encode_stream_into(piece, reuse)?;
        if s.len() > 65535 {
            return Err(Error::Corruption);
        }
        if i < streams.len() {
            streams[i] = s;
        } else {
            streams.push(s);
        }
        off = end;
    }
    let body: usize = streams.iter().map(|s| s.len()).sum();
    let mut out = outbuf;
    out.clear();
    out.reserve(6 + body);
    // The loop above pushes exactly four streams or returns `Err`, so a slice
    // pattern states the length structurally instead of re-proving it three
    // times. These were the last three panic sites in the file.
    let [s0, s1, s2, _s3] = &streams[..] else {
        return Err(Error::Corruption);
    };
    out.extend_from_slice(&(s0.len() as u16).to_le_bytes());
    out.extend_from_slice(&(s1.len() as u16).to_le_bytes());
    out.extend_from_slice(&(s2.len() as u16).to_le_bytes());
    for s in streams.iter() {
        out.extend_from_slice(s);
    }
    Ok(out)
}

#[cfg(feature = "alloc")]
#[allow(dead_code)] // superseded by the in-place writer; kept as its reference shape.
fn pack_huff_section(
    lit_type: u8,
    n_streams: u32,
    regen: u32,
    tree: &[u8],
    body: &[u8],
) -> Result<Vec<u8>, Error> {
    pack_huff_section_into(lit_type, n_streams, regen, tree, body, Vec::new())
}

fn pack_huff_section_into(
    lit_type: u8,
    n_streams: u32,
    regen: u32,
    tree: &[u8],
    body: &[u8],
    outbuf: Vec<u8>,
) -> Result<Vec<u8>, Error> {
    let csize = (tree.len() + body.len()) as u32;
    let mut out = write_lit_huff_header_into(lit_type, n_streams, regen, csize, outbuf)?;
    out.extend_from_slice(tree);
    out.extend_from_slice(body);
    Ok(out)
}

/// The most literals [`literals_worth_huffman`] samples.
#[cfg(feature = "alloc")]
const WORTH_SAMPLE: usize = 1024;

/// Cheap sample: skip Huffman when the alphabet looks uniform (incompressible).
/// C `ZSTD_compressLiterals` bails out the same way instead of encoding then discarding.
#[cfg(feature = "alloc")]
pub(crate) fn literals_worth_huffman(lits: &[u8]) -> bool {
    const SAMPLE: usize = WORTH_SAMPLE;
    if lits.len() < 64 {
        return true;
    }
    let mut freq = [0u32; 256];
    // ODD stride. `len/SAMPLE` is a power of two on 128 KiB blocks, and a
    // power-of-two stride ALIASES with the period of fixed-width binary
    // content: x-ray is 16-bit samples, so an even step only ever lands on
    // one byte-phase and histograms half the data. Measured: x-ray size
    // ratio 1.030 vs 1.159 purely from the stride landing differently.
    // `| 1` makes the walk cycle through every phase.
    let step = ((lits.len() / SAMPLE).max(1)) | 1;
    let mut n = 0u32;
    let mut i = 0usize;
    while i < lits.len() && n < SAMPLE as u32 {
        freq[lits[i] as usize] += 1;
        i += step;
        n += 1;
    }
    worth_huffman_from(&freq, n, lits.len())
}

/// The test of [`literals_worth_huffman`] on a sample's histogram: `freq`
/// counts `n` sampled literals of a section of `len`.
///
/// P10: for a section of at most `WORTH_SAMPLE` literals the sample is every
/// literal in order, so `encode_literals_section_into` runs this on the
/// histogram it builds anyway instead of counting the literals twice.
#[cfg(feature = "alloc")]
fn worth_huffman_from(freq: &[u32; 256], n: u32, len: usize) -> bool {
    if n == 0 {
        return true;
    }
    // BRICK 86: this used to be `max * 8 >= n` -- "some byte is >= 12.5% of the
    // sample". That measures PEAK FREQUENCY, but what decides whether Huffman
    // pays is ENTROPY. Text over a moderate alphabet with no dominant symbol
    // fails the peak test and is emitted RAW even though Huffman would win
    // ~30% on it. Measured on jsonlog-16m: 4,069,169 literal bytes went out as
    // a 3,797,461-byte section -- a 0.93 ratio, i.e. essentially uncompressed --
    // while C's literals section was 2,052,405. That single gate was **87% of
    // our whole size gap** on that corpus.
    //
    // Use the collision entropy of the sample instead:
    //   H2 = -log2( sum p^2 ),  worth trying when H2 <= 7 bits/symbol
    //   => sum(f^2)/n^2 >= 2^-7  =>  sum(f^2) * 128 >= n^2
    // SAMPLE is 1024, not 256, for ESTIMATOR MARGIN. With 256 samples over a
    // 256-symbol alphabet, uniform random data gives sum(f^2) ~ 511 against
    // n^2 = 65536, and 511*128 = 65408 -- within 0.2% of the threshold, so
    // noise flips it ~half the time and incompressible blocks pay for a full
    // Huffman attempt that is always discarded (measured: incomp-32m compress
    // 6640 -> 2020 MB/s at SAMPLE=256, with byte-identical output). At 1024
    // the expected random sum(f^2) is ~5116 against n^2 = 1048576, a 1.6x
    // margin on the reject side.
    //
    // Integer-only, so this stays no_std-clean, and it is strictly MORE
    // permissive than the peak test (a dominant symbol makes sum(f^2) large
    // too). Uniform random bytes still fail: 256 samples over 256 values give
    // sum(f^2) ~ 256 against n^2 = 65536, and 256*128 < 65536.
    //
    // Being too permissive is the SAFE direction: the caller keeps `raw_len` as
    // the baseline and only emits Huffman if it actually comes out smaller, so
    // a false positive costs encode time, never bytes.
    // BRICK 88: TREE AMORTIZATION. Entropy alone decides whether Huffman codes
    // the BODY smaller; it says nothing about whether the section can pay for
    // the WEIGHT TABLE it must carry (~`distinct/2` bytes, 4 bits per symbol).
    // When the alphabet is large relative to the SECTION, no distribution can
    // pay that back.
    //
    // `versions-16m` L1 is the case that exposed it: 31,047 literal bytes over
    // 128 blocks -- ~304 bytes per block across ~200 distinct symbols, so a
    // ~100-byte tree sits against a 304-byte section. The H2 test accepted 102
    // of 128 blocks, every one of which then lost to raw (`raw_won=102`), and
    // the ctable build plus `write_tree` cost 2.24 ms to process 31 KB of
    // literals -- 13.8 MB/s, which is what halved L1 compress on that corpus.
    //
    // `distinct` comes from the SAMPLE, so for a section longer than the sample
    // it UNDERCOUNTS, and the test fires less often than the true alphabet
    // warrants -- the safe direction, and it is why this cannot regress the
    // large-literal corpora the entropy fix was built for.
    let distinct = freq.iter().filter(|&&f| f != 0).count() as u64;
    if distinct.saturating_mul(2) >= len as u64 {
        return false;
    }
    let sum_sq: u64 = freq.iter().map(|&f| u64::from(f) * u64::from(f)).sum();
    sum_sq.saturating_mul(128) >= u64::from(n) * u64::from(n)
}

/// Sample peak in 0..=1000 (`max_freq * 1000 / n_sampled`). 0 if too small to
/// sample, and 0 without `profile`: the peak only feeds the block taps, which
/// are no-ops then, and the optimizer kept the count for its bounds checks (1.8K
/// instructions of a 1 KiB message at L1).
#[cfg(feature = "alloc")]
pub(crate) fn lit_sample_peak(lits: &[u8]) -> u32 {
    const SAMPLE: usize = 256;
    if !cfg!(feature = "profile") || lits.len() < 64 {
        return 0;
    }
    let mut freq = [0u32; 256];
    let step = (lits.len() / SAMPLE).max(1);
    let mut n = 0u32;
    let mut i = 0usize;
    while i < lits.len() && n < SAMPLE as u32 {
        freq[lits[i] as usize] += 1;
        i += step;
        n += 1;
    }
    if n == 0 {
        return 0;
    }
    let mut max = 0u32;
    for f in freq {
        if f > max {
            max = f;
        }
    }
    max.saturating_mul(1000) / n
}

/// Encode a literals section: raw, RLE, Huffman (1/4-stream), or treeless.
///
/// Returns the RFC 8878 literals header+payload and whether a new Huffman table
/// should be remembered for later treeless blocks.
#[cfg(feature = "alloc")]
#[inline(always)]
/// Append the literals section for `lits` to `dst`.
///
/// Takes `dst` rather than returning a `Vec` so the four decided-immediately
/// arms (empty, RLE, tiny, not-worth-Huffman) can write their bytes ONCE. Only
/// the Huffman arm needs a staging buffer, because its candidates compete on
/// encoded size and the winner is not known until they are all built.
pub(crate) fn encode_literals_section_into(
    dst: &mut Vec<u8>,
    lits: &[u8],
    prev: Option<&HuffCTable>,
) -> Result<HuffUpdate, Error> {
    let n = lits.len() as u32;
    if n == 0 {
        dst.push(0);
        return Ok(HuffUpdate::Unchanged);
    }
    let all_same = n >= 2 && lits.iter().all(|&b| b == lits[0]);
    if all_same {
        write_raw_or_rle_into(dst, lits, true);
        return Ok(HuffUpdate::Unchanged);
    }
    // BRICK 60: do NOT materialize the raw section just to hold a baseline
    // LENGTH. It is a full copy of every literal byte, and on Huffman-friendly
    // content (mr: 6.9 MB of literals, Huffman 61.3% of encode) it is thrown
    // away every time. Its size is exact arithmetic -- `hdr + n` -- so carry the
    // NUMBER and build the bytes only if raw actually wins.
    if n < 8 {
        write_raw_or_rle_into(dst, lits, false);
        return Ok(HuffUpdate::Unchanged);
    }
    // A longer section is sampled: test it before counting it.
    if n as usize > WORTH_SAMPLE && !literals_worth_huffman(lits) {
        write_raw_or_rle_into(dst, lits, false);
        return Ok(HuffUpdate::Unchanged);
    }
    // libzstd `ZSTD_compressLiterals`: 1-stream iff regen < 256, else 4-stream.
    let preferred: u32 = if n >= 256 { 4 } else { 1 };

    // BRICK 61: build the new table + tree FIRST. This is PURE COMPUTATION --
    // it emits nothing and mutates nothing -- so hoisting it above the previous
    // -table attempt cannot change which section wins. It buys the size we need
    // to prove the speculative encode futile.
    // BRICK 74: ONE pass over the literals, not two.
    //
    // Brick 61 added `segment_histograms` (a full O(n) walk) while
    // `build_ctable(lits)` was already doing its own full O(n) histogram --
    // so a block with a usable previous table walked 24.4 MB of mozilla's
    // literals TWICE. A brick that removes expensive work can still add
    // cheaper work nobody counted.
    //
    // The per-segment histograms SUM to the whole-input histogram, so build
    // them once and derive the overall frequencies from them. Byte-identical:
    // `build_ctable_from_freq` receives exactly the counts `build_ctable`
    // would have computed. Costs no extra work when there is no previous
    // table either -- a segment histogram is the same increments as a whole
    // one, just indexed by segment.
    // ALLOC-6: leased -- `segs` never escapes this function.
    let mut segs = crate::scratch::lease(&SC_SEGS);
    segment_histograms_into(lits, preferred, &mut segs);
    let mut freq = [0u32; 256];
    for h in segs.iter() {
        for (s, &c) in h.iter().enumerate() {
            freq[s] += c;
        }
    }
    // P10: a section of at most WORTH_SAMPLE literals is sampled whole, so the
    // sample's histogram is `freq` and the test runs on it; counting the
    // literals a second time for it was 6.5K instructions in a 1 KiB message.
    if n >= 64 && n as usize <= WORTH_SAMPLE && !worth_huffman_from(&freq, n, lits.len()) {
        write_raw_or_rle_into(dst, lits, false);
        return Ok(HuffUpdate::Unchanged);
    }

    crate::prof::note_lit_try(0);
    let raw_len = raw_section_len(n);
    // `None` = raw is still the best candidate.
    let mut best: Option<Vec<u8>> = None;
    let mut best_len = raw_len;
    let mut update = HuffUpdate::Unchanged;

    // Explicit match, not `.and_then(closure)`: the closure outlines and
    // carries write_tree's shifts as baseline code inside the twin.
    let new_tbl = match build_ctable_from_freq(&freq) {
        Ok(ct) => match write_tree(&ct) {
            Ok(t) => Some((ct, t)),
            Err(_) => None,
        },
        Err(_) => None,
    };

    if let Some(prev_ct) = prev {
        #[cfg(feature = "profile")]
        {
            // E11 census: `covers(lits)` walked this many literal bytes; the
            // histogram form walks 256 regardless. A count, not a clock.
            E11_WALKED
                .0
                .fetch_add(lits.len() as u64, core::sync::atomic::Ordering::Relaxed);
            E11_WALKED
                .1
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        if prev_ct.covers_freq(&freq) {
            // Can the previous table possibly win? The new table is Huffman-
            // OPTIMAL for these frequencies, so `body_new <= body_prev` always;
            // prev can only win by saving the tree. If it loses by more than the
            // tree plus a header-slack margin, encoding it is provably wasted.
            //
            // `body_bytes_exact` returning `Some` also means the 4-stream encode
            // would SUCCEED (same coverage and 65535 checks), so the 1-stream
            // retry below would not have run either.
            let futile = match &new_tbl {
                Some((ct, tree)) => {
                    match (
                        body_bytes_exact(prev_ct, &segs, preferred),
                        body_bytes_exact(ct, &segs, preferred),
                    ) {
                        (Some(bp), Some(bn)) => bp >= bn + tree.len() + 8,
                        _ => false,
                    }
                }
                None => false,
            };
            if futile {
                crate::prof::note_lit_try(6);
            }
            if !futile {
                crate::prof::note_lit_try(1);
                if let Some(sec) = try_huff_section(3, preferred, n, &[], prev_ct, lits) {
                    if sec.len() < best_len {
                        crate::prof::note_lit_try(2);
                        best_len = sec.len();
                        if let Some(old) = best.replace(sec) {
                            sec_pool_give(old);
                        }
                        update = HuffUpdate::Unchanged;
                    }
                } else if preferred == 4 {
                    if let Some(sec) = try_huff_section(3, 1, n, &[], prev_ct, lits) {
                        if sec.len() < best_len {
                            best_len = sec.len();
                            if let Some(old) = best.replace(sec) {
                                sec_pool_give(old);
                            }
                            update = HuffUpdate::Unchanged;
                        }
                    }
                }
            }
        }
    }

    // ALLOC-15: `new_tbl`'s tree is consumed by `try_huff_section` (which copies
    // it into the section) and then dropped -- give it back on the way out.
    // The new table is Huffman-OPTIMAL for these frequencies, so `body_new <=
    // body_prev` always and this candidate is the one that usually wins. Append
    // it STRAIGHT INTO `dst` and truncate on the rare loss, instead of packing
    // every candidate into a staging buffer and copying the winner out.
    let mark = dst.len();
    let mut in_dst = 0usize;
    if let Some((ct, tree)) = new_tbl {
        {
            crate::prof::note_lit_try(3);
            let appended =
                try_huff_section_append(dst, 2, preferred, n, &tree, &ct, lits).or_else(|| {
                    if preferred == 4 {
                        dst.truncate(mark);
                        try_huff_section_append(dst, 2, 1, n, &tree, &ct, lits)
                    } else {
                        None
                    }
                });
            match appended {
                Some(len) if len < best_len => {
                    crate::prof::note_lit_try(4);
                    // `best_len` is not updated: this is the LAST candidate, so
                    // nothing compares against it again, and the emitted length
                    // travels in `in_dst`.
                    in_dst = len;
                    if let Some(old) = best.take() {
                        sec_pool_give(old);
                    }
                    // ALLOC-11: MOVE, don't clone -- the clone was copying a
                    // 12 KiB table for nothing.
                    update = HuffUpdate::New(ct);
                }
                // Lost (or failed): rewind, leaving whatever `best` holds.
                _ => dst.truncate(mark),
            }
        }
        give_tree_buf(tree);
    }

    // Raw only gets built if nothing beat it -- and now it is never BUILT at
    // all, it is written straight out.
    let Some(best) = best else {
        if in_dst > 0 {
            // The winner is already in `dst`; nothing to copy and nothing to
            // pool. This is the zero-copy path.
            crate::prof::note_lit_margin(raw_len, in_dst);
            return Ok(update);
        }
        crate::prof::note_lit_try(5);
        let raw_bytes = raw_section_len(n);
        write_raw_or_rle_into(dst, lits, false);
        crate::prof::note_lit_margin(raw_len, raw_bytes);
        return Ok(update);
    };
    // PROMETHEUS margin tap. Measured against `best.len()`, the section ACTUALLY
    // emitted -- NOT against `best_len`, which the new-table branch above leaves
    // stale (it assigns `best` without lowering `best_len`, since it is the last
    // comparison). Tapping `best_len` reported a perfect hole across four
    // buckets, which is what a stale variable looks like, not a distribution.
    crate::prof::note_lit_margin(raw_len, best.len());
    // The previous-table candidate won, so it is in a staging buffer and still
    // has to be copied. When the NEW-table candidate wins -- the common case --
    // this is skipped entirely because it is already in `dst`.
    crate::copies::add(crate::copies::C_SECTION_TO_DST, best.len());
    dst.extend_from_slice(&best);
    sec_pool_give(best);
    Ok(update)
}

/// Allocating wrapper. Tests assert on the section bytes; production uses the
/// `_into` form so the bytes are written once.
#[cfg(test)]
pub(crate) fn encode_literals_section(
    lits: &[u8],
    prev: Option<&HuffCTable>,
) -> Result<(Vec<u8>, HuffUpdate), Error> {
    let mut v = Vec::new();
    let u = encode_literals_section_into(&mut v, lits, prev)?;
    Ok((v, u))
}

#[cfg(feature = "alloc")]
/// `try_huff_section`, appending onto `dst` instead of returning a `Vec`.
///
/// Returns the number of bytes appended, or `None` (having appended nothing) if
/// the encode failed.
///
/// THE STREAMS ARE CODED IN PLACE. This used to code each stream into a
/// pooled buffer, concatenate the four (with their jump table) into a body
/// buffer, and append the body after the header and tree -- every coded
/// literal byte written once and copied twice (callgrind, mozilla L1: 23.6M
/// executed in `memcpy` from `encode_4_streams_into` and this function).
/// libzstd codes into `dst` directly. Here the header's slot is reserved at
/// the size class `regen` alone selects, the tree and a zeroed jump table
/// follow, and each stream is coded onto the end of `dst`. The header is
/// written last, once `csize` is known; its class is the larger of the two
/// lengths', so it can only GROW past the reservation (`csize > regen`, a
/// section that loses to raw anyway), and then the body moves up to make room.
///
/// Same bytes, same `Some`/`None` on every input: the stream bytes are the
/// stream bytes, the layout is the one `encode_4_streams_into` and
/// `pack_huff_section_append` built, and the three failures -- an empty
/// piece, a stream over 65535 bytes, a header that cannot express `csize` --
/// are the three they returned, tested in their order.
fn try_huff_section_append(
    dst: &mut Vec<u8>,
    lit_type: u8,
    n_streams: u32,
    regen: u32,
    tree: &[u8],
    ct: &HuffCTable,
    lits: &[u8],
) -> Option<usize> {
    let mark = dst.len();
    let mut h = [0u8; 5];
    // The class `regen` alone selects: `csize = 0` can never raise it, and a
    // header that fails here fails for every `csize`.
    let hn_guess = lit_huff_header_bytes(lit_type, n_streams, regen, 0, &mut h).ok()?;
    dst.extend_from_slice(&h[..hn_guess]);
    dst.extend_from_slice(tree);
    let body_start = dst.len();
    let fail = |dst: &mut Vec<u8>| {
        dst.truncate(mark);
        None
    };
    if n_streams == 1 {
        if ct.encode_stream_append(lits, dst).is_err() {
            return fail(dst);
        }
    } else {
        let jt = dst.len();
        dst.extend_from_slice(&[0u8; 6]);
        let chunk = lits.len().div_ceil(4);
        let mut sizes = [0u16; 3];
        let mut off = 0usize;
        for i in 0..4 {
            let end = if i == 3 {
                lits.len()
            } else {
                (off + chunk).min(lits.len())
            };
            let piece = &lits[off..end];
            if piece.is_empty() {
                return fail(dst);
            }
            let Ok(n) = ct.encode_stream_append(piece, dst) else {
                return fail(dst);
            };
            if n > 65535 {
                return fail(dst);
            }
            if let Some(s) = sizes.get_mut(i) {
                *s = n as u16;
            }
            off = end;
        }
        for (i, s) in sizes.iter().enumerate() {
            dst[jt + 2 * i..jt + 2 * i + 2].copy_from_slice(&s.to_le_bytes());
        }
    }
    let body_len = dst.len() - body_start;
    crate::copies::add(crate::copies::C_HUFF_EMIT, body_len);
    let csize = (tree.len() + body_len) as u32;
    let Ok(hn) = lit_huff_header_bytes(lit_type, n_streams, regen, csize, &mut h) else {
        return fail(dst);
    };
    debug_assert!(hn >= hn_guess);
    if hn > hn_guess {
        // Rare: `csize > regen` moved the header to a larger class.
        let old_len = dst.len();
        dst.resize(old_len + (hn - hn_guess), 0);
        dst.copy_within(mark + hn_guess..old_len, mark + hn);
    }
    dst[mark..mark + hn].copy_from_slice(&h[..hn]);
    Some(hn + tree.len() + body_len)
}

fn try_huff_section(
    lit_type: u8,
    n_streams: u32,
    regen: u32,
    tree: &[u8],
    ct: &HuffCTable,
    lits: &[u8],
) -> Option<Vec<u8>> {
    // ALLOC-12: `body` never escapes -- `pack_huff_section` copies it into the
    // section it returns -- so it comes from a pool and goes back. This runs
    // once per literal-section CANDIDATE, and a block tries several.
    //
    // The `?` on a failed encode skips the give-back; that path is an error
    // return, so the buffer is simply not recycled that time rather than lost.
    let buf = body_pool_take();
    let body = if n_streams == 1 {
        ct.encode_stream_into(lits, buf).ok()?
    } else {
        encode_4_streams_into(ct, lits, buf).ok()?
    };
    // Census: every CANDIDATE built, and the body bytes `pack_huff_section_into`
    // copies into it. Compared against sections emitted, this says whether the
    // winner could have been written straight into `dst` -- a ratio near 1 means
    // the staging buffer usually serves a single uncontested candidate.
    crate::copies::add(crate::copies::C_HUFF_EMIT, body.len());
    let sec = pack_huff_section_into(lit_type, n_streams, regen, tree, &body, sec_pool_take()).ok();
    body_pool_give(body);
    sec
}

/// ALLOC-13: every literal-section CANDIDATE is recyclable, including the
/// winner. The losers are dropped as `best` is replaced, and the winner is
/// `extend_from_slice`d into `dst` by `write_literals_inner` and dropped there
/// too -- so no section Vec ever escapes the block. A block builds several.
#[cfg(all(feature = "std", feature = "alloc"))]
fn sec_pool_take() -> Vec<u8> {
    SC_SEC.with(|c| c.borrow_mut().pop()).unwrap_or_default()
}
#[cfg(all(feature = "std", feature = "alloc"))]
pub(crate) fn sec_pool_give(v: Vec<u8>) {
    if v.capacity() == 0 {
        return;
    }
    SC_SEC.with(|c| {
        let mut p = c.borrow_mut();
        if p.len() < 6 {
            p.push(v);
        }
    });
}
#[cfg(all(feature = "std", feature = "alloc"))]
thread_local! {
    static SC_SEC: core::cell::RefCell<Vec<Vec<u8>>> =
        const { core::cell::RefCell::new(Vec::new()) };
}
#[cfg(not(all(feature = "std", feature = "alloc")))]
fn sec_pool_take() -> Vec<u8> {
    Vec::new()
}
#[cfg(not(all(feature = "std", feature = "alloc")))]
pub(crate) fn sec_pool_give(_v: Vec<u8>) {}

#[cfg(all(feature = "std", feature = "alloc"))]
fn body_pool_take() -> Vec<u8> {
    SC_BODY.with(|c| c.borrow_mut().pop()).unwrap_or_default()
}
#[cfg(all(feature = "std", feature = "alloc"))]
fn body_pool_give(v: Vec<u8>) {
    if v.capacity() == 0 {
        return;
    }
    SC_BODY.with(|c| {
        let mut p = c.borrow_mut();
        if p.len() < 4 {
            p.push(v);
        }
    });
}
#[cfg(all(feature = "std", feature = "alloc"))]
thread_local! {
    static SC_BODY: core::cell::RefCell<Vec<Vec<u8>>> =
        const { core::cell::RefCell::new(Vec::new()) };
}
#[cfg(not(all(feature = "std", feature = "alloc")))]
fn body_pool_take() -> Vec<u8> {
    Vec::new()
}
#[cfg(not(all(feature = "std", feature = "alloc")))]
fn body_pool_give(_v: Vec<u8>) {}

#[cfg(feature = "alloc")]
#[cfg(test)]
fn huff_section_roundtrips(sec: &[u8], lits: &[u8]) -> bool {
    if sec.is_empty() {
        return false;
    }
    let lit_type = sec[0] & 3;
    let size_fmt = (sec[0] >> 2) & 3;
    let n_streams = match (lit_type, size_fmt) {
        (2, 0) => 1,
        (2, 1..=3) => 4,
        _ => return false,
    };
    let hlen = match size_fmt {
        0 | 1 => 3,
        2 => 4,
        3 => 5,
        _ => return false,
    };
    if sec.len() <= hlen {
        return false;
    }
    let payload = &sec[hlen..];
    let hdr_csize = match size_fmt {
        0 | 1 => (((u32::from(sec[1]) >> 6) + (u32::from(sec[2]) << 2)) & 0x3FF) as usize,
        2 => ((u32::from(sec[2]) >> 2) + (u32::from(sec[3]) << 6)) as usize & 0x3FFF,
        3 => {
            ((u32::from(sec[2]) >> 6) + (u32::from(sec[3]) << 2) + (u32::from(sec[4]) << 10))
                as usize
                & 0x3FFFF
        }
        _ => return false,
    };
    if hdr_csize != payload.len() {
        return false;
    }
    let Ok((table, tree)) = read_table(None, payload, Tables::X2) else {
        return false;
    };
    if tree > payload.len() {
        return false;
    }
    huff_body_roundtrips(&table, &payload[tree..], lits, n_streams)
}

#[cfg(test)]
fn huff_body_roundtrips(table: &HuffmanTable, body: &[u8], lits: &[u8], n_streams: u32) -> bool {
    let mut out = vec![0u8; lits.len()];
    if n_streams == 1 {
        if table.decode_stream(body, &mut out).is_err() {
            return false;
        }
        return out == lits;
    }
    if body.len() < 6 {
        return false;
    }
    let s1 = u16::from_le_bytes([body[0], body[1]]) as usize;
    let s2 = u16::from_le_bytes([body[2], body[3]]) as usize;
    let s3 = u16::from_le_bytes([body[4], body[5]]) as usize;
    let total = body.len() - 6;
    if s1 + s2 + s3 > total {
        return false;
    }
    let s4 = total - s1 - s2 - s3;
    let rest = &body[6..];
    let chunk = lits.len().div_ceil(4);
    let mut off = 0usize;
    let mut dst = 0usize;
    let sizes = [s1, s2, s3, s4];
    for (i, &sz) in sizes.iter().enumerate() {
        let end = if i == 3 {
            lits.len()
        } else {
            (dst + chunk).min(lits.len())
        };
        if off + sz > rest.len() || dst > end {
            return false;
        }
        if table
            .decode_stream(&rest[off..off + sz], &mut out[dst..end])
            .is_err()
        {
            return false;
        }
        off += sz;
        dst = end;
    }
    out == lits
}

#[cfg(feature = "alloc")]
/// Byte length `write_raw_or_rle(lits, false)` would produce, without building
/// it. Mirrors that function's header sizing exactly (brick 60).
#[cfg(feature = "alloc")]
fn raw_section_len(n: u32) -> usize {
    let hdr = if n < 32 {
        1
    } else if n < 4096 {
        2
    } else {
        3
    };
    hdr + n as usize
}

/// Append the raw/RLE literals section straight to `dst`.
///
/// COPY ELIMINATION: the `Vec`-returning twin below built the section into a
/// fresh allocation which the caller then copied into `dst` and dropped -- so
/// every raw literal byte was moved TWICE after already being staged out of
/// `src`, three touches for a byte the format says to store verbatim. Writing
/// through `dst` removes the allocation and one full traversal of the literals.
fn write_raw_or_rle_into(dst: &mut Vec<u8>, lits: &[u8], rle: bool) {
    let (hdr, hn, body) = raw_or_rle_parts(lits, rle);
    crate::copies::add(crate::copies::C_SECTION_TO_DST, hn + body.len());
    dst.extend_from_slice(&hdr[..hn]);
    dst.extend_from_slice(body);
}

/// The header bytes and payload slice, shared by both forms so they cannot
/// drift -- this is a format-visible layout.
#[inline]
fn raw_or_rle_parts(lits: &[u8], rle: bool) -> ([u8; 3], usize, &[u8]) {
    // C12: eight `Vec` plumbing sites became two. The header is at most three
    // bytes across three size classes, and each `push` inlined its own
    // capacity test and grow path -- the same shape as C5, C7 and C11. Staging
    // the header into a fixed `[u8; 3]` publishes all three classes through
    // one `extend_from_slice`, and the payload through a second.
    //
    // This is the RAW/RLE literals fallback, taken only when Huffman does not
    // pay -- so the code it emits is cold, and its size is all it costs.
    // Identical bytes: same fields, same order, same size-class boundaries.
    let n = lits.len() as u32;
    let ty: u8 = if rle { 1 } else { 0 };
    let mut hdr = [0u8; 3];
    let hn: usize = if n < 32 {
        hdr[0] = (n << 3) as u8 | ty;
        1
    } else if n < 4096 {
        hdr[0] = (1 << 2) | ty | ((n & 0xF) << 4) as u8;
        hdr[1] = (n >> 4) as u8;
        2
    } else {
        hdr[0] = (3 << 2) | ty | ((n & 0xF) << 4) as u8;
        hdr[1] = (n >> 4) as u8;
        hdr[2] = (n >> 12) as u8;
        3
    };
    let body: &[u8] = if rle {
        debug_assert!(!lits.is_empty());
        &lits[..lits.len().min(1)]
    } else {
        lits
    };
    (hdr, hn, body)
}

#[cfg(all(test, feature = "alloc"))]
mod tests {

    /// The codes a decode table built from `nbits` assigns, as the encoder
    /// derived them before P7.
    fn dtable_codes(nbits: &[u8; 256]) -> ([u8; 256], [u16; 256]) {
        let max_symbol = nbits.iter().rposition(|&nb| nb > 0).unwrap();
        let huff_log = *nbits.iter().max().unwrap();
        let mut wtmp = [0u8; 256];
        for s in 0..max_symbol {
            if nbits[s] != 0 {
                wtmp[s] = huff_log + 1 - nbits[s];
            }
        }
        let table = table_from_weights(None, &mut wtmp, max_symbol, false).unwrap();
        codes_from_dtable(&table)
    }

    /// The packed code words against the branchy form they replaced: present
    /// symbols get their code left-aligned with the length in the low bits,
    /// absent ones stay 0, and so does an absent symbol's entry (the words
    /// rely on it: they are not masked). Alphabets of 2 to 256 symbols. The
    /// codes themselves are checked by
    /// `canonical_codes_are_the_decode_table_codes`.
    #[test]
    fn celt_words_match_the_branchy_form() {
        let mut x = 0xA076_1D64_78BD_642Fu64;
        let mut rand = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let (mut absent_seen, mut full) = (0u32, 0u32);
        for round in 0..3000 {
            let mut freq = [0u32; 256];
            if round % 10 == 0 {
                // Every byte present: the loop runs over all 256.
                for f in freq.iter_mut() {
                    *f = 1 + (rand(5000) >> rand(1 + round % 13)) as u32;
                }
            } else {
                let live = 2 + rand(255) as usize;
                for _ in 0..live {
                    let sym = rand(256) as usize;
                    freq[sym] += 1 + (rand(5000) >> rand(1 + round % 13)) as u32;
                }
            }
            if freq.iter().filter(|&&f| f > 0).count() < 2 {
                continue;
            }
            let ct = build_ctable_from_freq(&freq).expect("ctable");
            full += u32::from(ct.entry.iter().all(|&e| e >> 16 != 0));
            for (i, (&e, &c)) in ct.entry.iter().zip(ct.celt.iter()).enumerate() {
                let nb = e >> 16;
                assert!(nb != 0 || e == 0, "round {round} symbol {i}: entry {e:#x}");
                let want = if nb != 0 {
                    (u64::from(e & 0xFFFF) << (64 - nb)) | u64::from(nb)
                } else {
                    0
                };
                assert_eq!(c, want, "round {round} symbol {i}");
                absent_seen += u32::from(nb == 0 && i < 255);
            }
        }
        assert!(absent_seen > 10_000, "{absent_seen}");
        assert_eq!(full, 300, "full alphabets");
    }

    /// P7: `canonical_codes` gives every complete code the codes its decode
    /// table assigns, and refuses every code that is not complete.
    #[test]
    fn canonical_codes_are_the_decode_table_codes() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut rand = move |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        for _ in 0..3000 {
            // A random complete code: split random leaves of a one-leaf tree,
            // never past MAX_BITS, until it has `n` of them.
            let n = 2 + rand(255);
            let mut depths = vec![0u8];
            while depths.len() < n {
                let i = rand(depths.len());
                if depths[i] < MAX_BITS {
                    depths[i] += 1;
                    depths.push(depths[i]);
                }
            }
            // On random symbols, leaving the others absent.
            let mut syms: Vec<usize> = (0..256).collect();
            for i in (1..256).rev() {
                syms.swap(i, rand(i + 1));
            }
            let mut nbits = [0u8; 256];
            for (&s, &d) in syms.iter().zip(&depths) {
                nbits[s] = d;
            }
            let max_symbol = nbits.iter().rposition(|&nb| nb > 0).unwrap();
            let huff_log = *nbits.iter().max().unwrap();
            let (want_nbits, want_code) = dtable_codes(&nbits);
            assert_eq!(want_nbits, nbits);
            assert_eq!(
                canonical_codes(&nbits, max_symbol, huff_log),
                Some(want_code)
            );

            // One symbol fewer leaves a gap; one more oversubscribes.
            let mut short = nbits;
            short[syms[rand(n)]] = 0;
            let short_max = short.iter().rposition(|&nb| nb > 0).unwrap();
            assert_eq!(canonical_codes(&short, short_max, huff_log), None);
            if n < 256 {
                let mut over = nbits;
                over[syms[n]] = huff_log;
                let over_max = over.iter().rposition(|&nb| nb > 0).unwrap();
                assert_eq!(canonical_codes(&over, over_max, huff_log), None);
            }
        }
    }

    /// Every code `huffman_nbits` builds is complete, so the encoder never
    /// takes `ctable_from_nbits`'s decode-table fallback.
    #[test]
    fn built_codes_are_complete() {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut rand = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut built = 0;
        for round in 0..3000 {
            let nsym = 2 + rand(255) as usize;
            let mut freq = [0u32; 256];
            for f in freq.iter_mut().take(nsym) {
                // Flat, skewed and extreme (forcing the length limit) mixes.
                *f = match round % 3 {
                    0 => 1 + rand(100) as u32,
                    1 => 1 + (1u32 << rand(16)),
                    _ => 1 + (1u32 << rand(28)),
                };
            }
            let Ok(nbits) = huffman_nbits(&freq) else {
                continue;
            };
            let max_symbol = nbits.iter().rposition(|&nb| nb > 0).unwrap();
            let huff_log = *nbits.iter().max().unwrap();
            assert!(
                canonical_codes(&nbits, max_symbol, huff_log).is_some(),
                "round {round}: incomplete {:?}",
                &nbits[..nsym]
            );
            built += 1;
        }
        assert!(built > 2500, "{built}");
    }

    /// RLE literals (section type 1) emitted directly. The mode-coverage test
    /// in `encode.rs` used to reach this through the match finder's residue,
    /// but repcode-1 search (brick 40) consumes those runs -- so the mode is
    /// gated HERE, on the emit path itself, which cannot be invalidated by a
    /// change in matcher quality.
    #[test]
    fn rle_literals_section_emits_type_1_and_round_trips() {
        for n in [2usize, 7, 63, 64, 300, 5000] {
            let lits = vec![b'q'; n];
            let (sec, upd) = encode_literals_section(&lits, None).expect("rle lits");
            assert!(matches!(upd, HuffUpdate::Unchanged), "n={n}");
            assert_eq!(sec[0] & 3, 1, "n={n}: literals section type must be RLE");
            let mut r = crate::reader::Reader::new(&sec);
            let mut st = crate::compressed::BlockState::new();
            let got = crate::compressed::decode_literals(
                Vec::new(),
                &mut r,
                &mut st,
                crate::compressed::BlockBound::new(crate::frame::BLOCKSIZE_MAX),
            )
            .expect("decode");
            assert_eq!(got, lits, "n={n}");
        }
        let mut mixed = vec![b'q'; 64];
        mixed[10] = b'r';
        let (sec, _) = encode_literals_section(&mixed, None).expect("mixed");
        assert_ne!(sec[0] & 3, 1, "mixed literals must not be RLE");
    }
    use super::*;

    #[test]
    fn huffman_length_sweep() {
        let fox = b"The quick brown fox jumps over the lazy dog. 0123456789.\n";
        for n in [
            8, 9, 16, 31, 32, 63, 64, 127, 128, 224, 255, 256, 267, 400, 512,
        ] {
            let mut src = Vec::new();
            while src.len() < n {
                src.extend_from_slice(fox);
            }
            src.truncate(n);
            let ct = build_ctable(&src).expect("build");
            let stream = ct.encode_stream(&src).expect("encode");
            let mut out = vec![0u8; src.len()];
            ct.table
                .decode_stream(&stream, &mut out)
                .unwrap_or_else(|e| panic!("orig n={n}: {e:?}"));
            assert_eq!(out, src, "orig-table n={n}");
            let mut scalar_d = vec![0u8; src.len()];
            ct.table
                .decode_stream_scalar(&stream, &mut scalar_d)
                .expect("decode scalar");
            assert_eq!(scalar_d, src, "decode unroll vs scalar n={n}");
            let scalar = ct.encode_stream_scalar(&src).expect("scalar");
            assert_eq!(stream, scalar, "unrolled vs per-byte add_bits n={n}");
            let (sec, upd) = encode_literals_section(&src, None).expect("section");
            if n >= 224 {
                assert_eq!(sec[0] & 3, 2, "Huffman Compressed literals n={n}");
                match upd {
                    HuffUpdate::New(_) => {}
                    HuffUpdate::Unchanged => panic!("expected a new Huffman table n={n}"),
                }
                assert!(
                    huff_section_roundtrips(&sec, &src),
                    "read_table section n={n}"
                );
            }
        }
    }

    #[test]
    fn incompressible_literals_stay_raw() {
        let mut src = vec![0u8; 4096];
        let mut x = 0xA5A5_5A5A_u64;
        for b in &mut src {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        assert!(!literals_worth_huffman(&src));
        let (sec, _) = encode_literals_section(&src, None).expect("section");
        assert_eq!(sec[0] & 3, 0, "incomp literals should be raw");
    }

    /// P10 moved the worth test for sections of 64 to `WORTH_SAMPLE` literals
    /// onto the section's own histogram. This pins that it still runs there:
    /// sections whose alphabet is half their length go out raw, as before,
    /// though Huffman would code them smaller (the alphabet rule is a speed
    /// gate). Two fewer distinct bytes and the same section goes Huffman.
    #[test]
    fn wide_alphabet_sections_stay_raw() {
        for len in [64usize, 100, 200, 300, 512] {
            for distinct in [len / 2, len / 2 - 1] {
                // One byte fills what the others leave; each other byte once.
                let mut lits = vec![0u8; len - (distinct - 1)];
                lits.extend((1..distinct).map(|b| b as u8));
                let raw = len + 2;
                let ct = build_ctable(&lits).expect("ctable");
                let streams = if len >= 256 {
                    encode_4_streams(&ct, &lits).expect("4 streams").len()
                } else {
                    ct.encode_stream(&lits).expect("stream").len()
                };
                let huff = write_tree(&ct).expect("tree").len() + streams + 5;
                assert!(huff < raw, "len {len}: Huffman {huff} >= raw {raw}");
                let (sec, _) = encode_literals_section(&lits, None).expect("section");
                if distinct * 2 >= len {
                    assert_eq!(sec[0] & 3, 0, "len {len}, {distinct} distinct: raw");
                    assert_eq!(sec.len(), raw, "len {len}");
                } else {
                    assert_eq!(sec[0] & 3, 2, "len {len}, {distinct} distinct: Huffman");
                }
            }
        }
    }

    #[test]
    fn fox_literals_still_huffman() {
        let fox = b"The quick brown fox jumps over the lazy dog. 0123456789.\n";
        let mut src = Vec::new();
        while src.len() < 512 {
            src.extend_from_slice(fox);
        }
        let ct = build_ctable(&src).expect("build");
        let stream = ct.encode_stream(&src).expect("encode");
        let mut out = vec![0u8; src.len()];
        ct.table.decode_stream(&stream, &mut out).expect("decode");
        assert_eq!(out, src);
        let (sec, _) = encode_literals_section(&src, None).expect("section");
        assert_eq!(sec[0] & 3, 2, "fox text should still Huffman");
    }

    /// The X2 build before it worked by runs, kept as the oracle.
    fn x2_slot_by_slot(table: &[u16], table_log: u8) -> Vec<u32> {
        let n = table.len();
        let log = u32::from(table_log);
        let mut min_nbits = log;
        for &e in table {
            let nb = u32::from(e >> 8);
            if nb > 0 && nb < min_nbits {
                min_nbits = nb;
            }
        }
        let mask = n.saturating_sub(1);
        let mut out = vec![0u32; n];
        for (val, slot) in out.iter_mut().enumerate() {
            let e1 = table[val];
            let s1 = u32::from(e1 as u8);
            let n1 = u32::from(e1 >> 8);
            let leftover = log.saturating_sub(n1);
            if n1 == 0 || leftover < min_nbits {
                *slot = s1 | (n1 << 16) | (1 << 24);
                continue;
            }
            let second_index = (val & ((1usize << leftover) - 1)) << n1;
            let e2 = table[second_index & mask];
            let s2 = u32::from(e2 as u8);
            let n2 = u32::from(e2 >> 8);
            if n2 == 0 || n2 > leftover {
                *slot = s1 | (n1 << 16) | (1 << 24);
            } else {
                *slot = s1 | (s2 << 8) | ((n1 + n2) << 16) | (2 << 24);
            }
        }
        out
    }

    /// The run-by-run X2 build equals the slot-by-slot one, for every table
    /// size and for shallow, deep and lopsided codes.
    #[test]
    fn x2_build_by_runs_matches_slot_by_slot() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut seen = [0u32; 13];
        for round in 0..600 {
            let nsym = 2 + (round * 7) % 255;
            let skew = round % 9;
            let mut src = Vec::new();
            for s in 0..nsym {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let times = 1 + (x % 5) as usize + ((400usize >> (s.min(8) * skew / 4)) & 511);
                src.extend(core::iter::repeat_n(s as u8, times));
            }
            let Ok(ct) = build_ctable(&src) else { continue };
            let Ok(tree) = write_tree(&ct) else { continue };
            let (t, _) = read_table(None, &tree, Tables::X1).expect("own tree");
            seen[t.max_bits as usize] += 1;
            let got = x2_from_x1_into(vec![7; 3], &t.table, t.max_bits);
            assert_eq!(got, x2_slot_by_slot(&t.table, t.max_bits), "round {round}");
            let (wide, log) = upsample_dtable(t.table.clone(), t.max_bits);
            let got = x2_from_x1_into(Vec::new(), &wide, log);
            assert_eq!(got, x2_slot_by_slot(&wide, log), "round {round} upsampled");
        }
        assert!(seen.iter().filter(|&&c| c > 0).count() >= 4, "{seen:?}");
    }

    /// `ensure_x2` on an X1-only table must produce exactly the tables the
    /// eager build does, field for field; and the X1-only table must decode
    /// the same bytes. Alphabets from 2 to 256 symbols cover table logs below,
    /// at and (where the code lengths allow) at `FAST_TABLELOG`.
    #[test]
    fn lazy_x2_matches_eager_build() {
        let mut seen = 0;
        for (n, alpha) in [
            (300usize, 2u32),
            (500, 7),
            (2000, 40),
            (4000, 120),
            (9000, 256),
        ] {
            let mut x = 0x2545_F491_4F6C_DD1Du64 ^ n as u64;
            let src: Vec<u8> = (0..n)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    // Skewed, so the codes have varied lengths.
                    let r = (x % u64::from(alpha)) as u32;
                    ((r * r) / alpha.max(1)) as u8
                })
                .collect();
            let Ok((sec, _)) = encode_literals_section(&src, None) else {
                continue;
            };
            if sec[0] & 3 != 2 {
                continue;
            }
            seen += 1;
            let header_len = match (sec[0] >> 2) & 3 {
                0 | 1 => 3,
                2 => 4,
                _ => 5,
            };
            let payload = &sec[header_len..];
            let (eager, t1) = read_table(None, payload, Tables::X2).unwrap();
            let (mut lazy, t2) = read_table(None, payload, Tables::X1).unwrap();
            assert_eq!(t1, t2);
            assert!(lazy.table_x2.is_empty(), "n={n}: X2 built when not wanted");
            lazy.ensure_x2().unwrap();
            assert_eq!(lazy.max_bits, eager.max_bits, "n={n}");
            assert_eq!(lazy.table, eager.table, "n={n}");
            assert_eq!(lazy.table_x2, eager.table_x2, "n={n}");
            lazy.ensure_x2().unwrap(); // idempotent
            assert_eq!(lazy.table_x2, eager.table_x2, "n={n}");
        }
        assert!(seen >= 3, "too few Huffman sections exercised ({seen})");
    }

    /// A treeless (type 3) section reusing a table that was read X1-only for
    /// a small first section: `ensure_x2` must fill the X2 table in, and the
    /// frame must decode exactly. The libzstd conformance corpus never reaches
    /// this path (census: 0 lazy fills over 1,552 frames), so it gets its own
    /// fixture.
    #[test]
    fn treeless_section_after_small_table_decodes() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut gen = |n: usize| -> Vec<u8> {
            (0..n)
                .map(|i| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    // Every symbol of the 16-letter alphabet in the first 16
                    // bytes, so the first table covers all of the second.
                    if i < 16 {
                        b'a' + i as u8
                    } else {
                        let r = (x % 16) as u8;
                        b'a' + (r * r) / 16
                    }
                })
                .collect()
        };
        let lits1 = gen(200); // < 256: read X1-only
        let (sec1, upd) = encode_literals_section(&lits1, None).unwrap();
        assert_eq!(sec1[0] & 3, 2, "first section must carry a tree");
        let HuffUpdate::New(ct) = upd else {
            panic!("first section must build a table")
        };
        let mut found = None;
        for n in [6000usize, 7000, 5000, 4500] {
            let lits2 = gen(n);
            let (sec2, _) = encode_literals_section(&lits2, Some(&ct)).unwrap();
            if sec2[0] & 3 == 3 {
                found = Some((lits2, sec2));
                break;
            }
        }
        let (lits2, sec2) = found.expect("encoder emitted no treeless section");
        let header_len = match (sec2[0] >> 2) & 3 {
            0 | 1 => 3,
            2 => 4,
            _ => 5,
        };
        let csize = sec2.len() - header_len;
        assert!(super::want_x2(lits2.len(), csize), "fixture must want X2");

        // Sections as blocks without sequences.
        let frame_of = |parts: &[(&Vec<u8>, &Vec<u8>)]| {
            let want: Vec<u8> = parts.iter().flat_map(|p| p.0.clone()).collect();
            let mut frame = Vec::new();
            // 8 KiB window: Block_Maximum_Size must hold the largest section.
            crate::encode::write_frame_header(
                &mut frame,
                want.len() as u64,
                13,
                false,
                Some(want.len() as u64),
                None,
                false,
            );
            for (i, (_, sec)) in parts.iter().enumerate() {
                let mut block = sec.to_vec();
                block.push(0); // Number_of_Sequences = 0
                let last = u32::from(i + 1 == parts.len());
                let hdr = last | (2 << 1) | ((block.len() as u32) << 3);
                frame.extend_from_slice(&hdr.to_le_bytes()[..3]);
                frame.extend_from_slice(&block);
            }
            (frame, want)
        };
        let (frame, want) = frame_of(&[(&lits1, &sec1), (&lits2, &sec2)]);
        // First with the Rust decoder, whose tables these are.
        hufasm::set_hufasm_arm(255);
        #[cfg(feature = "profile")]
        let _ = super::take_x2_lazy_fills();
        assert_eq!(crate::decompress(&frame).unwrap(), want);
        #[cfg(feature = "profile")]
        assert_eq!(
            super::take_x2_lazy_fills(),
            1,
            "the lazy X2 fill did not run"
        );
        for arm in [11, 12, 13, 0] {
            hufasm::set_hufasm_arm(arm);
            assert_eq!(crate::decompress(&frame).unwrap(), want, "arm {arm}");
        }

        // The other way round: a table read for a large section, reused by a
        // small one of four streams and one of a single stream.
        let large = gen(3000);
        let (sec_large, upd) = encode_literals_section(&large, None).unwrap();
        let HuffUpdate::New(ct) = upd else {
            panic!("large section must build a table")
        };
        let (four, one) = (gen(700), gen(200));
        let (sec_four, _) = encode_literals_section(&four, Some(&ct)).unwrap();
        let (sec_one, _) = encode_literals_section(&one, Some(&ct)).unwrap();
        assert_eq!((sec_four[0] & 3, sec_one[0] & 3), (3, 3), "both treeless");
        assert!(sec_four[0] >> 2 & 3 != 0 && sec_one[0] >> 2 & 3 == 0);
        let (frame, want) = frame_of(&[(&large, &sec_large), (&four, &sec_four), (&one, &sec_one)]);
        for arm in [255, 11, 12, 13, 0] {
            hufasm::set_hufasm_arm(arm);
            assert_eq!(crate::decompress(&frame).unwrap(), want, "arm {arm}");
        }
    }

    #[test]
    fn huffman_section_roundtrip_via_read_table() {
        let fox = b"The quick brown fox jumps over the lazy dog. 0123456789.\n";
        let mut src = Vec::new();
        while src.len() < 224 {
            src.extend_from_slice(fox);
        }
        src.truncate(224);
        let (sec, upd) = encode_literals_section(&src, None).expect("section");
        assert_eq!(sec[0] & 3, 2, "expected Compressed Huffman literals");
        match upd {
            HuffUpdate::New(_) => {}
            HuffUpdate::Unchanged => panic!("expected a new Huffman table"),
        }
        // Skip the 3-5 byte literals header and decode the Huffman payload.
        let lit_type = sec[0] & 3;
        let size_fmt = (sec[0] >> 2) & 3;
        let header_len = match (lit_type, size_fmt) {
            (2 | 3, 0 | 1) => 3,
            (2 | 3, 2) => 4,
            (2 | 3, 3) => 5,
            _ => panic!("unexpected header"),
        };
        let payload = &sec[header_len..];
        let (table, tree) = read_table(None, payload, Tables::X2).expect("read_table");
        let mut out = vec![0u8; src.len()];
        table
            .decode_stream(&payload[tree..], &mut out)
            .expect("decode_stream");
        assert_eq!(out, src);

        // Same section inside a real compressed block (nseq=0) through the public decoder.
        let mut frame = Vec::new();
        crate::encode::write_frame_header(
            &mut frame,
            src.len() as u64,
            10,
            true,
            Some(src.len() as u64),
            None,
            false,
        );
        let mut block = sec.clone();
        block.push(0);
        let n = block.len() as u32;
        let hdr = 1u32 | (2 << 1) | (n << 3);
        frame.push(hdr as u8);
        frame.push((hdr >> 8) as u8);
        frame.push((hdr >> 16) as u8);
        frame.extend_from_slice(&block);
        frame.extend_from_slice(&crate::xxh64::content_checksum(&src).to_le_bytes());
        let got = crate::decompress(&frame).expect("frame decode");
        assert_eq!(got, src);
    }

    #[test]
    fn covers_rejects_unseen_symbol() {
        let src = b"aaaaabbbbbccccc";
        let ct = build_ctable(src).expect("build");
        assert!(ct.covers(src));
        assert!(!ct.covers(b"aaaaabbbbbcccccZ"));
    }

    /// E11 gate: the histogram-answered predicate must agree with the O(n)
    /// oracle on every input, including the ones that differ only in a symbol
    /// the table lacks. A disagreement here is a bitstream change.
    #[test]
    fn covers_freq_matches_covers_oracle() {
        let base = b"aaaaabbbbbccccc";
        let ct = build_ctable(base).expect("build");
        let mut cases: Vec<Vec<u8>> = vec![
            base.to_vec(),
            b"aaaaabbbbbcccccZ".to_vec(),
            b"a".to_vec(),
            b"Z".to_vec(),
            Vec::new(),
            b"abcabcabc".to_vec(),
        ];
        // every single-symbol block, so each of the 256 histogram bins is the
        // deciding one exactly once
        for b in 0..=255u8 {
            cases.push(vec![b; 3]);
            cases.push([base.as_slice(), &[b]].concat());
        }
        for c in &cases {
            let mut freq = [0u32; 256];
            for &b in c {
                freq[b as usize] += 1;
            }
            assert_eq!(
                ct.covers_freq(&freq),
                ct.covers(c),
                "covers_freq disagreed with the oracle on {:?}",
                &c[..c.len().min(20)]
            );
        }
    }

    #[test]
    fn encode_stream_unrolled_matches_scalar() {
        let fox = b"The quick brown fox jumps over the lazy dog. 0123456789.\n";
        let mut src = Vec::new();
        while src.len() < 4096 {
            src.extend_from_slice(fox);
        }
        let ct = build_ctable(&src).expect("build");
        for n in 1..=64 {
            let s = &src[..n];
            let a = ct.encode_stream(s).expect("fast");
            let b = ct.encode_stream_scalar(s).expect("scalar");
            assert_eq!(a, b, "n={n}");
        }
        for &n in &[65usize, 127, 128, 255, 256, 257, 511, 512, 1024, 4096] {
            let s = &src[..n.min(src.len())];
            let a = ct.encode_stream(s).expect("fast");
            let b = ct.encode_stream_scalar(s).expect("scalar");
            assert_eq!(a, b, "n={}", s.len());
        }
        let mut noise = vec![0u8; 1024];
        let mut x = 0xC0FF_EE00_u64;
        for b in &mut noise {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        let ct2 = build_ctable(&noise).expect("noise table");
        let a = ct2.encode_stream(&noise).expect("fast");
        let b = ct2.encode_stream_scalar(&noise).expect("scalar");
        assert_eq!(a, b, "noise");

        // Peaked alphabet: a short max_nbits. Must stay byte-identical.
        let mut peaked = vec![b'a'; 4096];
        peaked.extend_from_slice(b"bc");
        let ct3 = build_ctable(&peaked).expect("peaked table");
        let a = ct3.encode_stream(&peaked).expect("fast");
        let b = ct3.encode_stream_scalar(&peaked).expect("scalar");
        assert_eq!(a, b, "peaked");
    }

    /// `emit_celt` has one unroll per `max_nbits` (C's table, two of them with
    /// the group's last symbol masked). Every arm, every length class around
    /// its `K` and `2K` boundaries, against the per-byte `add_bits` oracle.
    #[test]
    fn emit_celt_every_max_nbits_matches_scalar() {
        let mut seen = [false; 12];
        let mut x = 0x9E37_79B9_7F4A_7C15_u64;
        for alpha in 2usize..=256 {
            // Geometric-ish weights over `alpha` symbols: long tails reach
            // max_nbits 11, small alphabets stay short.
            for skew in [1u64, 2, 3, 5, 8] {
                let mut src = Vec::with_capacity(3000);
                while src.len() < 3000 {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    let mut s = (x % alpha as u64) as usize;
                    for _ in 0..skew {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        s = s.min((x % alpha as u64) as usize);
                    }
                    src.push(s as u8);
                }
                let Ok(ct) = build_ctable(&src) else {
                    continue;
                };
                let mx = usize::from(ct.max_nbits);
                if mx < seen.len() && seen[mx] && alpha % 17 != 0 {
                    continue;
                }
                if mx < seen.len() {
                    seen[mx] = true;
                }
                for n in (1..=40).chain([63, 64, 65, 127, 128, 129, 999, 1000, 3000]) {
                    let s = &src[..n.min(src.len())];
                    let a = ct.encode_stream(s).expect("fast");
                    let b = ct.encode_stream_scalar(s).expect("scalar");
                    assert_eq!(a, b, "max_nbits={mx} n={n} alpha={alpha} skew={skew}");
                }
            }
        }
        for (mx, &hit) in seen.iter().enumerate().skip(1) {
            assert!(hit, "no table reached max_nbits={mx}");
        }
    }

    /// P10: up to `WORTH_SAMPLE` literals, the sampled test and the test on
    /// the section's histogram are the same test. Alphabets from 2 to 256
    /// symbols, uniform and skewed, so both answers occur near the threshold.
    #[test]
    fn worth_test_on_the_section_histogram() {
        let mut x = 0xD1B5_4A32_D192_ED03u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let (mut yes, mut no) = (0, 0);
        for case in 0..4000usize {
            let len = 64 + case % (WORTH_SAMPLE - 63);
            let alpha = 2 + next() % 255;
            let skew = case % 3;
            let lits: Vec<u8> = (0..len)
                .map(|_| {
                    let r = next() % alpha;
                    (if skew == 0 { r } else { r.min(next() % alpha) }) as u8
                })
                .collect();
            let mut freq = [0u32; 256];
            for &b in &lits {
                freq[usize::from(b)] += 1;
            }
            let want = literals_worth_huffman(&lits);
            assert_eq!(
                worth_huffman_from(&freq, len as u32, len),
                want,
                "case {case}, len {len}, alphabet {alpha}"
            );
            if want {
                yes += 1;
            } else {
                no += 1;
            }
        }
        assert!(yes > 500 && no > 500, "{yes} worth, {no} not");
    }

    /// P10: the lockstep segment counts are each segment's plain count, at
    /// every length up to 1,100 and with long runs of one byte.
    #[test]
    fn segment_histograms_count_each_segment() {
        let mut x = 0x5851_F42D_4C95_7F2Du64;
        for len in 0..1100usize {
            let lits: Vec<u8> = (0..len)
                .map(|i| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    // Runs every so often: what the four tables are for.
                    if (i / 37) % 3 == 0 {
                        b' '
                    } else {
                        x as u8 % 40
                    }
                })
                .collect();
            let mut got = Vec::new();
            segment_histograms_into(&lits, 4, &mut got);
            let chunk = len.div_ceil(4);
            let mut off = 0;
            for (i, h) in got.iter().enumerate() {
                let end = if i == 3 { len } else { (off + chunk).min(len) };
                let mut want = [0u32; 256];
                for &b in &lits[off..end] {
                    want[usize::from(b)] += 1;
                }
                assert_eq!(h, &want, "len {len}, segment {i}");
                off = end;
            }
            assert_eq!(got.len(), 4);
        }
    }

    /// `limit_nbits` (bit sets) against the scan it replaced, on code
    /// lengths from deep real trees and from arbitrary length vectors.
    #[test]
    fn limit_nbits_matches_scan() {
        let mut x = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for case in 0..4000 {
            let alpha = 2 + (next() % 255) as usize;
            let mut present: Vec<u8> = (0..=255u8)
                .filter(|_| next() % 256 < alpha as u64)
                .collect();
            if present.len() < 2 {
                present = vec![3, 200];
            }
            let mut nb = [0u8; 256];
            for &s in &present {
                // Mostly tree-like depths, sometimes 0 or past the cap.
                nb[s as usize] = match next() % 16 {
                    0 => 0,
                    1 => 12 + (next() % 20) as u8,
                    _ => 1 + (next() % (1 + case % 30) as u64) as u8,
                };
            }
            let max = [11u8, 11, 11, 9, 6, 4][case % 6];
            let (mut a, mut b) = (nb, nb);
            limit_nbits(&mut a, &present, max);
            limit_nbits_scan(&mut b, &present, max);
            assert_eq!(a, b, "case {case}");
        }
        // Real trees: geometric frequencies give depths far past 11.
        for n in [3usize, 17, 64, 200, 256] {
            let mut freq = [0u32; 256];
            for (i, f) in freq.iter_mut().take(n).enumerate() {
                *f = 1 + (1u32 << (i % 31)) / (1 + i as u32);
            }
            let a = huffman_nbits(&freq).expect("tree");
            assert!(a.iter().all(|&v| v <= MAX_BITS));
        }
    }

    /// No symbol to decode still reads the stream: the flag alone passes,
    /// anything more (or no flag) is corrupt.
    #[test]
    fn empty_output_stream_is_consumed_exactly() {
        let ct = build_ctable(b"abracadabra, abracadabra").expect("build");
        assert!(ct.table.decode_stream(&[0x01], &mut []).is_ok());
        let bad: [&[u8]; 7] = [
            &[],
            &[0x00],
            &[0x02],
            &[0x03],
            &[0x80],
            &[0x00, 0x01],
            &[0xff, 0xff, 0x01],
        ];
        for s in bad {
            assert!(ct.table.decode_stream(s, &mut []).is_err(), "{s:02x?}");
        }
    }

    /// The builder P9 replaced (N13's two-queue merge over a node arena, then a
    /// walk of the tree for the depths), kept as the definition of the lengths
    /// `huffman_nbits` must give. Plain `Vec`s instead of leased scratch; the
    /// merge, its tie rule and the walk are as they were.
    fn huffman_nbits_tree(freq: &[u32; 256]) -> Result<[u8; 256], Error> {
        struct Node {
            count: u64,
            left: usize,
            right: usize,
            sym: i16,
        }
        let present: Vec<u8> = (0..256u16)
            .filter(|&s| freq[s as usize] > 0)
            .map(|s| s as u8)
            .collect();
        if present.len() < 2 {
            return Err(Error::Corruption);
        }
        let mut nbits = [0u8; 256];
        if let [a, b] = present[..] {
            nbits[a as usize] = 1;
            nbits[b as usize] = 1;
            return Ok(nbits);
        }
        let mut nodes: Vec<Node> = present
            .iter()
            .map(|&s| Node {
                count: u64::from(freq[s as usize]),
                left: usize::MAX,
                right: usize::MAX,
                sym: i16::from(s),
            })
            .collect();
        // Ascending by count, ties in symbol order.
        let mut leaves: Vec<usize> = (0..nodes.len()).collect();
        leaves.sort_by_key(|&i| nodes[i].count);
        let mut internal: Vec<usize> = Vec::new();
        let (mut li, mut ii) = (0usize, 0usize);
        // The leaf wins a tie; each queue is FIFO.
        let pop = |nodes: &[Node], li: &mut usize, ii: &mut usize, internal: &[usize]| {
            let l = leaves.get(*li).map(|&i| (nodes[i].count, i));
            let x = internal.get(*ii).map(|&i| (nodes[i].count, i));
            match (l, x) {
                (Some((lc, leaf)), Some((xc, _))) if lc <= xc => {
                    *li += 1;
                    leaf
                }
                (_, Some((_, node))) => {
                    *ii += 1;
                    node
                }
                (Some((_, leaf)), None) => {
                    *li += 1;
                    leaf
                }
                (None, None) => unreachable!(),
            }
        };
        while (leaves.len() - li) + (internal.len() - ii) > 1 {
            let a = pop(&nodes, &mut li, &mut ii, &internal);
            let b = pop(&nodes, &mut li, &mut ii, &internal);
            let count = nodes[a].count + nodes[b].count;
            internal.push(nodes.len());
            nodes.push(Node {
                count,
                left: a,
                right: b,
                sym: -1,
            });
        }
        fn walk(nodes: &[Node], i: usize, depth: u8, nbits: &mut [u8; 256]) {
            let node = &nodes[i];
            if node.sym >= 0 {
                nbits[node.sym as usize] = depth.max(1);
                return;
            }
            walk(nodes, node.left, depth.saturating_add(1), nbits);
            walk(nodes, node.right, depth.saturating_add(1), nbits);
        }
        let root = *internal.last().expect("n > 2 makes a node");
        walk(&nodes, root, 0, &mut nbits);
        limit_nbits(&mut nbits, &present, MAX_BITS);
        Ok(nbits)
    }

    /// P9: the in-place builder gives the tree builder's lengths, on
    /// histograms made to tie (few distinct counts), to go deep (geometric
    /// and Fibonacci counts, which need the length limit), to fill every
    /// symbol, to have two or three symbols, and to need every byte of the
    /// radix sort: counts up to u32::MAX, so all four passes run. A dictionary's
    /// literal counts are saturating sums over its samples and can get there.
    #[test]
    fn nbits_in_place_match_the_tree() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut checked = 0;
        for case in 0..6000u32 {
            let mut freq = [0u32; 256];
            let alpha = match case % 5 {
                0 => 2 + (next() % 3) as usize,
                1 => 256,
                _ => 2 + (next() % 255) as usize,
            };
            let syms: Vec<usize> = if alpha == 256 {
                (0..256).collect()
            } else {
                (0..alpha).map(|_| (next() % 256) as usize).collect()
            };
            let kind = (case / 5) % 6;
            // Below 2^24 the sort takes three passes; past it, four.
            let cap = if case % 2 == 0 {
                u32::MAX / 256
            } else {
                u32::MAX
            };
            let (mut f0, mut f1) = (1u64, 1u64);
            for (j, &s) in syms.iter().enumerate() {
                freq[s] = match kind {
                    // Ties: a handful of distinct counts.
                    0 => 1 + (next() % 3) as u32,
                    // Small blocks' spread.
                    1 => 1 + (next() % 200) as u32,
                    // Geometric: deep trees.
                    2 => 1 + (1u32 << (j % 24)) / (1 + (next() % 3) as u32),
                    // Fibonacci: the deepest trees for their total.
                    3 => {
                        let f = f0;
                        (f0, f1) = (f1, f0.saturating_add(f1));
                        f.min(u64::from(cap)) as u32
                    }
                    // Large counts: three radix passes, or all four.
                    4 => (next() % u64::from(cap)) as u32 + 1,
                    // A 128 KiB block's worth, skewed.
                    _ => 1 + (next() % (1 + (next() % 4096))) as u32,
                };
            }
            let got = huffman_nbits(&freq);
            let want = huffman_nbits_tree(&freq);
            assert_eq!(got, want, "case {case}, kind {kind}, alpha {alpha}");
            checked += usize::from(want.is_ok());
        }
        assert!(checked > 5000);
        // The top of the range: every count u32::MAX, and one among ones.
        let mut top = [u32::MAX; 256];
        assert_eq!(huffman_nbits(&top), huffman_nbits_tree(&top));
        top = [1; 256];
        top[200] = u32::MAX;
        assert_eq!(huffman_nbits(&top), huffman_nbits_tree(&top));
        // Fewer than two symbols: both refuse.
        let mut one = [0u32; 256];
        assert!(huffman_nbits(&one).is_err());
        one[7] = 9;
        assert!(huffman_nbits(&one).is_err());
        assert!(huffman_nbits_tree(&one).is_err());
    }

    #[test]
    fn decode_stream_unrolled_matches_scalar() {
        let fox = b"The quick brown fox jumps over the lazy dog. 0123456789.\n";
        let mut src = Vec::new();
        while src.len() < 4096 {
            src.extend_from_slice(fox);
        }
        let ct = build_ctable(&src).expect("build");
        for n in 1..=64 {
            let s = &src[..n];
            let stream = ct.encode_stream_scalar(s).expect("enc");
            let mut a = vec![0u8; n];
            let mut b = vec![0u8; n];
            ct.table.decode_stream(&stream, &mut a).expect("fast");
            ct.table
                .decode_stream_scalar(&stream, &mut b)
                .expect("scalar");
            assert_eq!(a, b, "n={n}");
            assert_eq!(a, s, "roundtrip n={n}");
        }
        for &n in &[65usize, 127, 128, 255, 256, 257, 511, 512, 1024, 4096] {
            let s = &src[..n.min(src.len())];
            let stream = ct.encode_stream_scalar(s).expect("enc");
            let mut a = vec![0u8; s.len()];
            let mut b = vec![0u8; s.len()];
            ct.table.decode_stream(&stream, &mut a).expect("fast");
            ct.table
                .decode_stream_scalar(&stream, &mut b)
                .expect("scalar");
            assert_eq!(a, b, "n={}", s.len());
            assert_eq!(a, s);
        }
        let mut noise = vec![0u8; 1024];
        let mut x = 0xC0FF_EE00_u64;
        for b in &mut noise {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        let ct2 = build_ctable(&noise).expect("noise table");
        let stream = ct2.encode_stream_scalar(&noise).expect("enc");
        let mut a = vec![0u8; noise.len()];
        let mut b = vec![0u8; noise.len()];
        ct2.table.decode_stream(&stream, &mut a).expect("fast");
        ct2.table
            .decode_stream_scalar(&stream, &mut b)
            .expect("scalar");
        assert_eq!(a, b, "noise");
        assert_eq!(a, noise);
    }

    #[test]
    fn encode_4_streams_matches_sequential_1x() {
        let fox = b"The quick brown fox jumps over the lazy dog. 0123456789.\n";
        let mut src = Vec::new();
        while src.len() < 1024 {
            src.extend_from_slice(fox);
        }
        src.truncate(1024);
        let ct = build_ctable(&src).expect("build");
        let four = encode_4_streams(&ct, &src).expect("4x");
        let chunk = src.len().div_ceil(4);
        let mut off = 0usize;
        let mut body = Vec::new();
        let mut hdr = Vec::new();
        for i in 0..4 {
            let end = if i == 3 {
                src.len()
            } else {
                (off + chunk).min(src.len())
            };
            let s = ct.encode_stream(&src[off..end]).expect("1x");
            if i < 3 {
                hdr.extend_from_slice(&(s.len() as u16).to_le_bytes());
            }
            body.extend_from_slice(&s);
            off = end;
        }
        assert_eq!(&four[..6], hdr.as_slice());
        assert_eq!(&four[6..], body.as_slice());
    }

    #[test]
    fn decode_4x_matches_sequential() {
        let fox = b"The quick brown fox jumps over the lazy dog. 0123456789.\n";
        let mut src = Vec::new();
        while src.len() < 1024 {
            src.extend_from_slice(fox);
        }
        src.truncate(1024);
        let ct = build_ctable(&src).expect("build");
        let packed = encode_4_streams(&ct, &src).expect("4x enc");
        let s1 = u16::from_le_bytes([packed[0], packed[1]]) as usize;
        let s2 = u16::from_le_bytes([packed[2], packed[3]]) as usize;
        let s3 = u16::from_le_bytes([packed[4], packed[5]]) as usize;
        let rest = &packed[6..];
        let s4 = rest.len() - s1 - s2 - s3;
        let chunk = src.len().div_ceil(4);
        let mut lock = vec![0u8; src.len()];
        let (d0, r) = lock.split_at_mut(chunk);
        let (d1, r) = r.split_at_mut(chunk);
        let (d2, d3) = r.split_at_mut(chunk);
        ct.table
            .decode_4x(
                &rest[..s1],
                &rest[s1..s1 + s2],
                &rest[s1 + s2..s1 + s2 + s3],
                &rest[s1 + s2 + s3..s1 + s2 + s3 + s4],
                d0,
                d1,
                d2,
                d3,
            )
            .expect("lockstep");
        let mut seq = vec![0u8; src.len()];
        let mut off = 0usize;
        let mut dst = 0usize;
        for (i, &sz) in [s1, s2, s3, s4].iter().enumerate() {
            let end = if i == 3 { seq.len() } else { dst + chunk };
            ct.table
                .decode_stream(&rest[off..off + sz], &mut seq[dst..end])
                .expect("seq");
            off += sz;
            dst = end;
        }
        assert_eq!(lock, seq);
        assert_eq!(lock, src);
    }

    #[test]
    fn select_x2_follows_c_breakpoints() {
        assert!(!select_x2(255, 32), "dst < 256 (1-stream): X1");
        assert!(select_x2(256, 32), "256B Q=2, table already built: X2");
        assert!(select_x2(128 * 1024, 16 * 1024), "128KiB at ~12% : X2");
        assert!(
            !select_x2(128 * 1024, 128 * 1024),
            "Q=15 incompressible: X1"
        );
    }

    #[test]
    fn want_x2_builds_only_what_select_x2_will_use() {
        assert!(!want_x2(255, 32), "below select_x2's floor");
        assert!(!want_x2(4095, 1024), "below X2_BUILD_MIN");
        assert!(want_x2(4096, 1024), "4 KiB at Q=4: built and used");
        assert!(want_x2(128 * 1024, 16 * 1024), "128 KiB at ~12%");
        assert!(
            !want_x2(128 * 1024, 128 * 1024),
            "Q=15: select_x2 declines, so nothing is built"
        );
        // Never build a table the selector would not decode with.
        for dst in [4096usize, 8192, 65536, 131072] {
            for src in (64..dst).step_by(dst / 37 + 1) {
                if want_x2(dst, src) {
                    assert!(select_x2(dst, src), "built but unused: {dst}/{src}");
                }
            }
        }
    }

    /// The weights decoder's 8-symbol fast loop must agree with the
    /// per-symbol oracle (`fse::decompress_weights`, which has no fast loop)
    /// on every real tree AND on every single-bit corruption of it: same
    /// weights when both succeed, failure when either fails.
    #[test]
    fn weights_fast_loop_matches_oracle() {
        let mut x = 0x1234_5678_9ABC_DEF1u64;
        let mut seen_long = 0;
        for alpha in [16u32, 40, 96, 128, 200, 256] {
            for skew in [1u32, 2, 3] {
                let src: Vec<u8> = (0..20_000)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        let r = (x % u64::from(alpha)) as u32;
                        (r.pow(skew) / alpha.pow(skew - 1)) as u8
                    })
                    .collect();
                let Ok(ct) = build_ctable(&src) else { continue };
                let Ok(tree) = write_tree_fse(&ct.weights_wo_last) else {
                    continue;
                };
                if tree[0] >= 128 {
                    continue; // direct weights: no FSE stream to test
                }
                let body = &tree[1..1 + usize::from(tree[0])];
                if body.len() >= 16 {
                    seen_long += 1;
                }
                let check = |b: &[u8], tag: &str| {
                    let mut buf = [0u8; 256];
                    let fast = fse::decompress_weights_into(&mut buf, b, 255);
                    let slow = fse::decompress_weights(b, 255);
                    match (fast, slow) {
                        (Ok((n, _)), Ok((w, _))) => assert_eq!(&buf[..n], &w[..], "{tag}"),
                        (Err(_), Err(_)) => {}
                        (f, s) => panic!(
                            "{tag}: fast {:?} vs oracle {:?}",
                            f.map(|r| r.0),
                            s.map(|r| r.1)
                        ),
                    }
                };
                check(body, "clean");
                for bit in 0..body.len() * 8 {
                    let mut m = body.to_vec();
                    m[bit / 8] ^= 1 << (bit % 8);
                    check(&m, &format!("alpha {alpha} skew {skew} bit {bit}"));
                }
            }
        }
        assert!(
            seen_long >= 3,
            "too few weight streams long enough for the fast loop"
        );
    }

    /// The most bits eight weights can take, 48: six each, from states of
    /// symbols of probability 1 in a table of 64 states. A weights table may
    /// name symbols 0 to 11 only (the format document, 0.4.9), so it has at
    /// most 11 of those, and eight such weights in a row take a stream that
    /// keeps choosing them. Our encoder never writes such a table, so the test
    /// above has at most 40, and would pass if the fast loop stopped too late.
    /// Half the streams here are encoded from chosen weights, mostly of
    /// probability 1; the other half are random bytes after the same table.
    #[test]
    fn weights_of_six_bits_each_match_oracle() {
        let mut norm = [1i16; 12];
        norm[0] = 64 - 11;
        let head = fse::write_ncount(&norm, 6).unwrap();
        let ct = fse::FseCTable::from_norm(&norm, 6).unwrap();
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let rounds = if cfg!(miri) { 150 } else { 4_000 };
        let (mut good, mut runs) = (0, 0);
        for round in 0..rounds {
            let mut b = head.clone();
            // The encoder takes three weights or more.
            let n = 3 + round % 100;
            let want = if round % 2 == 0 {
                // Weights 1 to 11, each from a state of 6 bits; a 0 now and then.
                let w: Vec<u8> = (0..n)
                    .map(|_| match next() % 16 {
                        0 => 0,
                        _ => 1 + (next() % 11) as u8,
                    })
                    .collect();
                b.extend_from_slice(&fse::compress_using_ctable(&w, &ct).unwrap());
                Some(w)
            } else {
                for _ in 0..n {
                    b.push((next() >> 32) as u8);
                }
                *b.last_mut().unwrap() |= 1;
                None
            };
            let mut buf = [0u8; 256];
            let fast = fse::decompress_weights_into(&mut buf, &b, 255);
            let slow = fse::decompress_weights(&b, 255);
            assert_eq!(fast.is_ok(), slow.is_ok(), "round {round}");
            if let (Ok((n, _)), Ok((w, _))) = (fast, slow) {
                assert_eq!(&buf[..n], &w[..], "round {round}");
                good += 1;
            }
            if let Some(w) = want {
                assert_eq!(fast.map(|(n, _)| &buf[..n]), Ok(&w[..]), "round {round}");
                runs += usize::from(w.windows(8).any(|r| r.iter().all(|&v| v != 0)));
            }
        }
        assert!(
            good > rounds / 2 && runs > rounds / 4,
            "{good} decoded, {runs} with 48 bits"
        );
    }

    /// `read_tree_tables` (one weight parse, both tables) must equal the
    /// tables the old two-parse path built: the decode table `read_table`
    /// gives, and an encode table from weights the ALLOCATING oracle decodes.
    /// Both tree encodings (direct 4-bit and FSE-coded).
    #[test]
    fn read_tree_tables_matches_separate_reads() {
        let fox = b"The quick brown fox jumps over the lazy dog. 0123456789.\n";
        let mut src = Vec::new();
        while src.len() < 2048 {
            src.extend_from_slice(fox);
        }
        let ct = build_ctable(&src).expect("build");
        let raw = write_tree_raw(&ct.weights_wo_last).expect("raw tree");
        let fse_tree = write_tree_fse(&ct.weights_wo_last).expect("FSE tree");
        for (name, desc) in [("raw", &raw), ("fse", &fse_tree)] {
            let (dt, ct2, used) = read_tree_tables(desc).expect(name);
            let (want_dt, want_used) = read_table(None, desc, Tables::X2).unwrap();
            assert_eq!(used, want_used, "{name}");
            assert_eq!(dt.table, want_dt.table, "{name}");
            assert_eq!(dt.table_x2, want_dt.table_x2, "{name}");
            assert_eq!(dt.max_bits, want_dt.max_bits, "{name}");
            let weights = if desc[0] >= 128 {
                ct.weights_wo_last.clone()
            } else {
                fse::decompress_weights(&desc[1..], 255).unwrap().0
            };
            let want_ct = ctable_from_weights(&weights).unwrap();
            assert_eq!(ct2.weights_wo_last, want_ct.weights_wo_last, "{name}");
            assert_eq!(ct2.entry, want_ct.entry, "{name}");
            assert_eq!(ct2.celt, want_ct.celt, "{name}");
            assert_eq!(ct2.max_nbits, want_ct.max_nbits, "{name}");
        }
        assert!(read_tree_tables(&[]).is_err());
        assert!(
            read_tree_tables(&[200]).is_err(),
            "truncated direct weights"
        );
    }

    #[test]
    fn huffman_four_stream_and_tree_encodings() {
        let fox = b"The quick brown fox jumps over the lazy dog. 0123456789.\n";
        let mut src = Vec::new();
        while src.len() < 512 {
            src.extend_from_slice(fox);
        }
        src.truncate(512);
        let (sec, upd) = encode_literals_section(&src, None).expect("section");
        assert_eq!(sec[0] & 3, 2, "Compressed Huffman");
        let size_fmt = (sec[0] >> 2) & 3;
        assert_ne!(size_fmt, 0, "4-stream size format, got {size_fmt}");
        match upd {
            HuffUpdate::New(_) => {}
            HuffUpdate::Unchanged => panic!("expected a new Huffman table"),
        }
        assert!(huff_section_roundtrips(&sec, &src), "4-stream read_table");

        let ct = build_ctable(&src).expect("build");
        let raw = write_tree_raw(&ct.weights_wo_last).expect("raw tree");
        assert!(raw[0] >= 128, "direct 4-bit weight header");
        let (t_raw, n_raw) = read_table(None, &raw, Tables::X2).expect("read raw tree");
        assert_eq!(n_raw, raw.len());
        let stream = ct.encode_stream(&src).expect("encode");
        let mut out = vec![0u8; src.len()];
        t_raw
            .decode_stream(&stream, &mut out)
            .expect("raw-tree decode");
        assert_eq!(out, src);

        let fse = write_tree_fse(&ct.weights_wo_last).expect("FSE tree");
        assert!(fse[0] < 128, "FSE-compressed weight header");
        assert_eq!(fse.len(), 1 + usize::from(fse[0]));
        let (got_w, _) = fse::decompress_weights(&fse[1..], 255).expect("weights");
        assert_eq!(
            got_w,
            ct.weights_wo_last,
            "FSE weight roundtrip len got={} want={}",
            got_w.len(),
            ct.weights_wo_last.len()
        );
        let (t_fse, n_fse) = read_table(None, &fse, Tables::X2).expect("read FSE tree");
        assert_eq!(n_fse, fse.len());
        out.fill(0);
        t_fse
            .decode_stream(&stream, &mut out)
            .expect("FSE-tree decode");
        assert_eq!(out, src);

        let chosen = write_tree(&ct).expect("write_tree");
        read_table(None, &chosen, Tables::X2).expect("chosen tree");
    }

    #[test]
    fn huffman_one_stream_below_256() {
        let fox = b"The quick brown fox jumps over the lazy dog. 0123456789.\n";
        let mut src = Vec::new();
        while src.len() < 224 {
            src.extend_from_slice(fox);
        }
        src.truncate(224);
        let (sec, _) = encode_literals_section(&src, None).expect("section");
        assert_eq!(sec[0] & 3, 2);
        assert_eq!(sec[0] >> 2 & 3, 0, "1-stream size format 0");
    }

    /// `try_huff_section_append` codes the streams in place; `try_huff_section`
    /// still builds the body apart and packs it. Same bytes and the same
    /// `Some`/`None`, including the sections whose `csize` outgrows `regen`'s
    /// header class (the in-place writer moves the body up for those) and a
    /// table that does not cover the literals.
    #[test]
    fn in_place_section_matches_staged_section() {
        let mut x = 0x0123_4567_89AB_CDEF_u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut grew = 0;
        for &n in &[
            8usize, 255, 256, 600, 1000, 1023, 1024, 1100, 4000, 16_383, 16_384, 70_000,
        ] {
            for skew in [0u32, 1, 3] {
                let lits: Vec<u8> = (0..n)
                    .map(|_| {
                        let mut v = next() as u8;
                        for _ in 0..skew {
                            v = v.min(next() as u8);
                        }
                        v
                    })
                    .collect();
                // A table built on OTHER data: on flat literals it codes longer
                // than raw (`csize > regen`), and it may miss symbols outright.
                let mut other: Vec<u8> = (0..4096).map(|i| (i % 7) as u8 * 30).collect();
                other.extend((0..=255u8).cycle().take(512));
                let own = build_ctable(&lits).ok();
                let foreign = build_ctable(&other).ok();
                for ct in [own.as_ref(), foreign.as_ref()].into_iter().flatten() {
                    let tree = write_tree(ct).unwrap_or_default();
                    for streams in [1u32, 4] {
                        let staged = try_huff_section(2, streams, n as u32, &tree, ct, &lits);
                        let mut dst = vec![0xAAu8; 3];
                        let got = try_huff_section_append(
                            &mut dst, 2, streams, n as u32, &tree, ct, &lits,
                        );
                        match (&staged, got) {
                            (Some(s), Some(len)) => {
                                assert_eq!(len, s.len(), "n={n} skew={skew} streams={streams}");
                                assert_eq!(
                                    &dst[3..],
                                    &s[..],
                                    "n={n} skew={skew} streams={streams}"
                                );
                                if s.len() > n + 5 {
                                    grew += 1;
                                }
                            }
                            (None, None) => assert_eq!(dst.len(), 3, "left bytes behind"),
                            _ => panic!(
                                "n={n} skew={skew} streams={streams}: {:?} vs {:?}",
                                staged.map(|s| s.len()),
                                got
                            ),
                        }
                    }
                }
            }
        }
        assert!(grew > 0, "no section outgrew its regen class");
    }

    #[test]
    fn huffman_five_byte_header_csize_matches() {
        let fox = b"The quick brown fox jumps over the lazy dog. 0123456789.\n";
        let mut src = Vec::new();
        while src.len() < 20_000 {
            src.extend_from_slice(fox);
        }
        src.truncate(20_000);
        let (sec, _) = encode_literals_section(&src, None).expect("section");
        assert_eq!(sec[0] & 3, 2);
        assert_eq!(sec[0] >> 2 & 3, 3, "18-bit 4-stream header");
        assert!(huff_section_roundtrips(&sec, &src));
        let mut frame = Vec::new();
        crate::encode::write_frame_header(
            &mut frame,
            src.len() as u64,
            15,
            true,
            Some(src.len() as u64),
            None,
            false,
        );
        let mut block = sec.clone();
        block.push(0);
        let n = block.len() as u32;
        let hdr = 1u32 | (2 << 1) | (n << 3);
        frame.push(hdr as u8);
        frame.push((hdr >> 8) as u8);
        frame.push((hdr >> 16) as u8);
        frame.extend_from_slice(&block);
        frame.extend_from_slice(&crate::xxh64::content_checksum(&src).to_le_bytes());
        let got = crate::decompress(&frame).expect("frame decode");
        assert_eq!(got, src);
    }

    /// Count, not time: per-CTable max/mean nbits on real `-1` literals (mr vs sao).
    #[ignore = "needs corpora/data/silesia; run with --ignored --nocapture"]
    #[test]
    fn silesia_huff_nbits_census() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("corpora/data/silesia");
        if !root.is_dir() {
            return;
        }
        for name in ["mr", "mozilla", "sao", "nci", "xml", "x-ray"] {
            let path = root.join(name);
            let src = match std::fs::read(&path) {
                Ok(s) => s,
                Err(_) => continue,
            };
            nbits_census::start();
            crate::encode::compress(&src, 1).expect("compress");
            let rows = nbits_census::take();
            if rows.is_empty() {
                println!("{name}: 0 Huffman tables");
                continue;
            }
            let n = rows.len() as u32;
            let mut max_hist = [0u32; 12];
            let mut mean_le50 = 0u32;
            let mut mean_le55 = 0u32;
            let mut mean_le60 = 0u32;
            let mut mean_le70 = 0u32;
            let mut max_le3 = 0u32;
            let mut max_le7 = 0u32;
            let mut sum_mean = 0u32;
            for &(max_nb, mean_x10) in &rows {
                if (max_nb as usize) < max_hist.len() {
                    max_hist[max_nb as usize] += 1;
                }
                if max_nb <= 3 {
                    max_le3 += 1;
                }
                if max_nb <= 7 {
                    max_le7 += 1;
                }
                if mean_x10 <= 50 {
                    mean_le50 += 1;
                }
                if mean_x10 <= 55 {
                    mean_le55 += 1;
                }
                if mean_x10 <= 60 {
                    mean_le60 += 1;
                }
                if mean_x10 <= 70 {
                    mean_le70 += 1;
                }
                sum_mean += u32::from(mean_x10);
            }
            println!(
                "{name}: tables={n} mean={:.1} max_hist={:?} max<=3={:.0}% max<=7={:.0}% mean<=5.0={:.0}% <=5.5={:.0}% <=6.0={:.0}% <=7.0={:.0}%",
                f64::from(sum_mean) / 10.0 / f64::from(n),
                max_hist,
                100.0 * f64::from(max_le3) / f64::from(n),
                100.0 * f64::from(max_le7) / f64::from(n),
                100.0 * f64::from(mean_le50) / f64::from(n),
                100.0 * f64::from(mean_le55) / f64::from(n),
                100.0 * f64::from(mean_le60) / f64::from(n),
                100.0 * f64::from(mean_le70) / f64::from(n),
            );
        }
    }
}
