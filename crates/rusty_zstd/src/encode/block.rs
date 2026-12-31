//! Block encoding: sequences and literals into a compressed block.
//!
//! Split out of `encode.rs` verbatim. The only edit is visibility: a
//! moved item that was private is now `pub(crate)`, so the parent can
//! still name it. That changes who may reference a symbol, not what is
//! emitted for it -- checked, not assumed: the asm board was identical
//! in all thirty-two columns across the move, which matters because
//! this crate builds at the default `codegen-units = 16`, where rustc
//! partitions codegen units BY MODULE and layout can move inlining.

use super::*;
#[allow(clippy::too_many_arguments)]
#[cfg_attr(
    all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.encode_block"
)]
pub(crate) fn encode_block(
    out: &mut Vec<u8>,
    src: &[u8],
    block_start: usize,
    block_end: usize,
    window: usize,
    params: CompressionParameters,
    tables: &mut MatchTables,
    reps: &mut [u32; 3],
    entropy: &mut EntropyState,
    last: bool,
    ldm: Option<&mut crate::ldm::LdmTables>,
    ldm_p: crate::ldm::LdmParams,
) -> Result<(), Error> {
    // TWIN RETIRED. This carried a wholesale BMI2 twin justified by "the
    // per-block section packing carried 34 variable shifts of its own,
    // outside every finer-grained twin". That premise has expired: the
    // packing moved into `write_sequences` and `write_literals`, which grew
    // their OWN twins, and every finder now runs its own `has_bmi2()`
    // dispatch. Measured on the emitted asm before removing it -- the twin
    // contained 1 `shrx` against 1291 instructions of duplicated
    // body. It was buying single-digit shift encodings for four figures of
    // I-cache.
    encode_block_inner(
        out,
        src,
        block_start,
        block_end,
        window,
        params,
        tables,
        reps,
        entropy,
        last,
        ldm,
        ldm_p,
    )
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
pub(crate) fn encode_block_inner(
    out: &mut Vec<u8>,
    src: &[u8],
    block_start: usize,
    block_end: usize,
    window: usize,
    params: CompressionParameters,
    tables: &mut MatchTables,
    reps: &mut [u32; 3],
    entropy: &mut EntropyState,
    last: bool,
    ldm: Option<&mut crate::ldm::LdmTables>,
    ldm_p: crate::ldm::LdmParams,
) -> Result<(), Error> {
    let block = &src[block_start..block_end];
    // Past the first Window_Size bytes of output an offset must be <=
    // Window_Size, so a dictionary-seeded rep beyond it is no longer a legal
    // search candidate (issue #23: the finders bound reps per block, not per
    // position, and emitted frames our decoder rejects). 0 disables a rep in
    // every finder. Only the search hint changes; the rep state the sequence
    // coder carries is untouched.
    let hint = if tables.far_reps_ok {
        *reps
    } else {
        reps.map(|r| if r as usize > window { 0 } else { r })
    };
    if block.is_empty() {
        crate::prof::note_raw_block();
        write_block_header(out, last, BlockType::Raw, 0);
        return Ok(());
    }
    if let Some(b) = rle_byte(block) {
        crate::prof::note_rle_block();
        // P1/gg-matchfind: RLE blocks returned BEFORE `tap_block`, so
        // `zeros-32m` contributed 0 rows to the harvest and the corpus count was
        // 17, not 18. A degenerate class that emits no rows cannot be shown to
        // be unharmed by a gate -- which is exactly what the finish line
        // ("worst of the 18 <= 0") requires. One tap, 1 byte emitted.
        tap_block(
            block.len(),
            0,
            block.len(),
            0,
            1000,
            params.strategy,
            false,
            1,
            tables.rep_yield,
            0,
            0,
        );
        write_block_header(out, last, BlockType::Rle, block.len() as u32);
        out.push(b);
        return Ok(());
    }

    // GATE 16 SCOPE GAP -- incompressible content pays the FULL match search
    // before anything discovers it is incompressible.
    //
    // At L22, incomp-32m issues 2,097,040 binary-tree searches, 100.0% of which
    // return nothing, and then the block is emitted RAW anyway -- 4,177 bt calls
    // per emitted sequence. `early_raw_skip` cannot help: it is gated to
    // `Strategy::Fast` with `--fast=N`, so it never fires on the Bt ladder.
    //
    // The outcome of the PREVIOUS block is the signal, and it costs nothing to
    // read. After `RAW_RUN_MIN` consecutive raw blocks, skip the search and emit
    // the block as literals -- which is what it was going to become. Re-probed on
    // a schedule so content that starts compressing is picked up: without that
    // the gate would suppress its own evidence, the defect this campaign has now
    // hit in Gates 6, 2 and 10.
    let skip_search = raw_skip_on() && tables.raw_run >= raw_run_min() && tables.raw_probe != 0;
    // LDM is excluded: the probe would have to clone and then discard the LDM
    // state too, and a second pollution problem is not worth solving for a
    // feature that is off by default on this path.
    let probing = params.strategy == Strategy::Fast
        && params.target_length == 0
        && tables.pair_route == 1
        && ldm.is_none()
        && step_probe_on()
        && (tables.step_pick == 0 || tables.step_reprobe == 0);
    let (mut seqs, mut literals) = if skip_search {
        (Vec::new(), block.to_vec())
    } else if probing {
        // GATE 18 @ L1 DISPATCH. Measure what step 2 would forfeit, from an
        // IDENTICAL starting state, then keep step 1's output so a probe block
        // is never worse than the pinned behaviour.
        //
        // Two earlier designs failed and are recorded so they are not retried:
        // alternating the steps across blocks compares CONTENT (adjacent blocks
        // differ in compressibility, and it latched mozilla and samba onto step
        // 2 at +2.3% and +3.2%); counting match bytes at skipped positions
        // overestimates, because a match at a skipped position usually SHIFTS to
        // the next one rather than vanishing.
        // `Clone` for `MatchTables` is PROBE-SCOPED: it hands over only the
        // boards the Fast family reads (see the impl). This assert is the
        // contract's tripwire.
        debug_assert_eq!(params.strategy, Strategy::Fast);
        let mut probe = tables.clone();
        probe.route_force = 2;
        let (s2, l2) = find_sequences(
            src,
            block_start,
            block_end,
            window,
            params,
            &mut probe,
            None,
            ldm_p,
            hint,
        );
        let _m = crate::prof::scope(crate::prof::Stage::EncodeMatchFind);
        let r = find_sequences(
            src,
            block_start,
            block_end,
            window,
            params,
            tables,
            ldm,
            ldm_p,
            hint,
        );
        note_step_probe(tables, &r.0, r.1.len(), &s2, l2.len());
        r
    } else {
        let _m = crate::prof::scope(crate::prof::Stage::EncodeMatchFind);
        find_sequences(
            src,
            block_start,
            block_end,
            window,
            params,
            tables,
            ldm,
            ldm_p,
            hint,
        )
    };
    if tables.dict_end != 0
        && !seqs.is_empty()
        && dict_recode::recodes_dict_matches(params.strategy)
    {
        let b = dict_recode::DictBlock {
            start: block_start,
            end: block_end,
            dict_end: tables.dict_end,
            window,
        };
        dict_recode::recode_dict_matches(src, b, *reps, &mut seqs, &mut literals);
    }
    // P1/gg-matchfind candidate signal, computed once for every tap below.
    let (off_coll, off_bkt) = if cfg!(feature = "profile") {
        offset_stats(&seqs)
    } else {
        (0, 0)
    };
    if seqs.is_empty() && !huffman::literals_worth_huffman(block) {
        #[cfg(feature = "profile")]
        RAW_EXIT[0].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        note_raw_outcome(tables, true);
        crate::prof::note_raw_block();
        tap_block(
            block.len(),
            0,
            0,
            block.len(),
            huffman::lit_sample_peak(block),
            params.strategy,
            false,
            block.len(),
            tables.rep_yield,
            off_coll,
            off_bkt,
        );
        write_block_header(out, last, BlockType::Raw, block.len() as u32);
        crate::copies::add(crate::copies::C_RAW_BLOCK_TO_DST, block.len());
        out.extend_from_slice(block);
        // GATE 6 @ L1 -- hand the finder's buffers back to the frame.
        if finder_scratch_enabled() {
            tables.seq_scratch = seqs;
            tables.lit_scratch = literals;
        }
        return Ok(());
    }
    // Read by the skip below, when it is on, and by the profiler.
    let match_b: usize = if cfg!(feature = "profile") || incomp_skip_on(params) {
        seqs.iter().map(|s| s.matchlen as usize).sum()
    } else {
        0
    };
    let lit_b = literals.len();
    let mg = min_gain(block.len(), params.strategy);
    let peak = huffman::lit_sample_peak(if seqs.is_empty() { block } else { &literals });
    if early_raw_skip(match_b, block.len(), params) {
        #[cfg(feature = "profile")]
        RAW_EXIT[1].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        note_raw_outcome(tables, true);
        crate::prof::note_raw_block();
        crate::prof::note_early_raw();
        tap_block(
            block.len(),
            seqs.len(),
            match_b,
            lit_b,
            peak,
            params.strategy,
            true,
            block.len(),
            tables.rep_yield,
            off_coll,
            off_bkt,
        );
        write_block_header(out, last, BlockType::Raw, block.len() as u32);
        crate::copies::add(crate::copies::C_RAW_BLOCK_TO_DST, block.len());
        out.extend_from_slice(block);
        // GATE 6 @ L1 -- hand the finder's buffers back to the frame.
        if finder_scratch_enabled() {
            tables.seq_scratch = seqs;
            tables.lit_scratch = literals;
        }
        return Ok(());
    }
    let saved_reps = *reps;
    #[cfg(feature = "profile")]
    ENT_SAVE[0].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    entropy.ends = last;
    // Nothing reads the state after the frame's last block, so there is nothing
    // to go back to: with a dictionary the snapshot is eight atomic operations
    // on counters every thread using that dictionary shares.
    let saved_ent = (!last).then(|| entropy.clone());
    crate::prof::note_scratch(1);
    // GATE 6 @ L3 -- reuse the payload buffer across blocks.
    //
    // `payload` is only ever written, measured, and copied out; it is never
    // moved or handed to a caller, so there is no reason to build a new one per
    // block. Taking the frame's scratch buffer and putting it back on the way
    // out makes the reserve a once-per-frame cost instead of a per-block one,
    // which is what removes BOTH failure modes the allocator counter found (see
    // `payload_scratch`). `block.len()` is still a hard upper bound -- a payload
    // that reaches it is rejected for Raw by `raw_limit` below -- so the first
    // block sizes the buffer correctly and no later block has to grow it.
    // The payload is emitted STRAIGHT INTO `out`, after a three-byte hole for
    // the header. `payload_len` below replaces what used to be `payload.len()`.
    // If raw wins, `out` is truncated back to `mark` and nothing was lost but
    // the writes; if compressed wins, the header is patched in place and the
    // whole staging copy is gone.
    let mark = out.len();
    out.extend_from_slice(&[0u8; 3]);
    let body_at = out.len();
    if payload_reserve_enabled() {
        out.reserve(block.len());
    }
    {
        let _e = crate::prof::scope(crate::prof::Stage::EncodeEntropy);
        if seqs.is_empty() {
            let _ = write_literals(&mut *out, block, entropy)?;
            crate::prof::note_emit_lit((out.len() - body_at) as u64);
            out.push(0);
        } else {
            let lit_reused = write_literals(&mut *out, &literals, entropy)?;
            let lit_end = out.len() - body_at;
            // GATE 19 -- feed the DP its literal price MEASURED, not guessed.
            //
            // `find_opt` priced a literal at a flat 6 bits. Real literals cost
            // ~8 raw and ~4-7 after Huffman, so 6 UNDER-prices them on
            // high-entropy content: the DP then prefers literals to matches and
            // the "optimal" parse LOSES to plain lazy -- x-ray +2.94% against
            // L15, and every BtOpt/BtUltra level worse than L14 (L16 +38,564).
            //
            // This is the real cost of the literals this encoder just emitted,
            // so the next block prices them at what they actually cost rather
            // than at a constant that can only suit one content class.
            let _ = lit_reused;
            if !literals.is_empty() {
                tables.opt_lit_price = measured_lit_bits(lit_end, literals.len());
            }
            crate::prof::note_emit_lit(lit_end as u64);
            write_sequences(&mut *out, &seqs, reps, entropy, params.strategy, tables)?;
            crate::prof::note_emit_seq(((out.len() - body_at) - lit_end) as u64);
        }
    }
    let payload_len = out.len() - body_at;
    let raw_limit = if incomp_skip_on(params) {
        block.len().saturating_sub(mg)
    } else {
        block.len()
    };
    // GATE 16 study: the gate's signal is BINARY ("was the last block raw?").
    // A continuous one is right here -- how badly the block missed. A block that
    // barely missed may compress next time; one that missed by a mile will not.
    #[cfg(feature = "profile")]
    {
        use core::sync::atomic::Ordering::Relaxed;
        let ratio = (payload_len as f64 / raw_limit.max(1) as f64 * 1000.0) as u64;
        if payload_len >= raw_limit {
            RAW_MARGIN_SUM.fetch_add(ratio.min(4000), Relaxed);
            RAW_MARGIN_N.fetch_add(1, Relaxed);
            // bucket: 1000-1010, 1010-1050, 1050-1200, 1200+
            let b = match ratio {
                0..=1010 => 0,
                1011..=1050 => 1,
                1051..=1200 => 2,
                _ => 3,
            };
            RAW_MARGIN_HIST[b].fetch_add(1, Relaxed);
        }
    }
    if payload_len >= raw_limit {
        // Rewind the speculative payload, header hole and all.
        out.truncate(mark);
        #[cfg(feature = "profile")]
        RAW_EXIT[2].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        *reps = saved_reps;
        #[cfg(feature = "profile")]
        ENT_SAVE[1].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if let Some(saved) = saved_ent {
            *entropy = saved;
        }
        note_raw_outcome(tables, true);
        crate::prof::note_raw_block();
        tap_block(
            block.len(),
            seqs.len(),
            match_b,
            lit_b,
            peak,
            params.strategy,
            false,
            block.len(),
            tables.rep_yield,
            off_coll,
            off_bkt,
        );
        write_block_header(out, last, BlockType::Raw, block.len() as u32);
        crate::copies::add(crate::copies::C_RAW_BLOCK_TO_DST, block.len());
        out.extend_from_slice(block);
        // GATE 6 @ L1 -- hand the finder's buffers back to the frame.
        if finder_scratch_enabled() {
            tables.seq_scratch = seqs;
            tables.lit_scratch = literals;
        }
        return Ok(());
    }
    crate::prof::note_comp_block();
    tap_block(
        block.len(),
        seqs.len(),
        match_b,
        lit_b,
        peak,
        params.strategy,
        false,
        payload_len,
        tables.rep_yield,
        off_coll,
        off_bkt,
    );
    note_raw_outcome(tables, false);
    note_step_outcome(tables, payload_len, block.len());
    patch_block_header(out, mark, last, BlockType::Compressed, payload_len as u32);
    if finder_scratch_enabled() {
        tables.seq_scratch = seqs;
        tables.lit_scratch = literals;
    }
    Ok(())
}

/// Streaming block: `src` is history || current block; sequences only from `block_start`.
#[allow(clippy::too_many_arguments)]
/// `block_end` is explicit because the streaming compressor appends caller
/// input straight into its history buffer, so `src` can hold PENDING bytes
/// past this block that must not be coded into it. This was `src.len()`,
/// which is still what the one-shot path passes.
pub(crate) fn encode_block_from_scratch(
    out: &mut Vec<u8>,
    src: &[u8],
    block_start: usize,
    block_end: usize,
    params: CompressionParameters,
    tables: &mut MatchTables,
    reps: &mut [u32; 3],
    entropy: &mut EntropyState,
    last: bool,
) -> Result<(), Error> {
    let window = 1usize << params.window_log.min(31);
    encode_block(
        out,
        src,
        block_start,
        block_end,
        window,
        params,
        tables,
        reps,
        entropy,
        last,
        None,
        crate::ldm::LdmParams::default(),
    )
}

pub(crate) fn rle_byte(block: &[u8]) -> Option<u8> {
    let first = *block.first()?;
    if block.len() < 2 {
        return None;
    }
    let splat = u64::from(first) * 0x0101_0101_0101_0101;
    let mut i = 0usize;
    while i + 8 <= block.len() {
        if load_u64le(block, i) != splat {
            return None;
        }
        i += 8;
    }
    while i < block.len() {
        if block[i] != first {
            return None;
        }
        i += 1;
    }
    Some(first)
}

/// libzstd `ZSTD_minGain`: `(srcSize >> minlog) + 2`, minlog=6 except btultra+.
pub(crate) fn min_gain(src_size: usize, strategy: Strategy) -> usize {
    let minlog = if strategy.id() >= 8 {
        u32::from(strategy.id()) - 1
    } else {
        6
    };
    (src_size >> minlog) + 2
}

#[cfg(test)]
thread_local! {
    pub(crate) static SKIP_OVERRIDE: core::cell::Cell<Option<bool>> =
        const { core::cell::Cell::new(None) };
}

/// Gate 16 arm: the incompressible early-raw skip. Also RETIRES the uncached
/// `std::env::var` read that `incomp_skip_on` performed on EVERY BLOCK -- the
/// last uncached env read on a hot path (m7-anatomy section 3 addendum).
/// 0 = unresolved, 1 = off, 2 = on, 3 = follow the level rule.
pub(crate) static INCOMP_SKIP_ARM: core::sync::atomic::AtomicU8 =
    core::sync::atomic::AtomicU8::new(0);

/// Bench hook for the Gate 16 truth table. `None` restores the level rule.
pub fn set_incomp_skip_arm(on: Option<bool>) {
    let v = match on {
        Some(false) => 1,
        Some(true) => 2,
        None => 3,
    };
    INCOMP_SKIP_ARM.store(v, core::sync::atomic::Ordering::Relaxed);
}

/// Consecutive raw blocks before the match search is short-circuited.
/// GATE 16 @ L3: the OFF arm the raw short circuit never had.
///
/// 4.30 shipped `skip_search` as an unconditional constant. Every other shipped
/// constant in this campaign carries a proven byte-identical OFF; this one did
/// not, so it could not be A/B'd at all -- and the arm that LOOKS like its
/// switch (`set_incomp_skip_arm`) actually gates a different mechanism, the
/// `raw_limit` tightening. Measuring the wrong one is exactly the mistake that
/// produced a "zero positions saved" reading for a gate that saves ENTROPY work.
pub(crate) static RAW_SKIP_ARM: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// Bench hook: `false` always searches, restoring the pre-4.30 behaviour.
pub fn set_raw_skip_arm(on: bool) {
    RAW_SKIP_ARM.store(u8::from(on) + 1, core::sync::atomic::Ordering::Relaxed);
}

#[inline(always)]
pub(crate) fn raw_skip_on() -> bool {
    RAW_SKIP_ARM.load(core::sync::atomic::Ordering::Relaxed) != 1
}

/// GATE 16 @ L3: the two constants the short circuit runs on, never swept.
///
/// `RAW_RUN_MIN` is how many consecutive raw blocks it takes before the search
/// is skipped; `RAW_PROBE_PERIOD` is how often it re-probes so content that
/// starts compressing is picked up. Both were chosen when 4.30 shipped and
/// neither has been moved since -- the same shape as the search-strength shift
/// of 4.43, which sat unexamined and turned out to be the biggest L1 lever.
pub(crate) static RAW_RUN_MIN_ARM: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
pub(crate) static RAW_PROBE_ARM: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// Bench hook: consecutive raw blocks before the search is skipped. 0 = shipped 2.
pub fn set_raw_run_min_arm(v: u32) {
    RAW_RUN_MIN_ARM.store(v, core::sync::atomic::Ordering::Relaxed);
}

/// Bench hook: blocks between forced re-probes. 0 = shipped 16.
pub fn set_raw_probe_arm(v: u32) {
    RAW_PROBE_ARM.store(v, core::sync::atomic::Ordering::Relaxed);
}

#[inline(always)]
pub(crate) fn raw_run_min() -> u32 {
    let v = RAW_RUN_MIN_ARM.load(core::sync::atomic::Ordering::Relaxed);
    if v == 0 {
        RAW_RUN_MIN
    } else {
        v
    }
}

#[inline(always)]
pub(crate) fn raw_probe_period() -> u32 {
    let v = RAW_PROBE_ARM.load(core::sync::atomic::Ordering::Relaxed);
    if v == 0 {
        RAW_PROBE_PERIOD
    } else {
        v
    }
}

/// GATE 16 study: WHICH of the three raw exits does each block take?
/// 0 = no sequences and literals not worth huffman (before any payload exists)
/// 1 = `early_raw_skip` (needs Fast + tlen 1..7)
/// 2 = payload did not beat `raw_limit`
#[cfg(feature = "profile")]
pub static RAW_EXIT: [crate::census64::AtomicU64; 3] = [
    crate::census64::AtomicU64::new(0),
    crate::census64::AtomicU64::new(0),
    crate::census64::AtomicU64::new(0),
];

/// Read and clear the three raw-exit counts.
#[cfg(feature = "profile")]
pub fn take_raw_exits() -> [u64; 3] {
    use core::sync::atomic::Ordering::Relaxed;
    let mut o = [0u64; 3];
    for (i, v) in RAW_EXIT.iter().enumerate() {
        o[i] = v.swap(0, Relaxed);
    }
    o
}

/// GATE 16 study: how far past `raw_limit` did blocks that went RAW land?
#[cfg(feature = "profile")]
pub static RAW_MARGIN_SUM: crate::census64::AtomicU64 = crate::census64::AtomicU64::new(0);
#[cfg(feature = "profile")]
pub static RAW_MARGIN_N: crate::census64::AtomicU64 = crate::census64::AtomicU64::new(0);
#[cfg(feature = "profile")]
pub static RAW_MARGIN_HIST: [crate::census64::AtomicU64; 4] = [
    crate::census64::AtomicU64::new(0),
    crate::census64::AtomicU64::new(0),
    crate::census64::AtomicU64::new(0),
    crate::census64::AtomicU64::new(0),
];

/// Read and clear `(sum_permille, n, [<=1.01, <=1.05, <=1.20, >1.20])`.
#[cfg(feature = "profile")]
pub fn take_raw_margin() -> (u64, u64, [u64; 4]) {
    use core::sync::atomic::Ordering::Relaxed;
    let mut h = [0u64; 4];
    for (i, v) in RAW_MARGIN_HIST.iter().enumerate() {
        h[i] = v.swap(0, Relaxed);
    }
    (
        RAW_MARGIN_SUM.swap(0, Relaxed),
        RAW_MARGIN_N.swap(0, Relaxed),
        h,
    )
}

pub(crate) const RAW_RUN_MIN: u32 = 2;
/// Blocks between forced re-probes of the raw short circuit.
pub(crate) const RAW_PROBE_PERIOD: u32 = 16;

/// Record whether this block ended up RAW, and tick the re-probe countdown.
/// Called on every exit so the run length is never stale.
pub(crate) fn note_raw_outcome(tables: &mut MatchTables, raw: bool) {
    if raw {
        tables.raw_run = tables.raw_run.saturating_add(1);
    } else {
        tables.raw_run = 0;
    }
    tables.raw_probe = if tables.raw_probe == 0 {
        raw_probe_period()
    } else {
        tables.raw_probe - 1
    };
}

/// The three-state env resolve of `incomp_skip_on`, cold and outlined -- the
/// same split every other knob got in brick 3, hand-written because this one
/// accepts `off`/`on` as well as `0`/`1`.
#[cfg(feature = "std")]
#[cold]
#[inline(never)]
pub(crate) fn incomp_skip_resolve() -> u8 {
    match crate::env_knob("RZSTD_INCOMP_SKIP") {
        Ok(x) if x.trim() == "0" || x.trim().eq_ignore_ascii_case("off") => 1,
        Ok(x) if x.trim() == "1" || x.trim().eq_ignore_ascii_case("on") => 2,
        _ => 3,
    }
}

pub(crate) fn incomp_skip_on(params: CompressionParameters) -> bool {
    #[cfg(test)]
    {
        if let Some(v) = SKIP_OVERRIDE.with(|c| c.get()) {
            return v;
        }
    }
    #[cfg(feature = "std")]
    {
        use core::sync::atomic::Ordering;
        let mut v = INCOMP_SKIP_ARM.load(Ordering::Relaxed);
        if v == 0 {
            // Resolve ONCE, not once per block. This read used to be a raw
            // `std::env::var` inside `early_raw_skip`, i.e. an allocation and a
            // process-environment lookup on every block -- the same shape as
            // bricks 49/64/77.
            v = incomp_skip_resolve();
            INCOMP_SKIP_ARM.store(v, Ordering::Relaxed);
        }
        if v == 1 {
            return false;
        }
        if v == 2 {
            return true;
        }
    }
    // --fast=N (N=1..=7) is strategy Fast with targetLength = N.
    // Level 1 Fast has tlen 0. Huge tlen on Fast is a match-finder skip, not --fast.
    // Greedy+ tlen is a search knob, not a skip trigger.
    params.strategy == Strategy::Fast && params.target_length >= 1 && params.target_length <= 7
}

/// Depth-1 skip tree (Great Gate Z1 / brick 15): Fast AND
/// `1 <= target_length <= 7` AND `match_bytes < minGain` -> Raw, skip entropy.
pub(crate) fn early_raw_skip(
    match_bytes: usize,
    block_len: usize,
    params: CompressionParameters,
) -> bool {
    if !incomp_skip_on(params) {
        return false;
    }
    match_bytes < min_gain(block_len, params.strategy)
}

#[allow(clippy::too_many_arguments)]
/// P1/gg-matchfind candidate signal: how CONCENTRATED this block's match offsets
/// are, bucketed by `log2(offset)` into 32 bins.
///
/// Returns `(collision_probability * 1000, distinct_buckets)`. Collision
/// probability is `sum(p^2)` -- the Renyi-2 form already used by
/// `literals_worth_huffman` -- so it needs no logarithm and is monotone in
/// concentration: 1000 = every match at one offset scale, ~31 = perfectly spread
/// across all 32.
///
/// Physical premise being tested: record-structured content (fixed-width rows,
/// log lines) matches at a near-constant offset that the REPCODE path already
/// captures for free, so extra probe density re-discovers matches it already
/// had. If that is true, this separates such content from genuinely matchy text.
pub(crate) fn offset_stats(seqs: &[Seq]) -> (u32, u8) {
    if seqs.is_empty() {
        return (0, 0);
    }
    let mut bins = [0u32; 32];
    for s in seqs {
        let b = (31 - s.offset.max(1).leading_zeros()) as usize;
        bins[b.min(31)] += 1;
    }
    let n = seqs.len() as u64;
    let sum_sq: u64 = bins.iter().map(|&c| u64::from(c) * u64::from(c)).sum();
    let used = bins.iter().filter(|&&c| c != 0).count() as u8;
    (((sum_sq * 1000) / (n * n)) as u32, used)
}

pub(crate) fn tap_block(
    block_len: usize,
    nseq: usize,
    match_bytes: usize,
    lit_bytes: usize,
    lit_peak: u32,
    strategy: Strategy,
    early_raw: bool,
    csize: usize,
    rep_yield: f32,
    off_collision_x1000: u32,
    off_buckets: u8,
) {
    // Cumulative at block exit; the harvest differences consecutive rows.
    let c = crate::prof::encode_counts();
    crate::prof::note_block_tap(crate::prof::BlockTap {
        block_len: block_len as u32,
        nseq: nseq as u32,
        match_bytes: match_bytes as u32,
        lit_bytes: lit_bytes as u32,
        min_gain: min_gain(block_len, strategy) as u32,
        lit_peak,
        early_raw: u8::from(early_raw),
        csize: csize as u32,
        probes: c.hash_probes,
        hits: c.probe_hits,
        rep_yield_x1000: (rep_yield * 1000.0) as u32,
        off_collision_x1000,
        off_buckets,
        mf_ns: crate::prof::stage_ns(crate::prof::Stage::EncodeMatchFind),
    });
}

/// Overwrite a 3-byte block header already reserved at `at`.
///
/// The block header is FIXED at three bytes, which is what lets the payload be
/// built straight into the frame buffer: reserve the three bytes, emit the
/// payload after them, then come back and fill them in. The alternative -- and
/// what this replaced -- was to build the payload into a scratch `Vec` purely
/// to learn its length, then copy the whole thing into the frame. That copy was
/// 42.2 MB per 208 MB encoded, the largest reducible copy in the encoder.
pub(crate) fn patch_block_header(out: &mut [u8], at: usize, last: bool, ty: BlockType, size: u32) {
    let t = match ty {
        BlockType::Raw => 0u32,
        BlockType::Rle => 1,
        BlockType::Compressed => 2,
    };
    let n = u32::from(last) | (t << 1) | (size << 3);
    out[at] = n as u8;
    out[at + 1] = (n >> 8) as u8;
    out[at + 2] = (n >> 16) as u8;
}

pub(crate) fn write_block_header(out: &mut Vec<u8>, last: bool, ty: BlockType, size: u32) {
    let t = match ty {
        BlockType::Raw => 0u32,
        BlockType::Rle => 1,
        BlockType::Compressed => 2,
    };
    let n = u32::from(last) | (t << 1) | (size << 3);
    out.push(n as u8);
    out.push((n >> 8) as u8);
    out.push((n >> 16) as u8);
}

#[cfg_attr(
    all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.write_frame_header"
)]
pub(crate) fn write_frame_header(
    out: &mut Vec<u8>,
    src_len: u64,
    window_log: u32,
    checksum: bool,
    pledged: Option<u64>,
    dict_id: Option<u32>,
    ext_hist: bool,
) {
    out.extend_from_slice(&MAGIC.to_le_bytes());
    let window = 1u64 << window_log.min(31);
    let size = pledged.unwrap_or(src_len);
    let known = pledged.is_some();
    // Single_Segment window is Frame_Content_Size. Dict/prefix offsets can exceed
    // FCS, so never SS when external history is attached.
    let single = known && size <= window && !ext_hist;
    // The value each field holds, little-endian, and its length in bytes.
    let (fcs_flag, fcs, fcs_len) = if !known {
        (0u8, 0u64, 0usize)
    } else if size < 256 {
        if single {
            (0, size, 1)
        } else {
            (2, size, 4)
        }
    } else if size < 256 + 65536 {
        (1, size - 256, 2)
    } else if size < 1 << 32 {
        (2, size, 4)
    } else {
        (3, size, 8)
    };
    let id = dict_id.unwrap_or(0);
    let (dict_flag, dict_len) = match id {
        0 => (0u8, 0usize),
        1..=0xFF => (1, 1),
        0x100..=0xFFFF => (2, 2),
        _ => (3, 4),
    };
    let mut desc = fcs_flag << 6;
    if single {
        desc |= 0x20;
    }
    if checksum {
        desc |= 0x04;
    }
    desc |= dict_flag;
    out.push(desc);
    if !single {
        let exp = window_log.saturating_sub(10).min(31);
        out.push((exp << 3) as u8);
    }
    out.extend_from_slice(&id.to_le_bytes()[..dict_len]);
    out.extend_from_slice(&fcs.to_le_bytes()[..fcs_len]);
}

/// Returns whether the section REUSED the previous Huffman table. A reused
/// table costs only the small section header, so the coded stream is then a
/// clean measure of the MARGINAL bits per literal; a freshly emitted table adds
/// a large fixed cost that has nothing to do with what one more literal costs.
/// SIMD-3 arm: the AVX2+BMI2 entropy twins (`write_literals`, `write_sequences`).
///
/// The 17 existing twins in this crate all enable `bmi2,lzcnt` and NOT avx2, so
/// every loop LLVM auto-vectorises inside them is emitted as 128-bit legacy SSE:
/// 526 SSE ops in `write_sequences_bmi2`, 283 in `write_literals_bmi2`, 0 ymm in
/// either. Unlike the block driver (SIMD-2, per BLOCK, measured 0), these bodies
/// carry per-SEQUENCE and per-LITERAL-BYTE loops, so the count multiplies.
/// 1 = off, 2 = on (default).
pub(crate) static ENC_AVX2_ARM: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(2);

/// Bench hook: `false` routes the entropy twins back to the bmi2-only arm.
///
/// **INERT as of the SIMD-3 retirement.** Both arms this knob selected are
/// gone: `write_literals_bmi2` was retired (0 BMI2 ops, and its baseline had 0
/// `%cl` shifts), and `write_sequences_avx2` was retired for growing the body
/// while emitting 98 `vmovups` and zero vector arithmetic. Nothing reads the
/// flag any more, so setting it changes no behaviour.
///
/// Kept because it is `pub use`d from the crate root and shipped in v0.1.0 --
/// removing it would be a breaking change for a knob that now costs one
/// atomic store on a path nobody takes. `crates/rusty_zstd-bench/examples/
/// simd3ab.rs` drives this and will now A/B two identical arms.
pub fn set_enc_avx2_arm(on: bool) {
    ENC_AVX2_ARM.store(
        if on { 2 } else { 1 },
        core::sync::atomic::Ordering::Relaxed,
    );
}

#[cfg_attr(
    all(
        feature = "esp32-iram-small",
        target_arch = "xtensa",
        target_os = "none"
    ),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.write_literals"
)]
pub(crate) fn write_literals(
    dst: &mut Vec<u8>,
    lits: &[u8],
    entropy: &mut EntropyState,
) -> Result<bool, Error> {
    // TWIN RETIRED, on its own measurement. The note this replaces justified a
    // wholesale BMI2 twin because "the literal-section table builders
    // (histogram, ctable, tree write, normalize, ncount) all carry variable
    // shifts". Measured on the emitted asm: the twin contained **zero** BMI2
    // instructions across 1,661 of body, and this baseline function contains
    // **zero** `%cl` shifts -- there was nothing on either side for the twin
    // to improve. The builders it names are separate symbols now (`from_norm`
    // 4 `%cl` shifts, `write_ncount` 5, as counted then), and buying those 9 shift encodings
    // back would cost ~960 instructions of twin -- the trade this file has
    // rejected everywhere else.
    //
    // SIMD-3 REMAINS REFUTED HERE and the reasoning is unchanged: enabling
    // avx2 grew the body 3,659 -> 4,404 and measured Huff **+5.0% SLOWER**
    // (14-corpus in-process ABBA x7). Contrast `write_sequences`, which shrank
    // 8,769 -> 8,324 and measured -1.8% -- and which KEEPS both its twins
    // (45 BMI2 ops, 98 ymm on the avx2 arm; they earn their place).
    // **Enable a twin where the ISA count is real; retire it where it is zero.**
    write_literals_inner(dst, lits, entropy)
}

#[inline(always)]
pub(crate) fn write_literals_inner(
    dst: &mut Vec<u8>,
    lits: &[u8],
    entropy: &mut EntropyState,
) -> Result<bool, Error> {
    let _h = crate::prof::scope(crate::prof::Stage::EncodeHuff);
    // Writes THROUGH `dst`. The old shape took a `Vec` back, copied it in and
    // handed it to the pool; the four arms that decide immediately (empty, RLE,
    // tiny, not-worth-Huffman) now emit their bytes once instead of twice, and
    // the pool hand-back for the Huffman arm moved inside with the copy that
    // still has to happen there. ALLOC-13's loop is still closed -- see the
    // `sec_pool_give` at the end of `encode_literals_section_into`.
    let upd =
        huffman::encode_literals_section_into(dst, lits, entropy.huff.as_deref(), !entropy.ends)?;
    let reused = matches!(upd, HuffUpdate::Unchanged);
    match upd {
        HuffUpdate::New(ct) => entropy.huff = Some(ct),
        HuffUpdate::Dropped | HuffUpdate::Unchanged => {}
    }
    Ok(reused)
}

pub(crate) fn write_nseq(dst: &mut Vec<u8>, n: u32) {
    if n == 0 {
        dst.push(0);
    } else if n < 128 {
        dst.push(n as u8);
    } else if n < 0x7F00 {
        dst.push(((n >> 8) + 128) as u8);
        dst.push(n as u8);
    } else {
        dst.push(255);
        let v = n - 0x7F00;
        dst.push(v as u8);
        dst.push((v >> 8) as u8);
    }
}

#[cfg_attr(
    all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.write_sequences"
)]
pub(crate) fn write_sequences(
    dst: &mut Vec<u8>,
    seqs: &[Seq],
    reps: &mut [u32; 3],
    entropy: &mut EntropyState,
    strategy: Strategy,
    tables: &mut MatchTables,
) -> Result<(), Error> {
    // D7: TWIN RETIRED on its ISA density -- 2,385 instructions of duplicated
    // body converting FORTY-FIVE BMI2 ops, 56 per op. The avx2 arm above it
    // went in Trans XI for emitting 98 `vmovups` and zero vector arithmetic;
    // this one converts real shifts, just not enough of them to justify a
    // second copy of the sequence-section encoder.
    //
    // The line this round has drawn, in instructions per ISA op converted:
    //   RETIRED  chain 152, greedy 123, lazy 111, bt-rt 97, dfast 72, this 56
    //   KEPT     find_fast_impl 44, decode_sequences_avx2 37,
    //            emit_fast_seq 32, compress_weights 26, decode_4x 20
    // The kept twins are the dense ones on the per-position and per-literal-byte
    // paths, which is where an ISA fold can actually pay for its I-cache.
    write_sequences_inner(dst, seqs, reps, entropy, strategy, tables)
}

/// The per-sequence coding pass of `write_sequences_inner`, shared by its
/// three ISA twins. Returns the coded sequences plus the three histograms.
#[inline(never)]
#[allow(clippy::type_complexity)]
#[cfg_attr(
    all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.build_coded_pass"
)]
pub(crate) fn build_coded_pass(
    seqs: &[Seq],
    reps: &mut [u32; 3],
    tables: &mut MatchTables,
) -> Result<(Vec<CodedSeq>, [u32; 36], [u32; 32], [u32; 53], u8), Error> {
    let out = {
        let _sc = crate::prof::scope(crate::prof::Stage::EncodeSeqCode);
        // T4/brick-79: hoist the LUT arm out of the per-sequence loop. It was
        // read inside `ll_code` AND `ml_code`, i.e. two atomic loads per
        // sequence, while the two copy arms beside it are both resolved once
        // per block.
        let lut_arm = crate::compressed::lut_on();
        // SEQ-3: the scratch is SIZED to the block up front and the loop
        // writes its slots through a zip. `push` re-tested the capacity on
        // every sequence -- a compare against a stack slot, a `grow_one` call
        // site inside the loop, and the length stored back twice per trip --
        // for a capacity that was ensured three lines earlier. `resize`
        // only writes the slots a LARGER block adds; shrinking is free.
        let mut coded: Vec<CodedSeq> = core::mem::take(&mut tables.coded_scratch);
        coded.resize(seqs.len(), CodedSeq::EMPTY);
        // The code histograms and the of_needs_comp scan were SEPARATE full
        // passes over `coded`; both fold into this loop.
        // SEQ-5: the two length histograms are 64 wide in here, indexed by a
        // code masked to 6 bits -- the identity on every real code (LL has
        // 36, ML 53), and a range the optimiser can see, where the code as it
        // comes out of a table is not. The format-sized arrays the callers
        // want are copied out below.
        let mut ll_count = [0u32; 64];
        let mut of_count = [0u32; 32];
        let mut ml_count = [0u32; 64];
        // SEQ-3: the repcode history lives in three LOCALS for the pass and is
        // written back once. Behind `&mut [u32; 3]` every test of it was a
        // load and every update a store (or, for the rotate, an overlapping
        // 8-byte move through memory).
        let [mut r0, mut r1, mut r2] = *reps;
        for (s, slot) in seqs.iter().zip(coded.iter_mut()) {
            // BRICK 62 advanced the repcodes directly instead of calling the
            // DECODER's `resolve_offset` and discarding its result -- the
            // encoder already has the offset. SEQ-4 goes one further: the code
            // and the history move are one branch-free step (see
            // `rep_code_step` for why the branches were the cost here).
            let ov =
                crate::compressed::rep_code_step(s.offset, s.litlen, &mut r0, &mut r1, &mut r2);
            // SEQ-5: each length arrives coded in one word (one load inside
            // the LUT range): `code | width << 8 | extra << 16`.
            let le = crate::compressed::ll_enc(s.litlen, lut_arm);
            let me = crate::compressed::ml_enc(s.matchlen, lut_arm);
            let (llc, llb, llx) = (le & 63, (le >> 8) & 31, le >> 16);
            let (mlc, mlb, mlx) = (me & 63, (me >> 8) & 31, me >> 16);
            // At most 31 by construction (a bit index of a `u32`), which the
            // optimiser can see -- the `ofc > 31` error exit this replaced was
            // already folded away.
            let (ofc, ofx) = crate::compressed::of_code_nb(ov);
            // The two length codes were clamped here (`.min(len - 1)`, a
            // compare and a select each) so LLVM could drop a bounds check on
            // a value out of a LUT; the 6-bit mask above proves the same
            // thing for nothing. `ofc` is a bit index and needs no help.
            ll_count[llc as usize] += 1;
            of_count[ofc as usize] += 1;
            ml_count[mlc as usize] += 1;
            // SEQ-2: the three extra-bit fields leave here as ONE word, already
            // in stream order (LL lowest, then ML, then the offset), with its
            // total width beside it. Each field is below `1 << width` by
            // construction -- a length minus its code's base, an offset value
            // minus its top bit -- so nothing needs masking again downstream.
            debug_assert!(llx >> llb == 0 && mlx >> mlb == 0 && ofx >> ofc == 0);
            let lm = llb + mlb;
            let ex = u64::from(llx) | (u64::from(mlx) << llb) | (u64::from(ofx) << lm);
            *slot = CodedSeq {
                ex,
                ex_bits: (lm + ofc) as u8,
                llc: llc as u8,
                mlc: mlc as u8,
                ofc: ofc as u8,
            };
        }
        *reps = [r0, r1, r2];
        // SEQ-3: the largest offset code is READ OFF THE HISTOGRAM. It was a
        // running maximum kept in a stack slot -- load, compare, select, store
        // on every sequence -- for a number the pass has by construction.
        let of_max = of_count.iter().rposition(|&c| c != 0).unwrap_or(0) as u8;
        let mut ll_out = [0u32; 36];
        ll_out.copy_from_slice(&ll_count[..36]);
        let mut ml_out = [0u32; 53];
        ml_out.copy_from_slice(&ml_count[..53]);

        (coded, ll_out, of_count, ml_out, of_max)
    };
    Ok(out)
}

#[inline(always)]
pub(crate) fn write_sequences_inner(
    dst: &mut Vec<u8>,
    seqs: &[Seq],
    reps: &mut [u32; 3],
    entropy: &mut EntropyState,
    strategy: Strategy,
    tables: &mut MatchTables,
) -> Result<(), Error> {
    write_nseq(dst, seqs.len() as u32);
    if seqs.is_empty() {
        return Ok(());
    }

    // THE CODED PASS IS ONE NON-GENERIC CALL. `write_sequences_inner` is
    // compiled into three ISA twins for the FSE BIT-WRITING loop below; this
    // pass -- rep resolution, ll/ml/of coding and the three histograms -- was
    // stamped into each. Its only ISA-sensitive ops are the `leading_zeros`
    // in `ll_code`/`ml_code` (lzcnt vs `bsr`+xor, both a couple of uops), so
    // one shared copy trades a marginal encoding for two fewer stamps of the
    // whole pass. Output is identical either way -- the codes are the codes.
    let (coded, ll_count, of_count, ml_count, of_max) = build_coded_pass(seqs, reps, tables)?;
    let use_low = strategy.id() >= Strategy::Lazy.id();
    // WIN: fetch the final sequence ONCE, by value (`CodedSeq: Copy`).
    // `coded.len() - 1` underflows to `usize::MAX` on an empty `coded`, so
    // every one of the NINE `coded[last]` reads below had to carry its own
    // bounds check -- LLVM cannot rule out the wrapped index. `.last()` states
    // the same intent without the underflow, so all nine checks go, and the
    // empty case becomes a clean error instead of a panic.
    let last_seq = *coded.last().ok_or(Error::Corruption)?;
    // REFUTED, recorded: extracting these three `select_seq_table` calls into a
    // shared non-ISA `select_seq_tables` -- the `build_coded_pass` treatment,
    // and structurally the same opportunity -- measured **+348**. Each twin did
    // shrink (bmi2 2,535 -> 2,385), but the helper returns NINE values: three
    // `SeqTable`s and three `Vec`s. That tuple goes through memory, and the
    // moves cost more than the duplication saved.
    //
    // The lesson generalises: an extraction's win is (copies - 1) x body, and
    // its cost is the CALLING CONVENTION. When the interface is a handful of
    // scalars, as in `build_coded_pass`, the trade is free; when it is six
    // owned heap values, it is not. Price the return, not just the body.
    // (Measured when the headers were `Vec`s; they are stack buffers now, which
    // makes the returned tuple larger, not smaller.)
    let (ll_mode, ll_t, ll_hdr, of_mode, of_t, of_hdr, ml_mode, ml_t, ml_hdr) = {
        let _t = crate::prof::scope(crate::prof::Stage::EncodeTableSelect);
        let (ll_mode, ll_t, ll_hdr) = select_seq_table(
            &ll_count,
            36,
            9,
            &fse::DEFAULT_LL_NORM,
            6,
            entropy.ll.as_deref().map(|r| &**r),
            use_low,
            false,
            last_seq.llc as usize,
        )?;
        let of_needs_comp = of_max as usize >= fse::DEFAULT_OF_NORM.len();
        let (of_mode, of_t, of_hdr) = select_seq_table(
            &of_count,
            32,
            8,
            &fse::DEFAULT_OF_NORM,
            5,
            entropy.of.as_deref().map(|r| &**r),
            use_low,
            of_needs_comp,
            last_seq.ofc as usize,
        )?;
        let (ml_mode, ml_t, ml_hdr) = select_seq_table(
            &ml_count,
            53,
            9,
            &fse::DEFAULT_ML_NORM,
            6,
            entropy.ml.as_deref().map(|r| &**r),
            use_low,
            false,
            last_seq.mlc as usize,
        )?;
        (
            ll_mode, ll_t, ll_hdr, of_mode, of_t, of_hdr, ml_mode, ml_t, ml_hdr,
        )
    };

    crate::prof::note_seq_mode(ll_mode);
    crate::prof::note_seq_mode(of_mode);
    crate::prof::note_seq_mode(ml_mode);
    dst.push((ll_mode << 6) | (of_mode << 4) | (ml_mode << 2));
    dst.extend_from_slice(&ll_hdr);
    dst.extend_from_slice(&of_hdr);
    dst.extend_from_slice(&ml_hdr);

    let _fs = crate::prof::scope(crate::prof::Stage::EncodeFseSeq);
    let need = seq_stream_bound(&ll_count, &of_count, &ml_count, &ll_t, &of_t, &ml_t);
    // The scratch is kept INITIALISED at its high-water length across blocks
    // (never cleared), so the writes below are plain slice stores: no
    // `set_len`, no per-block zeroing. A quarter of headroom keeps a frame
    // whose blocks creep upward from reallocating on each of them.
    let mut bits = core::mem::take(&mut tables.bits_scratch);
    if bits.len() < need {
        bits = vec![0u8; need + need / 4];
    }
    let n = encode_seq_bits(&coded, &ll_t, &of_t, &ml_t, &mut bits)?;
    dst.extend_from_slice(bits.get(..n).ok_or(Error::Corruption)?);
    tables.bits_scratch = bits;
    tables.coded_scratch = coded;
    if entropy.ends {
        return Ok(());
    }
    // ALLOC-5 (N11): write back ONLY a table that is actually new.
    //
    // `prev` for each of the three is `entropy.<x>.as_ref()`, so on Repeat mode
    // the old code cloned `entropy.ll` and then assigned the clone straight back
    // onto `entropy.ll` -- two or three heap allocations to replace a table with
    // a copy of itself. Borrowing (`SeqTable::Ref`) makes that visible, and the
    // match consumes the carrier so the borrow of `entropy` ends before the
    // write. Byte-identical: the retained table is the same table either way.
    let ll_new = match ll_t {
        SeqTable::Own(t) => Some(RetainedTable::Own(t)),
        SeqTable::Static(t) => Some(RetainedTable::Static(t)),
        SeqTable::Ref(_) => None,
    };
    let of_new = match of_t {
        SeqTable::Own(t) => Some(RetainedTable::Own(t)),
        SeqTable::Static(t) => Some(RetainedTable::Static(t)),
        SeqTable::Ref(_) => None,
    };
    let ml_new = match ml_t {
        SeqTable::Own(t) => Some(RetainedTable::Own(t)),
        SeqTable::Static(t) => Some(RetainedTable::Static(t)),
        SeqTable::Ref(_) => None,
    };
    if let Some(t) = ll_new {
        entropy.ll = Some(alloc::sync::Arc::new(t));
    }
    if let Some(t) = of_new {
        entropy.of = Some(alloc::sync::Arc::new(t));
    }
    if let Some(t) = ml_new {
        entropy.ml = Some(alloc::sync::Arc::new(t));
    }
    Ok(())
}

/// SEQ-1: bytes `encode_seq_bits` may touch for a block with these histograms
/// and tables -- the bound that lets its loop write through a slice that
/// never grows.
///
/// Every term is a number the caller already holds. The extra bits are EXACT:
/// each code's count times its width, read off the three histograms (121
/// multiply-adds per block, nothing per sequence). An FSE step emits at most
/// `table_log` bits for a symbol its table encodes, and each table takes one
/// step per sequence but the last plus one final state flush -- `table_log`
/// bits per sequence, all told. `+ 1` is the end mark; `+ 8` is the width of
/// the last store, which starts at or before the stream's final whole byte.
pub(crate) fn seq_stream_bound(
    ll_count: &[u32; 36],
    of_count: &[u32; 32],
    ml_count: &[u32; 53],
    ll_t: &FseCTable,
    of_t: &FseCTable,
    ml_t: &FseCTable,
) -> usize {
    let logs =
        u64::from(ll_t.table_log()) + u64::from(of_t.table_log()) + u64::from(ml_t.table_log());
    let mut seqs = 0u64;
    let mut bits = 1u64;
    for (&n, &w) in ll_count.iter().zip(&crate::compressed::LL_BITS) {
        seqs += u64::from(n);
        bits += u64::from(n) * u64::from(w);
    }
    for (&n, &w) in ml_count.iter().zip(&crate::compressed::ML_BITS) {
        bits += u64::from(n) * u64::from(w);
    }
    for (code, &n) in of_count.iter().enumerate() {
        bits += u64::from(n) * code as u64;
    }
    ((bits + seqs * logs) >> 3) as usize + 8
}

/// SEQ-6: `LOW_MASK[n]` keeps the low `n` bits of a `u32` (all of them from 32
/// up) -- libzstd's `BIT_mask`. An FSE step emits the low `nb` bits of its
/// state with `nb` only known at run time; computed, that mask is a load of
/// -1, a variable shift (three micro-ops on the baseline x86-64 this crate
/// ships, where there is no `bzhi`) and a `not`, three times per sequence.
const LOW_MASK: [u32; 64] = {
    let mut m = [u32::MAX; 64];
    let mut n = 0;
    while n < 32 {
        m[n] = (1u32 << n) - 1;
        n += 1;
    }
    m
};

/// SEQ-1: the sequence section's bit accumulator -- libzstd's `BIT_CStream_t`
/// shape, as four locals over a slice sized before the loop.
///
/// `BitCStream` is the general writer and pays for it at every add: a test
/// for `nb_bits == 0`, a test for a full container, and a flush that reserves
/// through a growable `Vec` -- whose address escapes into the grow call, so
/// the container and the bit count are stored back to the stack after EVERY
/// add (88 spill stores in the loop this replaces). Here an add is three
/// operations with no test (zero bits add nothing, by arithmetic) and the
/// flushes sit at fixed points the caller proves safe.
struct SeqBitWriter<'a> {
    out: &'a mut [u8],
    pos: usize,
    acc: u64,
    nbits: u32,
}

impl SeqBitWriter<'_> {
    /// Append the low `nb` bits of `value`. The caller keeps `nbits + nb`
    /// under 64 (see the schedule in `encode_seq_bits`).
    #[inline(always)]
    fn add(&mut self, value: u32, nb: u32) {
        let low = value & LOW_MASK[(nb & 63) as usize];
        self.acc |= u64::from(low).wrapping_shl(self.nbits);
        self.nbits = self.nbits.wrapping_add(nb);
    }

    /// Append `nb` bits of a value that is ALREADY below `1 << nb` -- the
    /// merged extra bits, masked where they were computed.
    #[inline(always)]
    fn add_raw(&mut self, value: u64, nb: u32) {
        self.acc |= value.wrapping_shl(self.nbits);
        self.nbits = self.nbits.wrapping_add(nb);
    }

    /// Store the container, commit its whole bytes, keep the 0..=7 bit tail.
    /// The one bounds test is the price of writing through a safe slice; it
    /// fails only if the caller's size bound was wrong, and then cleanly.
    #[inline(always)]
    fn flush(&mut self) -> Result<(), Error> {
        let Some(w) = self.out.get_mut(self.pos..self.pos + 8) else {
            return Err(Error::Corruption);
        };
        w.copy_from_slice(&self.acc.to_le_bytes());
        self.pos += (self.nbits >> 3) as usize;
        self.acc = self.acc.wrapping_shr(self.nbits & !7);
        self.nbits &= 7;
        Ok(())
    }

    /// SEQ-2, the rare arm: extra bits that do not fit behind this
    /// sequence's three FSE steps. Flush first; a field wider than 56 bits
    /// (it can reach 63) then goes in two pieces, low 32 bits first -- the
    /// stream is LSB-first, so the split is invisible in the bytes.
    ///
    /// By VALUE in and out, and out of line: taking `&mut self` here would
    /// let the writer's address escape into a call inside the hot loop, which
    /// is exactly what pinned `BitCStream`'s fields to the stack.
    #[cold]
    #[inline(never)]
    #[cfg_attr(
        all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
        allow(unsafe_code),
        link_section = ".rwtext.rusty_zstd.add_wide"
    )]
    fn add_wide(mut self, mut ex: u64, mut ex_bits: u32) -> Result<Self, Error> {
        self.flush()?;
        if ex_bits > 56 {
            self.add_raw(ex & 0xFFFF_FFFF, 32);
            self.flush()?;
            ex >>= 32;
            ex_bits -= 32;
        }
        self.add_raw(ex, ex_bits);
        self.flush()?;
        Ok(self)
    }
}

/// SEQ-1: the FSE bit-writing loop of the sequence section, in its OWN frame.
/// Writes the stream into `out` and returns its length.
///
/// It was inlined into `encode_block` (4,161 instructions, a 2.3 KiB frame),
/// where the loop had no registers to itself: 501 instructions, 88 spill
/// stores and 103 stack reads per trip round, six `Vec` grow call sites, and
/// every table reached through two pointer loads. Out of line, with the
/// tables hoisted to slices (`FseCTable::seq_enc`) and the stream bounded up
/// front, the loop holds its state in registers and calls nothing.
///
/// THE FLUSH SCHEDULE (SEQ-2). A flush leaves at most 7 bits, and three FSE
/// steps add at most 27 (`table_log` <= 9), so the container holds at most 34
/// bits when the merged extra bits arrive. They are one field of 0..=63 bits:
///   * `nbits + ex_bits <= 63`, nearly always: one add, one flush;
///   * otherwise `add_wide`, out of line.
///
/// That one test is on the container's ACTUAL fill, so it fires only when the
/// bits truly do not fit -- libzstd (`ZSTD_encodeSequences_body`, 64-bit)
/// guards its two mid-sequence flushes on worst-case sums instead. SEQ-1 had
/// two unconditional flushes and three masked adds here. Flush points do not
/// change the bytes -- the stream is the same bits in the same order.
/// Counted on silesia at L1, L3, L9 and L19 (16 MiB caps): the wide arm ran
/// for under 0.0005% of every file's sequences (the census's resolution),
/// where a worst-case test (`ex_bits > 29`) would have fired on up to 0.57%
/// of them (nci at L19), and on 12 of the 56 that x-ray has at L1.
///
/// DECLINED, recorded (SEQ-8): copying the block's three tables side by side
/// (delta 3 x 64, states 3 x 512: 4.6 KiB of heap) so that every table read
/// is one base register plus a constant. The loop went 94 -> 89 instructions
/// and its stack reads 13 -> 7, and `EncodeFseSeq` measured 0.919 (0.876 to
/// 0.946 in all 11 cells, same harness as SEQ-1..7). But the copy costs ~68 ns
/// per BLOCK -- measured on the cell with one sequence per block, 150 -> 218
/// ns -- which puts the break-even near 160 sequences per block. The win is
/// ~0.4 ns/sequence on 128 KiB blocks, under 1% of an encode; the loss lands
/// on small payloads, where it is several percent. Not taken.
///
/// What still reloads from the stack in this loop is nine invariants -- three
/// delta pointers, three state-table pointers, three state masks -- against
/// fifteen registers. An `FseCTable` that kept `delta` and `state_table` in
/// ONE buffer would get the SEQ-8 loop without the copy.
#[inline(never)]
#[cfg_attr(
    all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.encode_seq_bits"
)]
pub(crate) fn encode_seq_bits(
    coded: &[CodedSeq],
    ll_t: &FseCTable,
    of_t: &FseCTable,
    ml_t: &FseCTable,
    out: &mut [u8],
) -> Result<usize, Error> {
    let (Some(ll), Some(of), Some(ml)) = (ll_t.seq_enc(), of_t.seq_enc(), ml_t.seq_enc()) else {
        return Err(Error::Corruption);
    };
    let Some((last, rest)) = coded.split_last() else {
        return Err(Error::Corruption);
    };
    // libzstd `ZSTD_encodeSequences`: the LAST sequence only initialises the
    // three states (`FSE_initCState2`) and writes its extra bits.
    let mut ml_s = ml_t.init_state2(last.mlc as usize);
    let mut of_s = of_t.init_state2(last.ofc as usize);
    let mut ll_s = ll_t.init_state2(last.llc as usize);
    let mut w = SeqBitWriter {
        out,
        pos: 0,
        acc: 0,
        nbits: 0,
    };
    // At most 16 + 16 + 31 = 63 bits, into an empty container.
    w.add_raw(last.ex, u32::from(last.ex_bits));
    w.flush()?;

    for c in rest.iter().rev() {
        let (s, nb) = of.step(of_s, c.ofc as usize);
        w.add(of_s, nb);
        of_s = s;
        let (s, nb) = ml.step(ml_s, c.mlc as usize);
        w.add(ml_s, nb);
        ml_s = s;
        let (s, nb) = ll.step(ll_s, c.llc as usize);
        w.add(ll_s, nb);
        ll_s = s;
        let ex_bits = u32::from(c.ex_bits);
        if w.nbits + ex_bits > 63 {
            w = w.add_wide(c.ex, ex_bits)?;
            continue;
        }
        w.add_raw(c.ex, ex_bits);
        w.flush()?;
    }

    // `FSE_flushCState` x3, then `BIT_closeCStream`: the end mark and the
    // zero-padded tail byte. 7 + 9 + 9 + 9 + 1 = 35 bits.
    w.add(ml_s, ml.table_log());
    w.add(of_s, of.table_log());
    w.add(ll_s, ll.table_log());
    w.add(1, 1);
    w.flush()?;
    if w.nbits > 0 {
        *w.out.get_mut(w.pos).ok_or(Error::Corruption)? = w.acc as u8;
        w.pos += 1;
    }
    Ok(w.pos)
}

/// A sequence table's NCount header: at most `2 * 53 + 8` bytes.
pub(crate) type SeqHdr = crate::scratch::StackBuf<128>;

/// SEQ-7: the Compressed candidate up to, but not including, the table build
/// -- its NCount header, normalised counts (`norm[..n]`) and log, as
/// `(hdr, n, log)`. See `select_seq_table`.
///
/// `None` when the table's bits alone reach `limit`: the header only adds to
/// them, so the candidate has lost and its header is never written.
#[inline(always)]
pub(crate) fn ncount_seq_norm(
    counts: &[u32],
    last_sym: usize,
    max_log: u8,
    use_low_prob: bool,
    norm: &mut [i16; 64],
    limit: u64,
) -> Result<Option<(SeqHdr, usize, u8, u64)>, Error> {
    // libzstd ZSTD_buildCTable: last sequence is FSE_initCState2 only, so drop
    // it from the normalized counts when it still leaves a usable distribution.
    // The alphabets are fixed by the format (LL 36, OF 32, ML 53), so the copy
    // fits on the stack.
    let mut buf = [0u32; 64];
    let buf = buf.get_mut(..counts.len()).ok_or(Error::Corruption)?;
    buf.copy_from_slice(counts);
    if let Some(c) = buf.get_mut(last_sym) {
        if *c > 1 {
            *c -= 1;
        }
    }
    let (n, log) = fse::norm_and_log(buf, max_log, use_low_prob, norm)?;
    let norm = norm.get(..n).ok_or(Error::Corruption)?;
    let bits = fse::norm_bit_cost(norm, log, counts);
    // Every header is at least one byte.
    if bits + 8 >= limit {
        return Ok(None);
    }
    let mut hdr = SeqHdr::default();
    hdr.n = fse::write_ncount_into(norm, log, &mut hdr.b)?;
    let cost = bits + (hdr.n as u64) * 8;
    Ok(Some((hdr, n, log, cost)))
}

/// ALLOC-5 (N11): a seq table that may be BORROWED.
///
/// `select_seq_table` returned an owned `FseCTable`, so the two winning modes
/// that already have one -- Repeat (the caller's `prev`) and Predefined (the
/// process-constant cached table from N9) -- each paid a full clone: two or
/// three heap allocations for a table the caller could simply borrow. Only the
/// Compressed mode genuinely builds a new one.
///
/// Derefs to `FseCTable`, so every consumer reads unchanged.
#[cfg(feature = "alloc")]
pub(crate) enum SeqTable<'a> {
    /// Already the table `entropy` holds -- nothing to write back.
    Ref(&'a FseCTable),
    /// The process-constant Predefined table -- retain by reference.
    Static(&'static FseCTable),
    Own(FseCTable),
}

#[cfg(feature = "alloc")]
impl core::ops::Deref for SeqTable<'_> {
    type Target = FseCTable;
    #[inline(always)]
    fn deref(&self) -> &FseCTable {
        match self {
            SeqTable::Ref(t) => t,
            SeqTable::Static(t) => t,
            SeqTable::Own(t) => t,
        }
    }
}

/// Select Predefined / RLE / FSE-compressed / Repeat. Returns (mode, table, header bytes).
///
/// `#[inline(never)]`, NOT `always`. This runs THREE TIMES PER BLOCK -- once
/// each for litlen, offset and matchlen -- so a call is free at that
/// frequency. Inlined it was reproduced 3x in `write_sequences_inner`, and
/// that function has THREE twins (baseline / bmi2 / avx2), so the selector's
/// whole body existed NINE times. `write_sequences` was the largest lump left
/// in the crate at 12,413 x 3 = 36K instructions.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
#[cfg_attr(
    all(
        feature = "esp32-iram-small",
        target_arch = "xtensa",
        target_os = "none"
    ),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.select_seq_table"
)]
pub(crate) fn select_seq_table<'a>(
    counts: &[u32],
    _alphabet: usize,
    max_log: u8,
    default_norm: &[i16],
    default_log: u8,
    prev: Option<&'a FseCTable>,
    use_low_prob: bool,
    force_compressed: bool,
    last_sym: usize,
) -> Result<(u8, SeqTable<'a>, SeqHdr), Error> {
    let total: u32 = counts.iter().sum();
    let most = counts.iter().copied().max().unwrap_or(0);
    // libzstd ZSTD_selectEncodingType: a single symbol is always RLE.
    if total > 0 && most == total {
        let sym = counts.iter().position(|&c| c == total).unwrap_or(0) as u8;
        let mut hdr = SeqHdr::default();
        hdr.b[0] = sym;
        hdr.n = 1;
        return Ok((1, SeqTable::Own(FseCTable::rle(u16::from(sym))), hdr));
    }

    // N9 probe: this rebuilds an RFC-CONSTANT ctable -- three heap allocations,
    // a cumul pass, the serial spread, a scatter into state_table and the delta
    // build -- for a value fixed for the life of the process.
    // N9: hand out the process-constant table by reference. Only the losing
    // path below needs to own it, and Predefined winning is the minority case.
    let basic_owned;
    let cached = fse::default_ctable(default_norm, default_log);
    let basic: &fse::FseCTable = match cached {
        Some(t) => t,
        None => {
            #[cfg(feature = "profile")]
            N9_BASIC.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            basic_owned = fse::FseCTable::from_norm(default_norm, default_log)?;
            &basic_owned
        }
    };
    // Too few sequences for a table of their own and no earlier one to repeat:
    // Predefined, whatever it costs.
    //
    // Below lazy the floor is C's (`ZSTD_selectEncodingType` at strategy fast):
    // 72 sequences for literal and match lengths, 36 for offsets. A table can
    // still win a byte or so under it, but pricing one took a fifth of the time
    // of a 1 KiB message at L1. Measured 2026-12-25 on messages of 1 KiB: L1
    // about 20% faster for 0.13% more bytes, L3 about 14% for 0.21%; no more
    // bytes on average at 256 B, and nothing measurable from 4 KiB up.
    let floor = if use_low_prob {
        8
    } else {
        (9u32 << default_log) >> 3
    };
    if prev.is_none() && !force_compressed && total < floor {
        let table = match cached {
            Some(t) => SeqTable::Static(t),
            None => SeqTable::Own(basic.clone()),
        };
        return Ok((0, table, SeqHdr::default()));
    }
    let mut best_mode = 0u8;
    let mut best_table: Option<SeqTable<'a>> = None;
    let mut best_hdr = SeqHdr::default();
    let mut best_cost = basic.bit_cost(counts);

    if let Some(p) = prev {
        let c = p.bit_cost(counts);
        // A table that cannot code this block is no candidate, even against a
        // Predefined one that cannot either (offset codes above 28).
        if c < u64::MAX / 4 && c <= best_cost {
            best_mode = 3;
            // ALLOC-5: borrow the caller's table instead of cloning it.
            best_table = Some(SeqTable::Ref(p));
            best_cost = c;
        }
    }

    if total >= 8 {
        // SEQ-7: PRICE the Compressed candidate before BUILDING it.
        //
        // This built the whole `FseCTable` -- symbol spread, state table,
        // delta table, two pool round trips -- only to ask it `bit_cost`, and
        // then dropped it whenever Repeat or Predefined had already won:
        // 14-61% of calls on silesia at L1-L9, by file. The price needs only
        // the normalised counts (`fse::norm_bit_cost` is `bit_cost` read off
        // them, and a test holds the two equal), so the build now happens for
        // the winner alone. The decision and its inputs are unchanged.
        let mut norm = [0i16; 64];
        let limit = if force_compressed {
            u64::MAX
        } else {
            best_cost
        };
        if let Ok(Some((hdr, n, table_log, c))) =
            ncount_seq_norm(counts, last_sym, max_log, use_low_prob, &mut norm, limit)
        {
            let norm = &norm[..n];
            // A candidate whose build fails was never a candidate -- the same
            // outcome as when the build came first.
            let built = if c < best_cost || force_compressed {
                FseCTable::from_norm(norm, table_log).ok()
            } else {
                None
            };
            if let Some(ct) = built {
                best_mode = 2;
                best_table = Some(SeqTable::Own(ct));
                best_hdr = hdr;
                best_cost = c;
            }
        }
    }

    if force_compressed && best_mode == 0 {
        let mut norm = [0i16; 64];
        let (hdr, n, log, _) =
            ncount_seq_norm(counts, last_sym, max_log, use_low_prob, &mut norm, u64::MAX)?
                .ok_or(Error::Corruption)?;
        let ct = FseCTable::from_norm(&norm[..n], log)?;
        return Ok((2, SeqTable::Own(ct), hdr));
    }
    let _ = best_cost;
    // ALLOC-5, CORRECTED: the Predefined fallback must stay OWNED.
    //
    // Returning `Ref(cached)` here looked free and changed the bitstream --
    // `bytegate` caught it on mozilla. The caller writes the returned table into
    // `entropy.<x>`, which becomes the NEXT block's `prev`; on Predefined mode
    // the old code therefore replaced the retained table with the predefined
    // one. Skipping that write-back left the previous (compressed) table in
    // place, the next block's Repeat test saw a different `prev`, and the
    // decisions diverged.
    //
    // So `SeqTable::Ref` now means exactly one thing: "this IS the table
    // `entropy` already holds, so there is nothing to write back." It is
    // produced only on the Repeat path, from `prev`. Every other mode owns.
    // ALLOC-7: Predefined retains the cached `&'static` table by reference.
    // ALLOC-5's correction still holds -- this MUST still be written back, and
    // `SeqTable::Static` carries that instruction; what it no longer does is
    // clone a process constant to do it.
    Ok((
        best_mode,
        best_table.unwrap_or_else(|| match cached {
            Some(t) => SeqTable::Static(t),
            None => SeqTable::Own(basic.clone()),
        }),
        best_hdr,
    ))
}

/// One sequence between the coding pass and the bit-writing loop: 16 bytes.
///
/// SEQ-2: this was 20 bytes of five fields the writer added one at a time --
/// `llx`/`llb`, `mlx`/`mlb`, `ofx` -- each add masking its value again and
/// shifting it into the container. The three are consecutive in the stream,
/// so they are one field: `ex`, `ex_bits` wide.
#[derive(Clone, Copy)]
pub(crate) struct CodedSeq {
    /// `llx | mlx << llb | ofx << (llb + mlb)`: the extra bits, in stream order.
    pub(crate) ex: u64,
    /// `llb + mlb + ofc`: at most 16 + 16 + 31 = 63.
    pub(crate) ex_bits: u8,
    pub(crate) llc: u8,
    pub(crate) mlc: u8,
    pub(crate) ofc: u8,
}

impl CodedSeq {
    /// Fill value for scratch slots a block has not written yet.
    pub(crate) const EMPTY: Self = Self {
        ex: 0,
        ex_bits: 0,
        llc: 0,
        mlc: 0,
        ofc: 0,
    };
}
