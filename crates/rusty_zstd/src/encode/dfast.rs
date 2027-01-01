//! The DFast ladder (L3-L4): two hash tables, the short one tag-packed.
//!
//! Split out of `encode.rs` verbatim. The only edit is visibility: a
//! moved item that was private is now `pub(crate)`, so the parent can
//! still name it. That changes who may reference a symbol, not what is
//! emitted for it -- checked, not assumed: the asm board was identical
//! in all thirty-two columns across the move, which matters because
//! this crate builds at the default `codegen-units = 16`, where rustc
//! partitions codegen units BY MODULE and layout can move inlining.

use super::*;
/// Split out for register allocation -- see brick 48 on `find_fast_impl`.
#[inline(never)]
#[cfg_attr(
    all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.find_dfast"
)]
pub(crate) fn find_dfast(
    src: &[u8],
    block_start: usize,
    block_end: usize,
    window: usize,
    params: CompressionParameters,
    tables: &mut MatchTables,
    reps: [u32; 3],
) -> (Vec<Seq>, Vec<u8>) {
    // Fold the hash shift to an immediate for the values the level table
    // actually produces: L3 uses 17, L4 uses 18, smaller inputs pick lower rows.
    // 12..=20 covers every reachable case; the runtime arm is a safety net, not
    // a hot path. `tables.hash_log` is the AUTHORITATIVE clamped value (brick
    // 52) -- `find_dfast` had been reading `params.hash_log` instead, which is
    // the same today only because `compression_params` clamps to the same range.
    // W8: the same BMI2 redundancy `find_fast` carried (see W5). `shrx` takes
    // its shift count from any GPR, so on the twins the HLOG immediate buys
    // nothing -- and DFast pays it TWICE per position (4-byte + 8-byte hash)
    // across five specialised copies. Route the twins to the generic copy and
    // keep brick 54's fold on the baseline arm that still needs it.
    //
    // The ISA choice moves here too, out of the five `find_dfast_impl` bodies.
    // REFUTED HERE, recorded so it is not retried: collapsing this HLOG axis
    // the way W4 collapsed `find_fast`'s measured **+81 crate-wide** (this
    // function -245... -178, and ~+259 elsewhere). `find_fast`'s axis was
    // six-fold over a ~965-instruction body; DFast's five copies had already
    // been largely merged by LLVM, so there was no duplication left to
    // recover and the generic form only cost spills. The same lever is not
    // the same win at a different multiplier -- price the copies, not the
    // pattern.
    macro_rules! go {
        ($h:expr, $p:expr) => {{
            // D6: TWIN RETIRED on its ISA density -- 1,287 instructions of
            // duplicated body converting EIGHTEEN BMI2 ops, 72 per op. Same
            // test that retired the greedy (123/op), lazy (111/op), chain
            // (152/op) and bt-runtime (97/op) twins, and the same precedent:
            // W4/W5/W6 retired the HLOG and (hash_log, chain_log) trees on the
            // argument that `shr %cl` and `shrx` are both one uop on any CPU
            // that HAS BMI2. DFast pays that shift twice per position, which is
            // exactly why 18 conversions is all a whole duplicate body bought.
            let out = find_dfast_impl::<$h, $p>(
                src,
                block_start,
                block_end,
                window,
                params,
                tables,
                reps,
            );
            out
        }};
    }
    // W11: SIX CALL SITES BECOME ONE.
    //
    // A FIRST ATTEMPT AT THIS WAS REFUTED AND THE REFUTATION WAS WRONG; the
    // correction is worth recording because the failure mode is subtle. That
    // attempt changed only the CONST (`find_dfast_impl::<$h>` -> `::<0>`) and
    // measured -178, which read as "LLVM had already merged the copies". It
    // had not. `find_dfast_impl` is `#[inline(always)]`, and inlining happens
    // PER CALL SITE -- six sites inline six bodies even when all six name the
    // identical monomorphisation. Collapsing the const made the six copies
    // identical without making them one.
    //
    // So the `find_fast` lesson (W4) needed its other half (W5): kill the
    // AXIS *and* the DISPATCH. `HLOG` here reaches only
    // `let hlog = if HLOG == 0 { tables.hash_log } else { HLOG };`, after
    // which `hlog` and the `dtag_shift` derived from it travel as ordinary
    // runtime arguments into `dfast_hash_pair`, `hash8` and the fill walk --
    // so six bodies bought two shift immediates, and DFast pays them twice
    // per position (4-byte + 8-byte hash).
    //
    // GATE 5's census (below, kept for the record) established that only
    // hash_log {14..18} are reachable and culled 12/13/19/20. That was the
    // right cut for the wrong axis: reachability decides which SPECIALISATIONS
    // are dead, never whether the specialisation is worth its I-cache.
    //
    // `dfast_spec_enabled()` selected between the specialised arms and the
    // generic one; with no specialised arms left there is nothing to select.
    //
    // BRICK 21: the one axis that IS worth a body -- the tag representation.
    // `packed` reaches the probe (`get_h_tag`/`get_hl_tag` per position), the
    // insert (`put_h_tag`/`put_hl_tag` per position), `dtag_on`, and the
    // after-match fill; the per-position path tested it and kept the
    // array-form state live for nothing. Two bodies, chosen once per block.
    if lean_ok(tables, block_start) {
        return find_dfast_lean_sel(src, block_start, block_end, window, params, tables, reps);
    }
    if tables.pack_tags {
        go!(0, true)
    } else {
        go!(0, false)
    }
}

/// EXPERIMENT: picks the lean loop from `RZSTD_LEAN`. Outlined so the
/// variants add one call to `find_dfast`, not their selection code.
#[inline(never)]
fn find_dfast_lean_sel(
    src: &[u8],
    block_start: usize,
    block_end: usize,
    window: usize,
    params: CompressionParameters,
    tables: &mut MatchTables,
    reps: [u32; 3],
) -> (Vec<Seq>, Vec<u8>) {
    let v = lean_arm_v();
    if v >= 2 {
        // Variants 1 and 2 need a frame's only block from zero-filled
        // tables; under RZSTD_LEAN_ALL they run as lean4.
        let fresh = !lean_all();
        if v >= 3 && fresh {
            if v == 6 && block_end < 0x00FF_FFFF {
                return find_dfast_lean4_fresh::<true, true, true>(
                    src,
                    block_start,
                    block_end,
                    window,
                    params,
                    tables,
                    reps,
                );
            }
            if v == 5 && block_end < 0x00FF_FFFF {
                return find_dfast_lean4_fresh::<true, true, false>(
                    src,
                    block_start,
                    block_end,
                    window,
                    params,
                    tables,
                    reps,
                );
            }
            if v == 4 && block_end < 0x00FF_FFFF {
                return find_dfast_lean4_fresh::<true, false, false>(
                    src,
                    block_start,
                    block_end,
                    window,
                    params,
                    tables,
                    reps,
                );
            }
            return find_dfast_lean4_fresh::<false, false, false>(
                src,
                block_start,
                block_end,
                window,
                params,
                tables,
                reps,
            );
        }
        return find_dfast_lean4(src, block_start, block_end, window, params, tables, reps);
    }
    find_dfast_lean(src, block_start, block_end, window, params, tables, reps)
}

/// EXPERIMENT (exp/l3-lean): a frame that is one small block, with no history
/// before it, takes the lean loop below. A block at 0 has none: after a
/// dictionary's content or a prefix it starts later, and with `prime_only`
/// (`frame_start` at the payload) `prime_tables` has already filled the slots
/// with the prefix's positions, packed with their tags when the frame packs
/// its tags, which the lean loops would read as plain positions.
#[inline(always)]
fn lean_ok(tables: &MatchTables, block_start: usize) -> bool {
    (lean_all() || (tables.frame_ends && block_start == 0))
        && tables.hash_log <= lean_max_hlog()
        && lean_arm()
}

/// EXPERIMENT: `RZSTD_LEAN=0` sends every block to the main loop (bench-arms
/// builds only), so one binary can time both loops.
fn lean_arm() -> bool {
    lean_arm_v() != 0
}

/// EXPERIMENT: the largest table log the lean loop takes (`RZSTD_LEAN_HLOG`,
/// default 14).
fn lean_max_hlog() -> u32 {
    #[cfg(feature = "std")]
    {
        use core::sync::atomic::Ordering;
        let c = LEAN_HLOG.load(Ordering::Relaxed);
        if c != 0 {
            return c - 1;
        }
        let v: u32 = crate::env_knob_parse("RZSTD_LEAN_HLOG")
            .unwrap_or(14)
            .min(30);
        LEAN_HLOG.store(v + 1, Ordering::Relaxed);
        v
    }
    #[cfg(not(feature = "std"))]
    14
}
#[cfg(feature = "std")]
static LEAN_HLOG: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// EXPERIMENT: `RZSTD_LEAN_ALL=1` lets the lean loop take every block, not
/// only a one-block frame's.
fn lean_all() -> bool {
    #[cfg(feature = "std")]
    {
        use core::sync::atomic::Ordering;
        let c = LEAN_ALL.load(Ordering::Relaxed);
        if c != 0 {
            return c == 2;
        }
        let v = crate::env_knob_is1("RZSTD_LEAN_ALL");
        LEAN_ALL.store(if v { 2 } else { 1 }, Ordering::Relaxed);
        v
    }
    #[cfg(not(feature = "std"))]
    false
}
#[cfg(feature = "std")]
static LEAN_ALL: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

fn main_r2() -> bool {
    #[cfg(feature = "std")]
    {
        use core::sync::atomic::Ordering;
        let c = MAIN_R2.load(Ordering::Relaxed);
        if c != 0 {
            return c == 2;
        }
        let v = crate::env_knob_is1("RZSTD_MAIN_R2");
        MAIN_R2.store(if v { 2 } else { 1 }, Ordering::Relaxed);
        v
    }
    #[cfg(not(feature = "std"))]
    false
}
#[cfg(feature = "std")]
static MAIN_R2: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

fn lean_r2() -> bool {
    #[cfg(feature = "std")]
    {
        use core::sync::atomic::Ordering;
        let c = LEAN_R2.load(Ordering::Relaxed);
        if c != 0 {
            return c == 2;
        }
        let v = crate::env_knob_is1("RZSTD_LEAN_R2");
        LEAN_R2.store(if v { 2 } else { 1 }, Ordering::Relaxed);
        v
    }
    #[cfg(not(feature = "std"))]
    false
}
#[cfg(feature = "std")]
static LEAN_R2: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

fn lean_h5() -> bool {
    #[cfg(feature = "std")]
    {
        use core::sync::atomic::Ordering;
        let c = LEAN_H5.load(Ordering::Relaxed);
        if c != 0 {
            return c == 2;
        }
        let v = crate::env_knob_is1("RZSTD_LEAN_H5");
        LEAN_H5.store(if v { 2 } else { 1 }, Ordering::Relaxed);
        v
    }
    #[cfg(not(feature = "std"))]
    false
}
#[cfg(feature = "std")]
static LEAN_H5: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// 0 main loop, 1 lean (default), 2 lean4, 3 lean4 without the window
/// tests, 4 that with tagged slots, 5 that with the match length counted
/// inline, 6 that with the hash multipliers held as values.
fn lean_arm_v() -> u8 {
    #[cfg(feature = "std")]
    {
        use core::sync::atomic::Ordering;
        let c = LEAN_ARM.load(Ordering::Relaxed);
        if c != 0 {
            return c - 1;
        }
        let v: u8 = crate::env_knob_parse("RZSTD_LEAN").unwrap_or(1).min(6);
        LEAN_ARM.store(v + 1, Ordering::Relaxed);
        v
    }
    #[cfg(not(feature = "std"))]
    1
}
#[cfg(feature = "std")]
static LEAN_ARM: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// EXPERIMENT: a plain double-fast pass. Step 1, accelerating as the main
/// loop does; untagged slots (`pos + 1`, 0 empty); no speculative pipe; the
/// long table is probed at `ip + 1` only after a short match at `ip`.
#[inline(never)]
#[allow(unsafe_code)]
fn find_dfast_lean(
    src: &[u8],
    block_start: usize,
    block_end: usize,
    window: usize,
    params: CompressionParameters,
    tables: &mut MatchTables,
    reps: [u32; 3],
) -> (Vec<Seq>, Vec<u8>) {
    let mls = params.min_match.max(3) as usize;
    let block_len = block_end - block_start;
    let (mut seqs, mut lits, g) =
        match dfast_finder_prologue(src, block_start, block_end, block_len, mls, tables) {
            Ok(t) => t,
            Err(out) => return out,
        };
    let lp_w = if g.lp { LIT_PUSH_WIDTH } else { 0 };
    let hlog = tables.hash_log;
    let dtag_shift = 32u32.saturating_sub(hlog.min(32));
    let dlong_shift = 64u32.saturating_sub(hlog.min(32));
    let sk = 8.min(mls);
    let smask = if sk == 8 {
        u64::MAX
    } else {
        (1u64 << (8 * sk)) - 1
    };
    let lowest = block_start.saturating_sub(window).max(tables.frame_start);
    let ilimit = block_end.saturating_sub(8);
    let mut ip = block_start;
    let mut anchor = block_start;
    let mut rep1 = reps[0] as usize;
    // EXPERIMENT (`RZSTD_LEAN_R2=1`): the second repeat offset, tested where
    // each match ends (RFC 8878 3.1.1.5: after a zero-literal sequence,
    // offset value 1 means Repeated_Offset2, the cheapest code there is).
    let r2_on = lean_r2();
    let mut rep2 = reps[1] as usize;
    let mut rep_hits = 0u64;
    // EXPERIMENT: `RZSTD_LEAN_H5=1` indexes the short table by all `mls`
    // bytes instead of 4.
    let h5 = lean_h5();
    let sshift = 64 - hlog.min(32);
    let sidx = |v: u64, h4: usize| -> usize {
        if h5 {
            ((v & smask).wrapping_mul(FAST_HASH_PRIME64) >> sshift) as usize
        } else {
            h4
        }
    };
    let hs: &mut [u32] = &mut tables.hash;
    let hl: &mut [u32] = &mut tables.hash_long;
    // Both tables hold `1 << hash_log` slots and every hash below is shifted
    // down to `hash_log` bits (see `put_h`), so no access is out of range.
    debug_assert!(hs.len() == 1 << hlog && hl.len() == 1 << hlog);
    macro_rules! get {
        ($t:expr, $h:expr) => {{
            let h = $h;
            debug_assert!(h < $t.len());
            *unsafe { $t.get_unchecked(h) } as usize
        }};
    }
    macro_rules! put {
        ($t:expr, $h:expr, $v:expr) => {{
            let h = $h;
            debug_assert!(h < $t.len());
            *unsafe { $t.get_unchecked_mut(h) } = ($v) as u32;
        }};
    }
    macro_rules! rep2_run {
        () => {
            while r2_on && ip <= ilimit && rep2 != 0 && ip >= lowest + rep2 {
                let back = ip - rep2;
                if load_u64le(src, back) as u32 != load_u64le(src, ip) as u32 {
                    break;
                }
                let ml = 4 + count_match_fast(src, back + 4, ip + 4, block_end);
                put!(
                    hs,
                    sidx(
                        load_u64le(src, ip),
                        dfast_hash_pair(src, ip, dtag_shift, smask, dlong_shift).0
                    ),
                    ip + 1
                );
                put!(
                    hl,
                    dfast_hash_pair(src, ip, dtag_shift, smask, dlong_shift).2,
                    ip + 1
                );
                seqs.push(Seq {
                    litlen: 0,
                    matchlen: ml as u32,
                    offset: rep2 as u32,
                });
                core::mem::swap(&mut rep1, &mut rep2);
                ip += ml;
                anchor = ip;
            }
        };
    }
    while ip <= ilimit {
        if let Some(ml) = try_rep1(src, ip, rep1, lowest, block_end, ilimit) {
            rep_hits += 1;
            let mstart = ip + 1;
            push_literals(&mut lits, src, anchor, mstart, lp_w);
            seqs.push(Seq {
                litlen: (mstart - anchor) as u32,
                matchlen: ml as u32,
                offset: rep1 as u32,
            });
            ip = mstart + ml;
            anchor = ip;
            rep2_run!();
            continue;
        }
        let cur = load_u64le(src, ip);
        let (h4, _, h8) = dfast_hash_pair(src, ip, dtag_shift, smask, dlong_shift);
        let h4 = sidx(cur, h4);
        let c4 = get!(hs, h4);
        let c8 = get!(hl, h8);
        put!(hs, h4, ip + 1);
        put!(hl, h8, ip + 1);
        let (mut best_ip, mut best_m, mut best_ml) = (ip, 0usize, 0usize);
        if c8 > lowest && ip - (c8 - 1) <= window && load_u64le(src, c8 - 1) == cur {
            best_m = c8 - 1;
            best_ml = 8 + count_match_fast(src, best_m + 8, ip + 8, block_end);
        } else if c4 > lowest
            && ip - (c4 - 1) <= window
            && (load_u64le(src, c4 - 1) ^ cur) & smask == 0
        {
            best_m = c4 - 1;
            best_ml = sk + count_match_fast(src, best_m + sk, ip + sk, block_end);
            if ip < ilimit {
                let h8b = hash8_shift(src, ip + 1, dlong_shift);
                let c8b = get!(hl, h8b);
                put!(hl, h8b, ip + 2);
                if c8b > lowest
                    && ip + 1 - (c8b - 1) <= window
                    && load_u64le(src, c8b - 1) == load_u64le(src, ip + 1)
                {
                    let ml8 = 8 + count_match_fast(src, c8b - 1 + 8, ip + 1 + 8, block_end);
                    if ml8 > best_ml {
                        best_ip = ip + 1;
                        best_m = c8b - 1;
                        best_ml = ml8;
                    }
                }
            }
        }
        if best_ml >= mls {
            let found_ip = best_ip;
            while best_ip > anchor && best_m > lowest && src[best_ip - 1] == src[best_m - 1] {
                best_ip -= 1;
                best_m -= 1;
                best_ml += 1;
            }
            push_literals(&mut lits, src, anchor, best_ip, lp_w);
            seqs.push(Seq {
                litlen: (best_ip - anchor) as u32,
                matchlen: best_ml as u32,
                offset: (best_ip - best_m) as u32,
            });
            let off = best_ip - best_m;
            if off != rep1 {
                rep2 = rep1;
                rep1 = off;
            }
            let end = best_ip + best_ml;
            // The shipped fill: short at found_ip + 2, long at ip + 2.
            let (sa, la) = (found_ip + 2, ip + 2);
            if sa <= ilimit {
                let hsa = dfast_hash_pair(src, sa, dtag_shift, smask, dlong_shift).0;
                put!(hs, sidx(load_u64le(src, sa), hsa), sa + 1);
            }
            if la <= ilimit {
                put!(
                    hl,
                    dfast_hash_pair(src, la, dtag_shift, smask, dlong_shift).2,
                    la + 1
                );
            }
            ip = end;
            anchor = ip;
            rep2_run!();
        } else {
            ip += 1 + ((ip - anchor) >> 8);
        }
    }
    dfast_finder_epilogue(
        tables, src, &seqs, &mut lits, anchor, block_end, rep_hits, 0, 0, false, 0, 0, 0, 0, 0, 0,
    );
    (seqs, lits)
}

/// EXPERIMENT: lean with one decision branch per position.
#[inline(never)]
#[allow(unsafe_code)]
fn find_dfast_lean4(
    src: &[u8],
    block_start: usize,
    block_end: usize,
    window: usize,
    params: CompressionParameters,
    tables: &mut MatchTables,
    reps: [u32; 3],
) -> (Vec<Seq>, Vec<u8>) {
    let mls = params.min_match.max(3) as usize;
    let block_len = block_end - block_start;
    let (mut seqs, mut lits, g) =
        match dfast_finder_prologue(src, block_start, block_end, block_len, mls, tables) {
            Ok(t) => t,
            Err(out) => return out,
        };
    let lp_w = if g.lp { LIT_PUSH_WIDTH } else { 0 };
    let hlog = tables.hash_log;
    let dtag_shift = 32u32.saturating_sub(hlog.min(32));
    let dlong_shift = 64u32.saturating_sub(hlog.min(32));
    let sk = 8.min(mls);
    let smask = if sk == 8 {
        u64::MAX
    } else {
        (1u64 << (8 * sk)) - 1
    };
    let lowest = block_start.saturating_sub(window).max(tables.frame_start);
    let ilimit = block_end.saturating_sub(8);
    let mut ip = block_start;
    let mut anchor = block_start;
    let mut rep1 = reps[0] as usize;
    let mut rep_hits = 0u64;
    let hs: &mut [u32] = &mut tables.hash;
    let hl: &mut [u32] = &mut tables.hash_long;
    // Both tables hold `1 << hash_log` slots and every hash below is shifted
    // down to `hash_log` bits (see `put_h`), so no access is out of range.
    debug_assert!(hs.len() == 1 << hlog && hl.len() == 1 << hlog);
    macro_rules! get {
        ($t:expr, $h:expr) => {{
            let h = $h;
            debug_assert!(h < $t.len());
            *unsafe { $t.get_unchecked(h) } as usize
        }};
    }
    macro_rules! put {
        ($t:expr, $h:expr, $v:expr) => {{
            let h = $h;
            debug_assert!(h < $t.len());
            *unsafe { $t.get_unchecked_mut(h) } = ($v) as u32;
        }};
    }
    let ld32 = |i: usize| -> u32 { load_u64le(src, i) as u32 };
    while ip <= ilimit {
        // Every load and test first, without branches; one branch on "any hit".
        let cur = load_u64le(src, ip);
        let (h4, _, h8) = dfast_hash_pair(src, ip, dtag_shift, smask, dlong_shift);
        let c4 = get!(hs, h4);
        let c8 = get!(hl, h8);
        put!(hs, h4, ip + 1);
        put!(hl, h8, ip + 1);
        let at = ip + 1;
        let back = at.wrapping_sub(rep1);
        let rok = (rep1 != 0) & (at >= rep1) & (back >= lowest);
        let ra = if rok { back } else { lowest };
        let rhit = rok & (ld32(ra) == (cur >> 8) as u32);
        let m8 = c8.wrapping_sub(1);
        let ok8 = (c8 > lowest) & (ip.wrapping_sub(m8) <= window);
        let a8 = if ok8 { m8 } else { lowest };
        let hit8 = ok8 & (load_u64le(src, a8) == cur);
        let m4 = c4.wrapping_sub(1);
        let ok4 = (c4 > lowest) & (ip.wrapping_sub(m4) <= window);
        let a4 = if ok4 { m4 } else { lowest };
        let hit4 = ok4 & ((load_u64le(src, a4) ^ cur) & smask == 0);
        if !(rhit | hit8 | hit4) {
            ip += 1 + ((ip - anchor) >> 8);
            continue;
        }
        if rhit {
            if let Some(ml) = try_rep1(src, ip, rep1, lowest, block_end, ilimit) {
                rep_hits += 1;
                let mstart = ip + 1;
                push_literals(&mut lits, src, anchor, mstart, lp_w);
                seqs.push(Seq {
                    litlen: (mstart - anchor) as u32,
                    matchlen: ml as u32,
                    offset: rep1 as u32,
                });
                ip = mstart + ml;
                anchor = ip;
                continue;
            }
        }
        let (mut best_ip, mut best_m, mut best_ml) = (ip, 0usize, 0usize);
        if hit8 {
            best_m = m8;
            best_ml = 8 + count_match_fast(src, best_m + 8, ip + 8, block_end);
        } else if hit4 {
            best_m = m4;
            best_ml = sk + count_match_fast(src, best_m + sk, ip + sk, block_end);
            if ip < ilimit {
                let h8b = hash8_shift(src, ip + 1, dlong_shift);
                let c8b = get!(hl, h8b);
                put!(hl, h8b, ip + 2);
                if c8b > lowest
                    && ip + 1 - (c8b - 1) <= window
                    && load_u64le(src, c8b - 1) == load_u64le(src, ip + 1)
                {
                    let ml8 = 8 + count_match_fast(src, c8b - 1 + 8, ip + 1 + 8, block_end);
                    if ml8 > best_ml {
                        best_ip = ip + 1;
                        best_m = c8b - 1;
                        best_ml = ml8;
                    }
                }
            }
        }
        if best_ml >= mls {
            let found_ip = best_ip;
            while best_ip > anchor && best_m > lowest && src[best_ip - 1] == src[best_m - 1] {
                best_ip -= 1;
                best_m -= 1;
                best_ml += 1;
            }
            push_literals(&mut lits, src, anchor, best_ip, lp_w);
            seqs.push(Seq {
                litlen: (best_ip - anchor) as u32,
                matchlen: best_ml as u32,
                offset: (best_ip - best_m) as u32,
            });
            rep1 = best_ip - best_m;
            let end = best_ip + best_ml;
            // The shipped fill: short at found_ip + 2, long at ip + 2.
            let (sa, la) = (found_ip + 2, ip + 2);
            if sa <= ilimit {
                put!(
                    hs,
                    dfast_hash_pair(src, sa, dtag_shift, smask, dlong_shift).0,
                    sa + 1
                );
            }
            if la <= ilimit {
                put!(
                    hl,
                    dfast_hash_pair(src, la, dtag_shift, smask, dlong_shift).2,
                    la + 1
                );
            }
            ip = end;
            anchor = ip;
        } else {
            ip += 1 + ((ip - anchor) >> 8);
        }
    }
    dfast_finder_epilogue(
        tables, src, &seqs, &mut lits, anchor, block_end, rep_hits, 0, 0, false, 0, 0, 0, 0, 0, 0,
    );
    (seqs, lits)
}

/// EXPERIMENT: lean4 on a frame's only block, without the window tests
/// (`RZSTD_LEAN=3`, variant 1 on #75), and with tagged slots as well when
/// `TAGS` (`RZSTD_LEAN=4`, variant 2).
///
/// Without window tests: this runs only on a frame's only block, from
/// tables the frame zero-filled (`lean_ok` without `RZSTD_LEAN_ALL`). There
/// every slot above `lowest` was written earlier in this block, so
/// `ip - m < block_len`, and a block never exceeds the window
/// (`frame_block_max`). The repeat offset keeps one test: a dictionary with
/// entropy tables but no content reaches here at position 0 with the
/// dictionary's offsets, so `1 <= rep1 <= ip + 1 - lowest` is still needed,
/// now as one unsigned compare.
///
/// `TAGS` keeps the main loop's packed form: `pos + 1` in the low 24 bits
/// and the `min_match`-byte tag on top. The branch on "any hit" then reads
/// only the slots and the repeat bytes, and loads candidate bytes only
/// after it. A match needs the first `min_match` bytes equal (8 for a long
/// one, and `min_match <= 8`), so a tag mismatch never hides one: both
/// variants give lean4's bytes.
///
/// `INL` (`RZSTD_LEAN=5`, with `TAGS`) counts match lengths with
/// `count_fwd` and tests the repeat offset with `try_rep1_fwd`, both inline,
/// in place of `count_match_fast` and `try_rep1`, whose long-match tails are
/// calls. With no call left on the match path, LLVM keeps more of the
/// loop's values in registers on aarch64: the hash multipliers and loop
/// bounds are no longer rebuilt or reloaded at every position. Same lengths,
/// so the same bytes.
///
/// `OPQ` (`RZSTD_LEAN=6`, with `TAGS` and `INL`) also passes the three hash
/// multipliers through `black_box` once per block. LLVM otherwise treats
/// them as constants and rebuilds two of them (six `mov`/`movk` on aarch64)
/// at every position rather than keep them in registers; as opaque values
/// they are held or reloaded (one `ldp`). Same products, so the same bytes.
#[inline(never)]
#[allow(unsafe_code)]
fn find_dfast_lean4_fresh<const TAGS: bool, const INL: bool, const OPQ: bool>(
    src: &[u8],
    block_start: usize,
    block_end: usize,
    window: usize,
    params: CompressionParameters,
    tables: &mut MatchTables,
    reps: [u32; 3],
) -> (Vec<Seq>, Vec<u8>) {
    let mls = params.min_match.max(3) as usize;
    let block_len = block_end - block_start;
    debug_assert!(block_start == 0 && tables.frame_start == 0 && block_len <= window);
    debug_assert!(!TAGS || block_end < 0x00FF_FFFF);
    let (mut seqs, mut lits, g) =
        match dfast_finder_prologue(src, block_start, block_end, block_len, mls, tables) {
            Ok(t) => t,
            Err(out) => return out,
        };
    let lp_w = if g.lp { LIT_PUSH_WIDTH } else { 0 };
    let hlog = tables.hash_log;
    let dtag_shift = 32u32.saturating_sub(hlog.min(32));
    let dlong_shift = 64u32.saturating_sub(hlog.min(32));
    let sk = 8.min(mls);
    let smask = if sk == 8 {
        u64::MAX
    } else {
        (1u64 << (8 * sk)) - 1
    };
    let lowest = block_start.saturating_sub(window).max(tables.frame_start);
    let ilimit = block_end.saturating_sub(8);
    let mut ip = block_start;
    let mut anchor = block_start;
    let mut rep1 = reps[0] as usize;
    let mut rep_hits = 0u64;
    let hs: &mut [u32] = &mut tables.hash;
    let hl: &mut [u32] = &mut tables.hash_long;
    // Both tables hold `1 << hash_log` slots and every hash below is shifted
    // down to `hash_log` bits (see `put_h`), so no access is out of range.
    debug_assert!(hs.len() == 1 << hlog && hl.len() == 1 << hlog);
    macro_rules! get {
        ($t:expr, $h:expr) => {{
            let h = $h;
            debug_assert!(h < $t.len());
            *unsafe { $t.get_unchecked(h) }
        }};
    }
    macro_rules! put {
        ($t:expr, $h:expr, $v:expr) => {{
            let h = $h;
            debug_assert!(h < $t.len());
            *unsafe { $t.get_unchecked_mut(h) } = $v;
        }};
    }
    // A slot's value for position `p` with tag `t`, and a slot read back as
    // (position + 1, tag matches).
    let slot = |p: usize, t: u8| -> u32 {
        if TAGS {
            (((p as u32) + 1) & 0x00FF_FFFF) | (u32::from(t) << 24)
        } else {
            (p as u32) + 1
        }
    };
    let unslot = |v: u32, t: u8| -> (usize, bool) {
        if TAGS {
            ((v & 0x00FF_FFFF) as usize, (v >> 24) as u8 == t)
        } else {
            (v as usize, true)
        }
    };
    // No window test (see above); checked in debug builds. `c` is the slot's
    // position + 1.
    let near = |ip: usize, c: usize| -> bool {
        debug_assert!(c <= lowest || ip + 1 - c <= window);
        true
    };
    let ld32 = |i: usize| -> u32 { load_u64le(src, i) as u32 };
    // `dfast_hash_pair`'s three hashes, from multipliers LLVM cannot fold
    // when `OPQ`. The `OPQ` branch restates its body, so debug builds check
    // that the two agree at every position.
    const LONG_PRIME: u64 = 0xCF1B_BCDC_B7A5_6463;
    let (p4, pt, pl) = if OPQ {
        core::hint::black_box((HASH4_PRIME, FAST_HASH_PRIME64, LONG_PRIME))
    } else {
        (HASH4_PRIME, FAST_HASH_PRIME64, LONG_PRIME)
    };
    let hp = |pos: usize| -> (usize, u8, usize) {
        if OPQ {
            let v = load_u64le(src, pos);
            let hv4 = (v as u32).wrapping_mul(p4);
            let tv = (v & smask).wrapping_mul(pt);
            debug_assert!(dlong_shift < 64);
            let h8 = (v.wrapping_mul(pl) >> dlong_shift) as usize;
            let r = ((hv4 >> dtag_shift) as usize, (tv >> 56) as u8, h8);
            debug_assert_eq!(r, dfast_hash_pair(src, pos, dtag_shift, smask, dlong_shift));
            r
        } else {
            dfast_hash_pair(src, pos, dtag_shift, smask, dlong_shift)
        }
    };
    // The common length of `src[m..]` and `src[at..]`, at most `block_end - at`.
    let cm = |m: usize, at: usize| -> usize {
        if INL {
            count_fwd(src, m, at, block_end)
        } else {
            count_match_fast(src, m, at, block_end)
        }
    };
    while ip <= ilimit {
        // Every load and test first, without branches; one branch on "any hit".
        let cur = load_u64le(src, ip);
        let (h4, g4, h8) = hp(ip);
        let (c4, t4) = unslot(get!(hs, h4), g4);
        let (c8, t8) = unslot(get!(hl, h8), g4);
        put!(hs, h4, slot(ip, g4));
        put!(hl, h8, slot(ip, g4));
        let at = ip + 1;
        let back = at.wrapping_sub(rep1);
        let rok = rep1.wrapping_sub(1) < at - lowest;
        let ra = if rok { back } else { lowest };
        let rhit = rok & (ld32(ra) == (cur >> 8) as u32);
        let m8 = c8.wrapping_sub(1);
        let ok8 = t8 & (c8 > lowest) & near(ip, c8);
        let m4 = c4.wrapping_sub(1);
        let ok4 = t4 & (c4 > lowest) & near(ip, c4);
        let (hit8, hit4) = if TAGS {
            if !(rhit | ok8 | ok4) {
                ip += 1 + ((ip - anchor) >> 8);
                continue;
            }
            (
                ok8 && load_u64le(src, m8) == cur,
                ok4 && (load_u64le(src, m4) ^ cur) & smask == 0,
            )
        } else {
            let a8 = if ok8 { m8 } else { lowest };
            let hit8 = ok8 & (load_u64le(src, a8) == cur);
            let a4 = if ok4 { m4 } else { lowest };
            let hit4 = ok4 & ((load_u64le(src, a4) ^ cur) & smask == 0);
            if !(rhit | hit8 | hit4) {
                ip += 1 + ((ip - anchor) >> 8);
                continue;
            }
            (hit8, hit4)
        };
        if rhit {
            let r = if INL {
                try_rep1_fwd(src, ip, rep1, lowest, block_end, ilimit)
            } else {
                try_rep1(src, ip, rep1, lowest, block_end, ilimit)
            };
            if let Some(ml) = r {
                rep_hits += 1;
                let mstart = ip + 1;
                push_literals(&mut lits, src, anchor, mstart, lp_w);
                seqs.push(Seq {
                    litlen: (mstart - anchor) as u32,
                    matchlen: ml as u32,
                    offset: rep1 as u32,
                });
                ip = mstart + ml;
                anchor = ip;
                continue;
            }
        }
        let (mut best_ip, mut best_m, mut best_ml) = (ip, 0usize, 0usize);
        if hit8 {
            best_m = m8;
            best_ml = 8 + cm(best_m + 8, ip + 8);
        } else if hit4 {
            best_m = m4;
            best_ml = sk + cm(best_m + sk, ip + sk);
            if ip < ilimit {
                let (_, g1, h8b) = hp(ip + 1);
                let (c8b, t8b) = unslot(get!(hl, h8b), g1);
                put!(hl, h8b, slot(ip + 1, g1));
                if t8b
                    && c8b > lowest
                    && near(ip + 1, c8b)
                    && load_u64le(src, c8b - 1) == load_u64le(src, ip + 1)
                {
                    let ml8 = 8 + cm(c8b - 1 + 8, ip + 1 + 8);
                    if ml8 > best_ml {
                        best_ip = ip + 1;
                        best_m = c8b - 1;
                        best_ml = ml8;
                    }
                }
            }
        }
        if best_ml >= mls {
            let found_ip = best_ip;
            while best_ip > anchor && best_m > lowest && src[best_ip - 1] == src[best_m - 1] {
                best_ip -= 1;
                best_m -= 1;
                best_ml += 1;
            }
            push_literals(&mut lits, src, anchor, best_ip, lp_w);
            seqs.push(Seq {
                litlen: (best_ip - anchor) as u32,
                matchlen: best_ml as u32,
                offset: (best_ip - best_m) as u32,
            });
            rep1 = best_ip - best_m;
            let end = best_ip + best_ml;
            // The shipped fill: short at found_ip + 2, long at ip + 2.
            let (sa, la) = (found_ip + 2, ip + 2);
            if sa <= ilimit {
                let (h, t, _) = hp(sa);
                put!(hs, h, slot(sa, t));
            }
            if la <= ilimit {
                let (_, t, h) = hp(la);
                put!(hl, h, slot(la, t));
            }
            ip = end;
            anchor = ip;
        } else {
            ip += 1 + ((ip - anchor) >> 8);
        }
    }
    dfast_finder_epilogue(
        tables, src, &seqs, &mut lits, anchor, block_end, rep_hits, 0, 0, false, 0, 0, 0, 0, 0, 0,
    );
    (seqs, lits)
}

/// EXPERIMENT (`RZSTD_LEAN=5` and 6): `count_match_fast` without the call: the
/// length of the common prefix of `src[m..]` and `src[ip..]`, at most
/// `limit - ip`, eight bytes at a time and then byte by byte. Same result.
#[inline(always)]
fn count_fwd(src: &[u8], m: usize, ip: usize, limit: usize) -> usize {
    debug_assert!(limit <= src.len() && m <= ip);
    let mut n = 0usize;
    while ip + n + 8 <= limit {
        let x = load_u64le(src, m + n) ^ load_u64le(src, ip + n);
        if x != 0 {
            return n + (x.trailing_zeros() as usize >> 3);
        }
        n += 8;
    }
    while ip + n < limit && src[m + n] == src[ip + n] {
        n += 1;
    }
    n
}

/// EXPERIMENT (`RZSTD_LEAN=5` and 6): `try_rep1` (and `rep1_len_w`) with
/// `count_fwd` for the tail. Same result.
#[inline(always)]
fn try_rep1_fwd(
    src: &[u8],
    ip: usize,
    rep1: usize,
    lowest: usize,
    block_end: usize,
    ilimit: usize,
) -> Option<usize> {
    let at = ip + 1;
    if rep1 == 0 || ip > ilimit || at < rep1 {
        return None;
    }
    let back = at - rep1;
    if back < lowest {
        return None;
    }
    // As in `try_rep1`: the caller's `ilimit` is `block_end - 8`, so the
    // width test is `at + 8 <= block_end`.
    debug_assert!(at + 4 <= block_end && back < at);
    debug_assert_eq!(ip < ilimit, at + 8 <= block_end);
    if ip < ilimit {
        let x = load_u64le(src, back) ^ load_u64le(src, at);
        if x as u32 != 0 {
            return None;
        }
        return Some(if x != 0 {
            (x.trailing_zeros() as usize) >> 3
        } else {
            8 + count_fwd(src, back + 8, at + 8, block_end)
        });
    }
    if crate::simd::load_u32_le(src, back) != crate::simd::load_u32_le(src, at) {
        return None;
    }
    Some(4 + count_fwd(src, back + 4, at + 4, block_end))
}

/// GATE 4/5 EXTENDED TO L3 -- the DEFAULT level's finder.
///
/// `find_fast` has been specialised since bricks 46/48/59 into
/// `find_fast_impl<PACKED, REP, HLOG, STEP, PIPE>`, 13 monomorphizations, so its
/// hash shift folds to an IMMEDIATE. `find_dfast` never got that treatment, and
/// it is the finder the shipping DEFAULT (L3/L4) runs: the shift amount was a
/// runtime value feeding TWO hashes on EVERY probe (4-byte + 8-byte), i.e. a
/// variable-count shift twice per position, plus a third in the post-match fill.
///
/// Nine levels were specialised (-7..-1, 1, 2); the one carrying most real
/// traffic was not.
///
/// Byte-identical by construction: `HLOG` takes the value the runtime variable
/// already held, so every hash index is unchanged.
pub(crate) fn find_dfast_impl<const HLOG: u32, const PACKED: bool>(
    src: &[u8],
    block_start: usize,
    block_end: usize,
    window: usize,
    params: CompressionParameters,
    tables: &mut MatchTables,
    reps: [u32; 3],
) -> (Vec<Seq>, Vec<u8>) {
    // W8: the ISA branch now lives once in `find_dfast`'s dispatch, which is
    // what lets the twin tree drop the HLOG axis. Baseline arm only.
    find_dfast_impl_inner::<HLOG, PACKED>(src, block_start, block_end, window, params, tables, reps)
}

/// The shipping per-block epilogue of `find_dfast_impl_inner`, factored out of
/// its five inlined HLOG copies. Runs once per block; `#[inline(never)]`.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
#[cfg_attr(
    all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.dfast_finder_epilogue"
)]
pub(crate) fn dfast_finder_epilogue(
    tables: &mut MatchTables,
    src: &[u8],
    seqs: &[Seq],
    lits: &mut Vec<u8>,
    anchor: usize,
    block_end: usize,
    rep_hits: u64,
    spec_used: u64,
    spec_made: u64,
    dpipe: bool,
    nl_probes: u64,
    nl_hits: u64,
    band_worse: u64,
    band_hits: u64,
    probes: u64,
    hits: u64,
) {
    const COUNT: bool = cfg!(feature = "profile");
    // Every statistic below feeds only the NEXT block's gates (and the
    // `profile` taps), so a one-shot frame's last block skips them all: the
    // match-length walk and the float updates, each division a library call on
    // a core without a hardware divider.
    if !tables.frame_ends || COUNT {
        tables.rep_yield = if seqs.is_empty() {
            1.0
        } else {
            (rep_hits as f32 / seqs.len() as f32).max(tables.rep_yield * rep_decay())
        };
        tables.rep_probe = if tables.rep_probe == 0 {
            REP_PROBE_PERIOD
        } else {
            tables.rep_probe - 1
        };
        // Optimistic when the probe never fired, so a quiet block cannot latch it
        // off permanently; otherwise the measured hit share, floored at half the
        // previous value so one bad block does not kill it outright.
        // GATE 8 signal: share of speculated loads that were actually CONSUMED. A
        // speculation is discarded whenever the position ends in a match or a rep
        // hit, so match-dense content pays for loads it never uses.
        // T2: these three are DIAGNOSTICS, and leaving them ungated kept `mm_total`
        // live across the whole search loop for no shipping purpose. The gate signal
        // below is computed from `spec_used`/`spec_made` directly, not from the
        // atomics, so gating the atomics costs no dispatch anything. The `nl_probes`
        // block immediately after this one was already gated exactly this way.
        //
        // The DFast hot loop is only 151 instructions but carries 27 stack reloads,
        // 23 of them loop-invariant across 12 slots -- it is short of registers, and
        // what it is spending them on is the gates' own telemetry.
        // Attribute only when the pipeline actually RAN: a block that speculated
        // nothing measures nothing, and scoring it 1.0 would make the gate
        // oscillate on/off every block. EWMA for the same reason Gate 6 needs one --
        // one cold or atypical block must not decide the whole frame.
        if dpipe && spec_made > 0 {
            let now = spec_used as f32 / spec_made as f32;
            tables.dfast_spec_yield = 0.75 * tables.dfast_spec_yield + 0.25 * now;
        }
        // Periodic re-probe, so a block that scores low cannot latch the gate shut
        // for the rest of the frame. This epilogue always runs (the only early
        // return is the empty-block case), unlike `find_fast`'s, where putting the
        // tick in the tail is exactly what latched Gate 6.
        tables.dfast_probe = if tables.dfast_probe == 0 {
            DFAST_PROBE_PERIOD
        } else {
            tables.dfast_probe - 1
        };
        // The mean-ml EWMA below is the SHIPPING consumer of this sum; the atomic
        // publishes are gate-harness diagnostics (`take_dfast_match_stats`,
        // `take_dfast_rep_blocks`) and shipped as EIGHT lock-prefixed RMWs plus a
        // SECOND O(nseq) walk per block. Sum once, publish under `profile` only.
        // (A frame's last block skips the sum with the rest, above.)
        let mb: u64 = seqs.iter().map(|q| q.matchlen as u64).sum();
        {
            let now = if seqs.is_empty() {
                0.0
            } else {
                mb as f32 / seqs.len() as f32
            };
            tables.dfast_mean_ml = if tables.dfast_mean_ml == 0.0 && now == 0.0 {
                0.0
            } else {
                0.75 * tables.dfast_mean_ml + 0.25 * now
            };
        }
        if band_hits > 0 {
            let now = band_worse as f32 / band_hits as f32;
            tables.nl_off_worse = if tables.nl_band_meas == 0 {
                now
            } else {
                0.75 * tables.nl_off_worse + 0.25 * now
            };
            tables.nl_band_meas = tables.nl_band_meas.saturating_add(1);
        }
        tables.nl_band_probe = if tables.nl_band_probe == 0 {
            NL_BAND_PERIOD
        } else {
            tables.nl_band_probe - 1
        };
        tables.next_long_yield = if nl_probes == 0 {
            1.0
        } else {
            (nl_hits as f32 / nl_probes as f32).max(tables.next_long_yield * 0.5)
        };
    }
    push_lits_range(lits, src, anchor, block_end);
    // GATE 13 @ L3 FOLLOW-UP: `find_dfast` READ `last_nseq` to size its `seqs`
    // reservation but never WROTE it -- only `find_fast` did, and L3 never calls
    // `find_fast`. So the field sat at its initial 0 for the whole frame and the
    // guess collapsed to the `+ 64` floor, while DFast emits 5,685-13,763
    // sequences per block: the reservation was ~100x short and `seqs` still grew
    // by realloc (1,648 growths across the corpus).
    //
    // A capacity hint cannot affect output, so this is byte-identical.
    tables.last_nseq = seqs.len();
    note_finder_work(COUNT, probes, hits, seqs, lits);
}

/// The per-block gate decisions of `find_dfast_impl_inner`, resolved ONCE in
/// `dfast_finder_prologue` instead of once per HLOG monomorphisation.
pub(crate) struct DfastGates {
    lp: bool,
    good_ml: usize,
    good_ml2: usize,
    nl_on: bool,
    dstep: usize,
    dpipe: bool,
    lt_on: bool,
}

/// Scratch acquisition + the too-short-block exit of `find_dfast_impl_inner`,
/// factored out of its five HLOG copies. Runs once per block.
#[inline(never)]
#[allow(clippy::type_complexity)]
#[cfg_attr(
    all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.dfast_finder_prologue"
)]
pub(crate) fn dfast_finder_prologue(
    src: &[u8],
    block_start: usize,
    block_end: usize,
    block_len: usize,
    mls: usize,
    tables: &mut MatchTables,
) -> Result<(Vec<Seq>, Vec<u8>, DfastGates), (Vec<Seq>, Vec<u8>)> {
    let good_ml = nl_cut_for(tables);
    let good_ml2 = dfast_good_ml2();
    let lp = if litpush_hoist_enabled() {
        dfast_litpush_enabled()
    } else {
        lit_push_enabled()
    };
    let nl_on = next_long_enabled() && tables.next_long_yield >= next_long_min();
    let ml = tables.dfast_mean_ml;
    let dstep = if dfast_step_forced() != 0 {
        dfast_step_forced()
    } else if ml == 0.0 || ml >= dfast_ml_min() {
        2
    } else {
        1
    };
    // The pipeline runs on the PACKED body only. On the tag-array body (frames
    // of 16 MiB and over, and streaming) its speculation carries the
    // hand-forward the packed body dropped (V3) and costs more than the
    // overlap returns. Measured 2026-10-08, byte-identical (issue order
    // only): executed whole-program instructions samba / mozilla / nci L3
    // 0.988 / 0.978 / 0.994, L4 0.988 / 0.980 / 0.994; clock (encab, ABBA,
    // pinned, floor of thread CPU cycles; two sessions) mozilla L3 0.972 and
    // 0.965, L4 0.951; samba L3 0.993 and 0.980, L4 0.971; nci L3 0.963 and
    // 0.994, L4 0.977, against controls on the untouched packed body of
    // 0.968..1.025. Turning it off on the PACKED body too was neutral there
    // (dickens 1.007, x-ray 1.006, xml 1.006 at L3), so that body keeps it.
    //
    // Nor on small tables: the look-ahead hides cache misses, and up to 2^14
    // entries both tables sit in the L2 cache. Without it L3 took 2-3% fewer
    // cycles on messages of 256 B to 16 KiB (2026-12-25, two runs, arms taking
    // turns in one process). Issue order only, so the output is the same.
    let dpipe = dfast_pipe_enabled()
        && tables.pack_tags
        && tables.hash_log > 14
        && (tables.dfast_probe == 0 || tables.dfast_spec_yield >= dfast_spec_min());
    let lt_on = long_tag_enabled() && (tables.pack_tags || !tables.ltags.is_empty());
    let gates = DfastGates {
        lp,
        good_ml,
        good_ml2,
        nl_on,
        dstep,
        dpipe,
        lt_on,
    };
    let seq_guess = (tables.last_nseq + tables.last_nseq / 4 + 64).min(block_len / mls + 16);
    // GATE 6 family: DFast reserved its buffers but still built them fresh every
    // block. `find_fast_impl` takes them from the frame; this never did, so the
    // reservation was paid per block instead of once. Same scratch, same
    // hand-back in `encode_block`.
    let keep = finder_scratch_enabled();
    let mut seqs = if keep {
        let mut v = core::mem::take(&mut tables.seq_scratch);
        v.clear();
        v
    } else {
        Vec::new()
    };
    if lp && seqs.capacity() < seq_guess {
        crate::copies::add(
            crate::copies::C_SCRATCH_REALLOC,
            seq_guess * core::mem::size_of::<Seq>(),
        );
        seqs = Vec::with_capacity(seq_guess);
    }
    let mut lits = if keep {
        let mut v = core::mem::take(&mut tables.lit_scratch);
        v.clear();
        v
    } else {
        Vec::new()
    };
    if lp && lits.capacity() < block_len + LIT_PUSH_WIDTH_MAX {
        crate::copies::add(
            crate::copies::C_SCRATCH_REALLOC,
            block_len + LIT_PUSH_WIDTH_MAX,
        );
        lits = Vec::with_capacity(block_len + LIT_PUSH_WIDTH_MAX);
    }
    let ilimit = block_end.saturating_sub(8);
    if block_start >= ilimit {
        crate::copies::add(crate::copies::C_LIT_PUSH, block_end - block_start);
        lits.extend_from_slice(&src[block_start..block_end]);
        return Err((seqs, lits));
    }
    // BRICK 70: repcode-1 search in DFast.
    //
    // C checks `offset_1` at every position in `_doubleFast` exactly as it does
    // in `_fast`; we had it ONLY in `find_fast`, so L3 -- the SHIPPING DEFAULT --
    // had no repcode search at all. That is the whole of the 4.3x versions-16m
    // hole at L2-L4 (L1/L2 collapse to 0.07x/0.62x with it on, L3/L4 do not move).
    //
    // Dispatched on the same measured yield as brick 67, so content without a
    // constant stride does not pay for a search that cannot hit.
    // P0/gg-matchfind: work counter -- see `chain_find_best`.
    Ok((seqs, lits, gates))
}

/// PHASE 2 PRIZE PROBE -- the second repcode, measured before it is built.
/// Profile only; it reads the emitted sequences and the source, and changes
/// nothing.
///
/// C's fast and dfast loops, right after storing a match, test
/// `read32(ip) == read32(ip - offset_2)` in a loop and emit zero-literal
/// repcode matches, swapping the two offsets each time. docs/plans/m7-anatomy
/// 8.6 found `rep2` matched by none of this crate's finders and asked for the
/// prize first. This counts it: after EVERY sequence a Fast or DFast block
/// emits, with the exact two-deep offset history the entropy stage will
/// derive (`offset_value_for`'s rule: a zero-literal match or a new offset
/// pushes the old first offset down), would C's test fire at the position the
/// scan resumes at, and how many bytes would the match cover?
///
/// `[0]` sequences seen, `[1]` tests that fire, `[2]` bytes those matches
/// cover, `[3]`/`[4]` further matches and bytes when C's loop is followed
/// (swap, re-test), `[5]`/`[6]` fires our own parse ALREADY takes -- the next
/// sequence it emits is a zero-literal match at that same offset -- and the
/// bytes of overlap. `[1] - [5]` is the new opportunity.
#[cfg(feature = "profile")]
pub static REP2_PRIZE: [crate::census64::AtomicU64; 8] =
    [const { crate::census64::AtomicU64::new(0) }; 8];

/// Read and clear the PHASE 2 prize probe. See `REP2_PRIZE`.
#[cfg(feature = "profile")]
pub fn take_rep2_prize() -> [u64; 8] {
    let mut o = [0u64; 8];
    for (i, c) in REP2_PRIZE.iter().enumerate() {
        o[i] = c.swap(0, core::sync::atomic::Ordering::Relaxed);
    }
    o
}

/// One block's side of `REP2_PRIZE`: block-local accumulators, never an atomic
/// per sequence.
#[cfg(feature = "profile")]
pub(crate) struct Rep2Probe {
    off1: usize,
    off2: usize,
    pend_off: usize,
    pend_n: usize,
    acc: [u64; 8],
}

#[cfg(feature = "profile")]
impl Rep2Probe {
    pub(crate) fn new(reps: [u32; 3]) -> Self {
        Self {
            off1: reps[0] as usize,
            off2: reps[1] as usize,
            pend_off: 0,
            pend_n: 0,
            acc: [0; 8],
        }
    }

    /// Call after every sequence the finder pushes, with the position the scan
    /// resumes at.
    pub(crate) fn after(
        &mut self,
        seqs: &[Seq],
        src: &[u8],
        ip: usize,
        lowest: usize,
        ilimit: usize,
        block_end: usize,
    ) {
        let Some(q) = seqs.last() else { return };
        let o = q.offset as usize;
        // Did our own parse take the opportunity the last call predicted?
        if self.pend_off != 0 {
            if q.litlen == 0 && o == self.pend_off {
                self.acc[5] += 1;
                self.acc[6] += self.pend_n.min(q.matchlen as usize) as u64;
            }
            self.pend_off = 0;
        }
        // The two-deep history after `q`: reps[0] is always the offset just
        // used; the old reps[0] becomes reps[1] unless `q` was repcode 1 (same
        // offset WITH literals).
        if o != self.off1 || q.litlen == 0 {
            self.off2 = self.off1;
        }
        self.off1 = o;
        self.acc[0] += 1;
        let (mut a, mut b, mut p) = (self.off1, self.off2, ip);
        let mut first = true;
        while p <= ilimit
            && b != 0
            && p >= lowest + b
            && load_u32le(src, p) == load_u32le(src, p - b)
        {
            let n = 4 + count_match(src, p - b + 4, p + 4, block_end);
            if first {
                self.acc[1] += 1;
                self.acc[2] += n as u64;
                self.pend_off = b;
                self.pend_n = n;
                first = false;
            } else {
                self.acc[3] += 1;
                self.acc[4] += n as u64;
            }
            core::mem::swap(&mut a, &mut b);
            p += n;
        }
    }

    /// Publish this block's counts.
    pub(crate) fn flush(&mut self) {
        for (i, v) in self.acc.iter_mut().enumerate() {
            REP2_PRIZE[i].fetch_add(*v, core::sync::atomic::Ordering::Relaxed);
            *v = 0;
        }
    }
}

/// `MatchTables::get_h_tag` for a PACKED frame, in the table's own encoding:
/// the tag-filtered short slot as `pos + 1`, or 0 for "no candidate". Same
/// load, same filter, same answer -- `get_h_tag(..)` is `None` exactly when
/// this is 0 and `Some(this - 1)` otherwise.
///
/// No emptiness test is needed: an empty slot is the all-zero word, whose low
/// 24 bits are already the "none" value, and a written slot's low 24 bits are
/// `pos + 1 >= 1` (`pack_tags` requires the frame to fit 24 bits).
#[inline(always)]
#[allow(unsafe_code)]
pub(crate) fn dfast_short_slot_packed(tables: &MatchTables, h: usize, tag: u8) -> u32 {
    debug_assert!(tables.pack_tags);
    debug_assert!(h < tables.hash.len());
    // SAFETY: `h` is this table's own hash index (the shift bounds it).
    let v = *unsafe { tables.hash.get_unchecked(h) };
    if (v >> 24) as u8 != tag {
        return 0;
    }
    v & 0x00FF_FFFF
}

/// `MatchTables::get_hl_tag` for a PACKED frame, in the table's own encoding.
/// See `dfast_short_slot_packed`; `on` gates the compare only, as there.
#[inline(always)]
#[allow(unsafe_code)]
pub(crate) fn dfast_long_slot_packed(tables: &MatchTables, h: usize, tag: u8, on: bool) -> u32 {
    debug_assert!(tables.pack_tags);
    debug_assert!(h < tables.hash_long.len());
    // SAFETY: `h` is this table's own hash index (the shift bounds it).
    let v = *unsafe { tables.hash_long.get_unchecked(h) };
    if on && (v >> 24) as u8 != tag {
        return 0;
    }
    v & 0x00FF_FFFF
}

/// The dfast STRIDE fill (`RZSTD_DFAST_FILL_S`), outlined -- see the call site
/// in `find_dfast_impl_inner` for why it left the loop. Body is the former
/// inline loop verbatim: `put_h_tag`/`put_hl_tag` inlined, same representation.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
#[cfg_attr(
    all(feature = "esp32-iram", target_arch = "xtensa", target_os = "none"),
    allow(unsafe_code),
    link_section = ".rwtext.rusty_zstd.dfast_stride_fill"
)]
pub(crate) fn dfast_stride_fill(
    tables: &mut MatchTables,
    src: &[u8],
    from: usize,
    stop: usize,
    dfs: usize,
    hash_shift: u32,
    dlong_shift: u32,
    smask: u64,
    flags: (bool, bool, bool),
) {
    let (packed, stag_live, ltag_live) = flags;
    let mut p = from;
    if p >= stop {
        return;
    }
    let hp = tables.hash.as_mut_ptr();
    let hlp = tables.hash_long.as_mut_ptr();
    let tp = tables.tags.as_mut_ptr();
    let ltp = tables.ltags.as_mut_ptr();
    while p < stop {
        let (h, g) = hash4_tag_mls(src, p, hash_shift, smask);
        let h8 = hash8_shift(src, p, dlong_shift);
        debug_assert!(h < tables.hash.len() && h8 < tables.hash_long.len());
        // SAFETY: `h` and `h8` are the hash shifts' own outputs, bounded by the
        // table lengths exactly as the accessors assert; the bases are those
        // tables', taken once above and not resized inside the loop.
        #[allow(unsafe_code)]
        unsafe {
            let v = (p as u32) + 1;
            if packed {
                let w = (v & 0x00FF_FFFF) | (u32::from(g) << 24);
                *hp.add(h) = w;
                *hlp.add(h8) = w;
            } else {
                if stag_live {
                    *tp.add(h) = g;
                }
                *hp.add(h) = v;
                if ltag_live {
                    *ltp.add(h8) = g;
                }
                *hlp.add(h8) = v;
            }
        }
        #[cfg(feature = "profile")]
        DF_FILL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        p += dfs;
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
pub(crate) fn find_dfast_impl_inner<const HLOG: u32, const PACKED: bool>(
    src: &[u8],
    block_start: usize,
    block_end: usize,
    window: usize,
    params: CompressionParameters,
    tables: &mut MatchTables,
    reps: [u32; 3],
) -> (Vec<Seq>, Vec<u8>) {
    // Counted only under `profile`: one atomic per block is small, but it is
    // the same class the pair tail shipped until 959e0ae, and it has no
    // shipping consumer -- `take_dfast_calls` feeds gate harnesses only.
    #[cfg(feature = "profile")]
    if HLOG != 0 {
        DFAST_SPEC_CALLS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    // HLOG == 0 is the RUNTIME arm, served by THIS body rather than a separate
    // one. There used to be a hand-written `find_dfast_runtime` here; because it
    // was a second copy of the algorithm it silently DRIFTED -- Gate 6 added
    // `_search_next_long` to the specialised body only, so `dfast_spec` stopped
    // being a codegen A/B and became an A/B between two different algorithms
    // (15/18 corpora moved, versions-16m by 24.71%). Serving both from one body
    // makes byte-identity structural instead of a claim that has to be re-checked
    // every time the algorithm changes.
    let hlog = if HLOG == 0 { tables.hash_log } else { HLOG };
    #[cfg(feature = "profile")]
    if HLOG == 0 {
        DFAST_RUNTIME_CALLS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    // Read ONCE per block -- see the -37% an env lookup inside the DP loop cost
    // at L19, and the 60% the depth gate's four per-call reads cost at L19/L22.
    // GATE 14 @ L3 DISPATCH: raised while the offset trade is paying, held at 8
    // when it is not. See `nl_cut_for`.
    // Block-local band accumulators -- never atomics in the loop.
    let mut band_hits = 0u64;
    let mut band_worse = 0u64;
    let mls = params.min_match.max(3) as usize;
    // GATE 13 @ L3: reserve both outputs, as `find_fast` has since brick 38.
    // Sized from what the PREVIOUS block actually produced, so sparse-match
    // content does not over-reserve.
    // The hoist escape hatch is resolved HERE, once per block. It used to sit
    // inside `push_literals`' guard as an atomic load on EVERY call -- 1.97M
    // times at L3 and 15.7M at L1 -- selecting between two operands that are
    // IDENTICAL for `find_fast` (its `arm` is already `lit_push_enabled()`).
    // Brick 77 hoisted the env read out of that guard and left an atomic in its
    // place; this finishes the job.
    let block_len = block_end - block_start;
    // Scratch + the too-short-block exit, shared across the five HLOG copies
    // (the `fast_finder_prologue` treatment, dfast's variant: `lp` gates the
    // reservations here where fast's `reserve` does).
    // The knob reads (`good_ml`, `good_ml2`, the litpush arm) fold into the
    // prologue call too: four atomic loads and their branches were stamped
    // per HLOG copy for values decided once per block.
    // ALL seven per-block knob atomics arrive from the prologue now (see
    // `DfastGates`): each was an `Ordering::Relaxed` load plus its branch,
    // stamped into every HLOG copy to decide something that changes once per
    // block. None of them can move across the prologue -- it takes only the
    // two scratch Vecs and touches no signal any of these read.
    let (mut seqs, mut lits, g) =
        match dfast_finder_prologue(src, block_start, block_end, block_len, mls, tables) {
            Ok(t) => t,
            Err(out) => return out,
        };
    let DfastGates {
        lp,
        good_ml,
        good_ml2,
        nl_on,
        dstep,
        dpipe,
        lt_on,
    } = g;
    let mut anchor = block_start;
    let ilimit = block_end.saturating_sub(8);
    const COUNT: bool = cfg!(feature = "profile");
    let mut probes = 0u64;
    let mut hits = 0u64;
    // GATE 2 @ L3 -- shut IMMEDIATELY on a dry block and re-probe on a schedule,
    // instead of decaying 0.5 per block. The decay was written when the DFast
    // threshold was 0.0 and could never fire; with the gate live at 0.005 it
    // costs an 8-block warm-up in which every position is probed for nothing.
    //
    // Decay 0.0 alone would save that (12.5% of the remaining probe work) but is
    // the one-way LATCH from Gate 6: with the search off, `rep_hits` stays 0, so
    // `rep_yield` stays 0 and the gate can never reopen. The re-probe is what
    // makes an immediate shut safe.
    let use_rep = rep_search_on(tables.rep_yield, params.strategy) || tables.rep_probe == 0;
    let mut rep1 = reps[0] as usize;
    // EXPERIMENT (`RZSTD_MAIN_R2=1`): the second repeat offset at each match
    // end, as in the lean loop.
    let r2_on = main_r2();
    let mut rep2 = reps[1] as usize;
    #[cfg(feature = "profile")]
    let mut r2 = Rep2Probe::new(reps);
    let mut rep_hits = 0u64;
    // W5: hoisted for the back-extension loop -- see its use.
    let fstart_c = tables.frame_start;
    let lowest_rep = block_start.saturating_sub(window).max(fstart_c);
    // W1/W2/W3: three PER-BLOCK values the loop recomputed per CANDIDATE.
    // `mlx` is a min/max over `mls` (four sites); `frame_start` was a struct
    // load through `&mut MatchTables`, which LLVM must re-prove after every
    // table write in between (six sites); and `lowest` is literally
    // `lowest_rep`'s expression, recomputed at two more.
    let frame_start_c = tables.frame_start;
    let mlx_c = 8.min(mls).max(4);
    // Block-hoisted, like every other arm here: an atomic load per MATCH is
    // exactly the cost this finder cannot afford (see section 7 of m7-anatomy).
    let bext_c = dfast_bext_enabled();
    // W19: `lowest_c` was an unread alias of `lowest_rep`.
    // W4: the literal-copy width, re-selected from a per-block flag on every
    // emitted match.
    let lp_w = if lp { LIT_PUSH_WIDTH } else { 0 };
    // GATE 6 @ L3 DISPATCH: run C's next-long probe only while it is EARNING.
    // `accel_shift_for(DFast)` is the constant 8 unless the RZSTD_ACCEL bench
    // pin is set; the pin stays available under `profile` (same treatment as
    // `find_fast_impl`'s loop, and `find_dfast` is dispatched for
    // Strategy::DFast only).
    let accel = if cfg!(feature = "profile") {
        accel_shift_for(params.strategy)
    } else {
        8
    };
    #[cfg(feature = "profile")]
    let mut mm_total = 0u64;
    let mut nl_probes = 0u64;
    let mut nl_hits = 0u64;
    // GATE 2 @ L3: repcode match bytes, for the same length-ratio signal that
    // dispatches Gate 2 at L1.
    let mut d_rep_bytes = 0u64;
    let mut ip = block_start;
    // Speculated (short hash, long hash, short slot, long slot) for the NEXT
    // position, produced by the previous iteration -- see GATE 8 below.
    // GATE 8 @ L3 DISPATCH -- decided DETERMINISTICALLY, on a work count.
    //
    // The pipeline changes issue ORDER, not work, so it is byte-identical and
    // cannot be priced by probe counts -- and at L3 the timing instrument's own
    // NULL ARM reads +-3.71% worst / +0.49% mean, which is larger than the whole
    // effect. Every per-corpus stopwatch verdict here was noise, and two runs
    // disagreed on the SIGN for versions (+6.89% then -8.48%) and ooffice
    // (-2.42% then +3.75%).
    //
    // The speculation ledger prices it exactly instead. A speculated load that
    // is CONSUMED replaces one the next iteration would have issued anyway --
    // pure latency overlap at zero added work. A speculated load that is
    // DISCARDED (the position ended in a match or a rep hit, so `ip` jumped past
    // it) is added work, full stop. So `spec_made - spec_used` is an exact count
    // of wasted loads, and the yield is the deterministic dispatch variable.
    //
    // Measured yields split the corpora nearly two to one:
    //   incomp 100.0%  text 98.2%  sao 91.9%  mozilla 87.7%  ooffice 83.7%
    //   ... against nci 32.3%  reymont 23.6%  dickens 38.6%  webster 41.4%
    // GATE 9 @ L3 -- the gate is DEAD here (step0 in {1,2,4} moves 0/18 sizes at
    // L3 against 16/18 at L1): DFast's advance was the literal `1`, so the
    // density knob had no caller. Read ONCE per block, never per position --
    // see the -37% that an env lookup inside the DP loop cost at L19.
    // GATE 9 @ L3 DISPATCH. Step 2 halves the hash work; measured across all 18
    // it is -9.56% time for +1.58% size, but the size cost is entirely content
    // dependent -- x-ray +12.67% and ooffice +6.09% against jsonlog -0.93% and
    // osdb -2.04%, which get SMALLER and faster. A sign flip, so it is routed.
    //
    // Mean match length is the axis, and it follows from the mechanism rather
    // than from fitting: skipping odd positions shifts a LONG match by one byte
    // (negligible), loses a SHORT match entirely, and loses nothing at all where
    // there are no matches.
    //   ml == 0   zeros, incomp-32m        step2 size 0.00%
    //   ml <  8   x-ray 5.05, sao 6.28     +12.67%, +3.26%
    //   ml >= 14  osdb .. text-32m         -2.04% .. +1.36%
    // W8: `spec_used` used to be incremented on EVERY position that consumed
    // a speculation -- a memory read-modify-write per position, visible as
    // `incq <slot>` in the emitted loop, feeding only the ratio
    // `spec_used / spec_made`. Every speculation issued is either CONSUMED,
    // DROPPED (the position ended in a match or a rep hit, which clears the
    // carry) or still live at block end, so counting the far rarer drops
    // gives the same ratio exactly:
    //     spec_used = spec_made - spec_dropped - (carried.live at exit)
    let (mut spec_made, mut spec_dropped) = (0u64, 0u64);
    // T1: the speculation now carries the short tag beside the short index.
    // W6: the carried speculation was
    // `Option<(usize, u8, usize, Option<usize>, Option<usize>)>` -- an outer
    // discriminant, two 8-byte hash indices and TWO nested `Option<usize>`
    // (16 bytes each), about 56 bytes that the loop head wrote to the stack
    // on every position (six spills per iteration in the emitted spec copy).
    //
    // Hash indices are `< 1 << hlog <= 2^24` and the candidates are carried in
    // the TABLE's OWN encoding -- `pos + 1`, with 0 meaning "no candidate",
    // exactly what the slots hold -- so nothing is lost, including position 0,
    // which the decoded `Option` form could not have expressed either. The
    // outer `Option` becomes the `live` flag. 56 bytes -> 20.
    #[derive(Clone, Copy)]
    struct Carried {
        h4: u32,
        h8: u32,
        v4: u32,
        v8: u32,
        g4: u8,
        live: bool,
    }
    let mut carried = Carried {
        h4: 0,
        h8: 0,
        v4: 0,
        v8: 0,
        g4: 0,
        live: false,
    };
    // Decode a carried slot value back to the `Option<usize>` the match logic
    // expects: identical to `get_h_tag`/`get_hl_tag`'s own tail.
    #[inline(always)]
    fn dec(v: u32) -> Option<usize> {
        if v == 0 {
            None
        } else {
            Some((v as usize) - 1)
        }
    }
    #[inline(always)]
    fn enc(m: Option<usize>) -> u32 {
        match m {
            Some(p) => (p as u32) + 1,
            None => 0,
        }
    }
    // Read ONCE per block. `hash4_tag`'s index is `(v * HASH4_PRIME) >> shift`,
    // which is exactly what `hash4` computes, so the tagged path indexes the
    // same slots as `hash_mls(src, ip, 4, hlog)` did.
    // BRICK 21: `PACKED` is this body's representation (see `find_dfast`).
    debug_assert_eq!(tables.pack_tags, PACKED);
    let dtag_on = PACKED || !tables.tags.is_empty();
    let dtag_shift = 32u32.saturating_sub(hlog.min(32));
    // 1a: the long-table tag filter. Packed frames only (the representation
    // needs the 24-bit position proof); the arm gates the compare.
    //
    // REFUTED (2026-08-21): an mls-width tag ("1a-strong" -- index and tag
    // from ONE u64 load, tag masked to the mlx bytes acceptance verifies).
    // Built in full and measured on the consume-site ledger with clean
    // counters: unfiltered 31,874,138 wasted loads/board; the shipped 4-byte
    // tag leaves 126,529 (0.40%); the mls-width tag leaves 124,718 (0.39%).
    // BOTH sit at the 8-bit collision floor (1/256 = 0.39%), because the
    // unfiltered waste is almost entirely FIRST-FOUR-BYTES-DIFFER bucket
    // collisions of the 8-byte hash -- the byte-5-differs class the wider
    // tag targets barely exists. It bought 1,811 loads/board for one AND and
    // one MUL per position in the hot loop.
    //
    // EPILOGUE (same day): the refutation stands for DEDICATED long-side
    // arithmetic -- but the SHORT table's consume census then found ITS
    // byte-5 class is 8.45M loads/board, the short tag went mls-width
    // (`hash4_tag_mls`), and since the long tag reuses the short tag it
    // became mls-width for free, landing the long boards on the exact 0.39%
    // floor anyway. Refuted work, delivered as a side effect at zero
    // marginal cost.
    //
    // Instrument lesson that found this (the "32M" false lead): the residual
    // statics ran during the arm-OFF pass too -- read counters out between
    // arms or the baseline contaminates the treatment 4:1.
    // W1: `pack_tags` is a per-FRAME constant that every tag accessor was
    // re-reading from the struct -- the asm showed offset 523 loaded and
    // tested ELEVEN times per position in one dfast twin. `find_fast_impl`
    // has hoisted it since ffanat (`let pack = tables.pack_tags`); the whole
    // dfast path, both fill helpers and the priming pass never did.
    let packed = PACKED;
    let stag_live = !tables.tags.is_empty();
    let ltag_live = !tables.ltags.is_empty();
    // The mls-width short tag's byte mask (min(mls, 8) bytes).
    let sk = 8.min(mls);
    let smask = if sk == 8 {
        u64::MAX
    } else {
        (1u64 << (8 * sk)) - 1
    };
    // Loop-invariant arm reads, hoisted from the MATCH path to once per block.
    let fill_anchor_c = dfast_fill_anchor_c();
    let fill_stride = dfast_fill_stride();
    let fill_ends = dfast_fill_ends();
    // Six `&mut MatchTables` field reads per match, hoisted to one each per
    // block. See `fill_dfast_after_match`.
    let fill_packed = PACKED;
    let fill_stag_live = !tables.tags.is_empty();
    let fill_ltag_live = !tables.ltags.is_empty();
    // W40: the LONG hash shift, once per block. See `dfast_hash_pair`.
    let dlong_shift = 64u32.saturating_sub(hlog.min(32));
    // REFUTED (2026-08-20): the Fast loop's mem::take table surgery, applied
    // here -- take hash/hash_long/tags into locals, slice-based slot twins,
    // slice-signature fill helpers. Byte-identical (dfid L1-L4 exact) but
    // strictly MORE work on every deterministic axis: family 8,656 -> 8,862
    // instrs, rbp-relative operands 2,001 -> 2,305, ALL memory operands
    // 3,309 -> 3,559. The mechanism is not Fast's: LLVM already keeps ONE
    // register on `tables` and folds the field offsets into addressing modes,
    // so the struct costs no per-access reload here, while THREE taken Vec
    // triples plus their restores add three competing base pointers to a loop
    // whose live set (spec tuple, two tables, rep, nl, band counters) is
    // already past sixteen GPRs. Fast won because it took TWO vecs into a
    // smaller live set. Do not redo without first shrinking the live set.
    //
    // REFUTED AGAIN (2026-10-08), with the live set shrunk -- the treatment
    // that cut Fast's pair route 20% (`fast_pair_scan`). Executed
    // instructions are callgrind, whole file; clock is encab, 4 rounds ABBA
    // of whole processes on one pinned core, floor of thread CPU cycles.
    //   * A dedicated scan: the four tables as slices, one copy per pipeline
    //     arm (`dpipe` a const), the after-match fill inline, packed slots
    //     decoded with one xor. Executed L3: dickens -1.2%, samba -5.3%,
    //     x-ray -6.9%, mozilla -6.0%, nci -5.6%, xml 0. Clock L3 new/old:
    //     dickens 1.016, samba 1.006, x-ray 0.975, mozilla 1.001, nci 1.023,
    //     xml 1.064 (L4 xml 1.085). Fewer instructions, no faster: this loop
    //     is load-latency bound, and the order the loads issue in matters
    //     more than the count. Reverted.
    //   * On top of it, carrying the next-long probe's key of `ip + 1` into
    //     the next position (pipeline off; C's loop hands `hl1` on this way):
    //     match-find executed +1.8..+5.6% against the scan without it -- the
    //     carried key lives in stack slots.
    //   * The scan copies as separate symbols: dickens -3.0%, x-ray +6.0%.
    //   * The HLOG axis back, `hash_log` 17 and 18 as consts (W11 refuted its
    //     removal on STATIC counts): match-find executed +1.1..+4.2% on all six
    //     corpora at L3 and L4. Immediates did not buy back the registers.
    macro_rules! main_rep2_run {
        () => {
            while r2_on && ip <= ilimit && rep2 != 0 && ip >= lowest_rep + rep2 {
                let back = ip - rep2;
                if load_u64le(src, back) as u32 != load_u64le(src, ip) as u32 {
                    break;
                }
                let ml = 4 + count_match_fast(src, back + 4, ip + 4, block_end);
                let (h, g) = hash4_tag_mls(src, ip, dtag_shift, smask);
                tables.put_h_tag(h, ip, g, fill_packed, fill_stag_live);
                let gl = if fill_packed || fill_ltag_live { g } else { 0 };
                tables.put_hl_tag(
                    hash8_shift(src, ip, dlong_shift),
                    ip,
                    gl,
                    fill_packed,
                    fill_ltag_live,
                );
                seqs.push(Seq {
                    litlen: 0,
                    matchlen: ml as u32,
                    offset: rep2 as u32,
                });
                core::mem::swap(&mut rep1, &mut rep2);
                ip += ml;
                anchor = ip;
            }
        };
    }
    while ip <= ilimit {
        #[cfg(feature = "profile")]
        if COUNT {
            mm_total += 1;
        }
        if use_rep {
            if let Some(ml) = try_rep1(src, ip, rep1, lowest_rep, block_end, ilimit) {
                rep_hits += 1;
                // W5: profile-only -- its one reader is a `#[cfg(profile)]`
                // publish, and the shipping build already says
                // `let _ = d_rep_bytes`. A u64 add per rep HIT for nothing.
                if COUNT {
                    d_rep_bytes += ml as u64;
                }
                let mstart = ip + 1;
                push_literals(&mut lits, src, anchor, mstart, lp_w);
                seqs.push(Seq {
                    litlen: (mstart - anchor) as u32,
                    matchlen: ml as u32,
                    offset: rep1 as u32,
                });
                ip = mstart + ml;
                anchor = ip;
                main_rep2_run!();
                #[cfg(feature = "profile")]
                r2.after(&seqs, src, ip, lowest_rep, ilimit, block_end);
                // W8: see `spec_dropped`.
                spec_dropped += u64::from(carried.live);
                carried.live = false;
                continue;
            }
        }
        // GATE 8 @ L3 -- 2-WAY SOFTWARE PIPELINE FOR DFast.
        //
        // Gate 8 was DEAD at L3: `pipe_enabled()` is consumed only by
        // `find_fast`, and L3 runs `find_dfast` (measured: 0 find_fast calls,
        // 1027 find_dfast calls). The gate had no caller because the capability
        // did not exist here. This builds it.
        //
        // DFast is a BETTER pipelining candidate than `find_fast`: it issues TWO
        // independent table loads per position (short `hash` + long `hash_long`)
        // and consumes neither until after the match logic, so both miss
        // latencies serialise behind that logic instead of overlapping with it.
        //
        // The speculation is carried inside ONE loop body rather than duplicated
        // into a second pipelined loop. A second body is exactly how
        // `find_dfast_runtime` drifted until Gate 6 silently broke Gate 4's
        // byte-identity: an issue-order change must not be able to become an
        // algorithm change.
        // V3 (2026-10-04): in the PACKED body the two candidates stay in the
        // TABLE's encoding (`pos + 1`, 0 for none) from the slot load to the
        // match test: `c4`/`c8` here, straight into the carry, straight back
        // out. The `Option<usize>` form made each candidate a flag AND a value
        // -- the filter built the flag with `setcc`, the carry re-encoded the
        // pair to `pos + 1`, and the next position decoded it again.
        //
        // The tag-array body keeps the `Option` flow it had (`o4`/`o8`), on the
        // count: with the raw form its registers re-rolled and samba L3
        // executed 423.8M -> 443.0M match-find instructions. `PACKED` is this
        // body's const, so each body carries only its own arm.
        let (h4, g4, h8, c4, c8, o4, o8) = if carried.live {
            carried.live = false;
            if PACKED {
                (
                    carried.h4 as usize,
                    carried.g4,
                    carried.h8 as usize,
                    carried.v4,
                    carried.v8,
                    None,
                    None,
                )
            } else {
                (
                    carried.h4 as usize,
                    carried.g4,
                    carried.h8 as usize,
                    0,
                    0,
                    dec(carried.v4),
                    dec(carried.v8),
                )
            }
        } else if PACKED {
            let (a, ga, b) = dfast_hash_pair(src, ip, dtag_shift, smask, dlong_shift);
            let c = dfast_short_slot_packed(tables, a, ga);
            #[cfg(feature = "profile")]
            if COUNT && dtag_on && tables.raw_fast(a) != 0 {
                use core::sync::atomic::Ordering::Relaxed;
                TAG_REJECT_TOTAL.fetch_add(1, Relaxed);
                if c == 0 {
                    let mr = (tables.raw_fast(a) as usize) - 1;
                    if match_ok(src, mr, ip, window, block_start, mlx_c, frame_start_c)
                        && count_match(src, mr, ip, block_end) >= mls
                    {
                        TAG_FALSE_REJECT.fetch_add(1, Relaxed);
                    }
                }
            }
            let d = dfast_long_slot_packed(tables, b, ga, lt_on);
            #[cfg(feature = "profile")]
            if COUNT && lt_on {
                use core::sync::atomic::Ordering::Relaxed;
                let raw = tables.raw_hl(b);
                if raw != 0 {
                    LTAG_NONEMPTY.fetch_add(1, Relaxed);
                    if d == 0 {
                        LTAG_REJECT.fetch_add(1, Relaxed);
                        let mr = (raw as usize) - 1;
                        if match_ok(src, mr, ip, window, block_start, mlx_c, frame_start_c)
                            && count_match(src, mr, ip, block_end) >= mls
                        {
                            LTAG_FALSE.fetch_add(1, Relaxed);
                        }
                    }
                }
            }
            (a, ga, b, c, d, None, None)
        } else {
            {
                let (a, ga, b) = dfast_hash_pair(src, ip, dtag_shift, smask, dlong_shift);
                let m = tables.get_h_tag(a, ga, dtag_on, packed);
                // T1 ledger: a rejection is a candidate load AVOIDED. Counted
                // only under `profile`, so the shipping loop is untouched.
                // SECTION 15 INSTRUMENT FIX. `TAG_FALSE_REJECT` is documented
                // as "tag rejections that `fast_probe` would have ACCEPTED",
                // but it only ever tested `m.is_none()` -- i.e. it counted
                // EVERY rejection of a non-empty slot and called it false.
                // Read that way it says 59% of short-table rejections are
                // lost matches; verified against the BYTES, as the long-table
                // audit ten lines below always did, it says something else
                // entirely. A counter whose name asserts more than its code
                // checks is worse than no counter.
                #[cfg(feature = "profile")]
                if COUNT && dtag_on && tables.raw_fast(a) != 0 {
                    use core::sync::atomic::Ordering::Relaxed;
                    TAG_REJECT_TOTAL.fetch_add(1, Relaxed);
                    if m.is_none() {
                        let mr = (tables.raw_fast(a) as usize) - 1;
                        if match_ok(src, mr, ip, window, block_start, mlx_c, frame_start_c)
                            && count_match(src, mr, ip, block_end) >= mls
                        {
                            TAG_FALSE_REJECT.fetch_add(1, Relaxed);
                        }
                    }
                }
                let ml8 = tables.get_hl_tag(b, ga, lt_on, packed);
                // 1a ledger, THREE counters so the long table never inherits
                // the short counters' split personality (see the tag audit):
                // nonempty / rejected / FALSE (provably lost -- must be 0).
                #[cfg(feature = "profile")]
                if COUNT && lt_on {
                    use core::sync::atomic::Ordering::Relaxed;
                    let raw = tables.raw_hl(b);
                    if raw != 0 {
                        LTAG_NONEMPTY.fetch_add(1, Relaxed);
                        if ml8.is_none() {
                            LTAG_REJECT.fetch_add(1, Relaxed);
                            let mr = (raw as usize) - 1;
                            if match_ok(src, mr, ip, window, block_start, mlx_c, frame_start_c)
                                && count_match(src, mr, ip, block_end) >= mls
                            {
                                LTAG_FALSE.fetch_add(1, Relaxed);
                            }
                        }
                    }
                }
                (a, ga, b, 0, 0, m, ml8)
            }
        };
        let (m4, m8) = if PACKED { (dec(c4), dec(c8)) } else { (o4, o8) };
        tables.put_h_tag(h4, ip, g4, packed, stag_live);
        tables.put_hl_tag(h8, ip, g4, packed, ltag_live);
        // Issue the NEXT position's two loads NOW, so they are in flight while
        // this position's match logic runs. The miss-advance does not depend on
        // the match result, so `nip` is knowable here; a match or a rep hit
        // simply discards the speculation.
        //
        // BYTE-IDENTICAL: both stores above have already happened, exactly as
        // they had before the next iteration's loads in the original order, and
        // an aliasing slot is forwarded by hand -- `put_h` writes `ip+1`, so
        // `get_h` on that slot would return `Some(ip)`. The two tables are
        // distinct, so `h4` can only alias `h4` and `h8` only `h8`.
        // V1 (2026-10-04): the next-long probe below asks the long table for
        // `ip + 1`. When the speculation just issued is FOR `ip + 1` (step 1
        // inside the first 256 literals -- the dickens/mozilla/x-ray shape)
        // it has already hashed that position, loaded that slot and applied
        // the same tag filter, and nothing writes either table in between.
        // `nl_spec` says the carried long candidate IS the probe's answer, so
        // the probe does not hash, load and filter the same slot a second time.
        //
        // PACKED body only, on the count: the tag-array body (frames >= 16 MiB
        // and streaming) re-rolled its registers under the same edit and
        // executed MORE -- samba L3 423.8M -> 437.7M match-find instructions
        // (callgrind, +3.3%) against dickens -3.2%, x-ray -5.2%, xml -1.5% on
        // the packed body. `PACKED &&` folds the flag away there, so that body
        // is the one it was.
        let mut nl_spec = false;
        if dpipe {
            let nip = ip + dstep + ((ip - anchor) >> accel);
            if nip <= ilimit {
                let (a, ga, b) = dfast_hash_pair(src, nip, dtag_shift, smask, dlong_shift);
                let (va, vb) = if PACKED {
                    // V3: NO hand-forward. The two stores above precede these
                    // loads in program order, so a speculation landing on a
                    // slot this position just wrote reads `(ip + 1) | g4 << 24`
                    // and the filter compares `ga` with that top byte -- which
                    // is exactly what the forward computed by hand, at two
                    // compares per position to decide whether to compute it.
                    (
                        dfast_short_slot_packed(tables, a, ga),
                        dfast_long_slot_packed(tables, b, ga, lt_on),
                    )
                } else {
                    // The hand-forward has to respect the filter: `put_h_tag` just
                    // wrote `g4` at slot `h4`, so a speculation landing on that slot
                    // sees `ip` only when its own tag matches what is now stored.
                    let va = if a == h4 {
                        if !dtag_on || ga == g4 {
                            Some(ip)
                        } else {
                            None
                        }
                    } else {
                        tables.get_h_tag(a, ga, dtag_on, packed)
                    };
                    // The long hand-forward mirrors `get_hl_tag`: the store
                    // above wrote tag `g4` at `h8`, so a speculation landing on
                    // that slot sees `ip` only when its own short tag matches.
                    let vb = if b == h8 {
                        if !lt_on || ga == g4 {
                            Some(ip)
                        } else {
                            None
                        }
                    } else {
                        tables.get_hl_tag(b, ga, lt_on, packed)
                    };
                    (enc(va), enc(vb))
                };
                spec_made += 1;
                carried = Carried {
                    h4: a as u32,
                    h8: b as u32,
                    v4: va,
                    v8: vb,
                    g4: ga,
                    live: true,
                };
                nl_spec = PACKED && nip == ip + 1;
            }
        }

        let mut best_m = 0usize;
        let mut best_ml = 0usize;
        if let Some(m8) = m8 {
            if COUNT {
                probes += 1;
            }
            let mlx = mlx_c;
            if match_ok(src, m8, ip, window, block_start, mlx, frame_start_c) {
                // Count past match_ok's verified prefix (fast_probe_wide rule).
                let ml = mlx + count_match_fast(src, m8 + mlx, ip + mlx, block_end);
                if ml >= mls {
                    best_m = m8;
                    best_ml = ml;
                }
            }
            // 1a residual census: a survivor that fails acceptance is waste
            // the 4-byte tag could not see. SPLIT by failure class, because
            // the costs differ completely: a window/bounds fail is pure ALU
            // (match_ok tests them FIRST, no memory touched), while a bytes
            // fail paid the random src[m] load the filter exists to prevent.
            // Only the bytes class is a stronger tag's budget. The guard
            // below mirrors match_ok's cheap tests -- COUNT-only, drift risk
            // accepted for an instrument.
            #[cfg(feature = "profile")]
            if COUNT {
                use core::sync::atomic::Ordering::Relaxed;
                if best_ml == 0 {
                    let mlx = mlx_c;
                    let lowest = lowest_rep;
                    let cheap = m8 >= ip
                        || ip - m8 > window
                        || m8 < lowest
                        || ip + mlx > src.len()
                        || m8 + mlx > src.len();
                    if cheap {
                        LTAG_SURV_WFAIL.fetch_add(1, Relaxed);
                    } else {
                        LTAG_SURV_FAIL.fetch_add(1, Relaxed);
                    }
                } else {
                    LTAG_SURV_ACC.fetch_add(1, Relaxed);
                }
            }
        }
        // GATE 6 EXTENDED TO DFast -- C's `_search_next_long`.
        //
        // Gate 6's pair search at `ip+1` lives in `find_fast` only, so it is
        // dead at L3 where `find_dfast` runs. But C's doubleFast has an ip+1
        // probe we lack: when the LONG hash misses and only the short one hit,
        // it checks `hashLong` at `ip+1` BEFORE settling for the short match and
        // prefers that long match if it lands.
        //
        // Without it `find_dfast` commits to a 4-byte-hash match whenever the
        // 8-byte hash misses at exactly `ip`, even when a long match starts one
        // byte later -- the same "capability present in one finder, absent in
        // its neighbour" shape as the repcode and back-extension defects.
        let mut best_ip = ip;
        if best_ml < good_ml && nl_on && ip < ilimit {
            nl_probes += 1;
            // V1: the speculation's own filtered load when it was for `ip + 1`
            // (see `nl_pre`); otherwise the probe's own hash, tag and load.
            // Same slot, same tag, same filter, no store in between -- the
            // hand-forward arm included, which mirrors `get_hl_tag` on the
            // slot `put_hl_tag` just wrote.
            let m8b_slot = if nl_spec {
                dec(carried.v8)
            } else {
                // W42: resolved shift, like W40 one branch away.
                let h8b = hash8_shift(src, ip + 1, dlong_shift);
                // The only long consumer without a free tag: `ip + 1` never
                // computed a short hash. One mul+xor on a path already gated by
                // `best_ml < good_ml && nl_on`.
                let g8b = if lt_on {
                    hash4_tag_mls(src, ip + 1, dtag_shift, smask).1
                } else {
                    0
                };
                if PACKED {
                    dec(dfast_long_slot_packed(tables, h8b, g8b, lt_on))
                } else {
                    tables.get_hl_tag(h8b, g8b, lt_on, packed)
                }
            };
            if let Some(m8b) = m8b_slot {
                if COUNT {
                    probes += 1;
                }
                let mlx = mlx_c;
                if match_ok(src, m8b, ip + 1, window, block_start, mlx, frame_start_c) {
                    // Count past match_ok's verified prefix (fast_probe_wide rule).
                    let ml = mlx + count_match_fast(src, m8b + mlx, ip + 1 + mlx, block_end);
                    if ml >= mls && ml > best_ml {
                        // GATE 14 signal, measured only in the band the raise
                        // opens. Two adds on a path that fires a few thousand
                        // times per block -- not per position.
                        if best_ml >= 8 {
                            band_hits += 1;
                            if ip + 1 - m8b > ip - best_m {
                                band_worse += 1;
                            }
                        }
                        // GATE 14 study: the probe COMMITS at `ip + 1`, spending
                        // a literal. What it buys is `ml - best_ml` bytes, so
                        // that gain -- not the raw hit rate -- is what the cut
                        // actually stresses.
                        #[cfg(feature = "profile")]
                        {
                            use core::sync::atomic::Ordering::Relaxed;
                            NL_GAIN_G.fetch_add((ml - best_ml) as u64, Relaxed);
                            // The RAISED BAND only: hits that a cut above 8
                            // newly enables. Measuring the gain over ALL hits
                            // mixes in the baseline band and washes the signal
                            // out -- which is why the first attempt read flat.
                            if best_ml >= 8 {
                                NL_BAND_HITS.fetch_add(1, Relaxed);
                                NL_BAND_GAIN.fetch_add((ml - best_ml) as u64, Relaxed);
                                NL_BAND_OLD.fetch_add(best_ml as u64, Relaxed);
                                // The probe does not only lengthen the match --
                                // it takes a DIFFERENT one, at a different
                                // OFFSET. Offset bits are what the gain has to
                                // pay for, so record both offsets.
                                let off_new = (ip + 1 - m8b) as u64;
                                let off_old = (ip - best_m) as u64;
                                NL_OFF_NEW.fetch_add(off_new, Relaxed);
                                NL_OFF_OLD.fetch_add(off_old, Relaxed);
                                if off_new > off_old {
                                    NL_OFF_WORSE.fetch_add(1, Relaxed);
                                }
                            }
                        }
                        best_m = m8b;
                        best_ml = ml;
                        best_ip = ip + 1;
                        nl_hits += 1;
                    }
                }
            }
        }
        if best_ml < good_ml2 && best_ip == ip {
            if let Some(m4) = m4 {
                if COUNT {
                    probes += 1;
                }
                let mut _acc = false;
                if match_ok(src, m4, ip, window, block_start, mls, frame_start_c) {
                    // Count past match_ok's verified prefix (fast_probe_wide rule).
                    let ml = mls + count_match_fast(src, m4 + mls, ip + mls, block_end);
                    _acc = ml >= mls;
                    if ml >= mls && ml > best_ml {
                        best_m = m4;
                        best_ml = ml;
                    }
                }
                // SHORT-table consume-site census, the mirror of the long
                // table's (which found 60.8M invisible wasted loads across
                // two boards). Survivors here share only FOUR guaranteed
                // bytes against an mls of 5+, so the byte-5 class that
                // barely existed for the long table is structurally real
                // here. Classes: window/bounds fail (ALU only), bytes fail
                // (paid the random src[m] load), produced a valid match.
                #[cfg(feature = "profile")]
                if COUNT {
                    use core::sync::atomic::Ordering::Relaxed;
                    if _acc {
                        STAG_SURV_ACC.fetch_add(1, Relaxed);
                    } else {
                        let lowest = lowest_rep;
                        let cheap = m4 >= ip
                            || ip - m4 > window
                            || m4 < lowest
                            || ip + mls > src.len()
                            || m4 + mls > src.len();
                        if cheap {
                            STAG_SURV_WFAIL.fetch_add(1, Relaxed);
                        } else {
                            STAG_SURV_FAIL.fetch_add(1, Relaxed);
                        }
                    }
                }
            }
        }
        if best_ml >= mls {
            // BACK-EXTENSION PROBE (profile only, no behaviour change). Mirrors
            // `emit_fast_seq_body`'s walk exactly -- same guards, same
            // `back_eq` -- so the number it reports is the number applying it
            // would recover. See `take_dfast_bext`.
            #[cfg(feature = "profile")]
            {
                use core::sync::atomic::Ordering::Relaxed;
                let (mut bi, mut bm, mut got) = (best_ip, best_m, 0u64);
                while bi > anchor && bm > frame_start_c && back_eq(src, bi, bm) {
                    bi -= 1;
                    bm -= 1;
                    got += 1;
                }
                DFAST_BEXT_SEQS.fetch_add(1, Relaxed);
                if got > 0 {
                    DFAST_BEXT_BYTES.fetch_add(got, Relaxed);
                    DFAST_BEXT_MATCHES.fetch_add(1, Relaxed);
                }
            }
            // BACK-EXTENSION. Mirrors `emit_fast_seq_body`'s walk: same guards,
            // same `back_eq`. `best_ip` and `best_m` fall together so the OFFSET
            // is unchanged, and `best_ip + best_ml` is unchanged -- only the
            // literal/match split moves, which is the whole point.
            //
            // `found_ip` is the PRE-extension position and the fills below use
            // it, exactly as L1's emitter passes `found_ip` to
            // `fill_fast_after_match` rather than the walked-back `ip`. Filling
            // from the extended position would change which slots the table
            // holds, which is a different change with a different verdict.
            let found_ip = best_ip;
            if bext_c {
                while best_ip > anchor && best_m > frame_start_c && back_eq(src, best_ip, best_m) {
                    best_ip -= 1;
                    best_m -= 1;
                    best_ml += 1;
                }
            }
            // commit at `best_ip`, which is `ip+1` when the next-long probe won
            push_literals(&mut lits, src, anchor, best_ip, lp_w);
            seqs.push(Seq {
                litlen: (best_ip - anchor) as u32,
                matchlen: best_ml as u32,
                offset: (best_ip - best_m) as u32,
            });
            let off = best_ip - best_m;
            if off != rep1 {
                rep2 = rep1;
                rep1 = off;
            }
            if COUNT {
                hits += 1;
            }
            let end = best_ip + best_ml;
            // DFast never sets `packed` (it is gated on Strategy::Fast).
            // GATE 12 @ L3: `ip` here is the PRE-probe position; when the
            // next-long probe won, `best_ip == ip + 1` and the two tables index
            // different positions for one match. See `dfast_fill_anchor_c`.
            let long_anchor = if fill_anchor_c { found_ip } else { ip };
            // FUSED: one walk over both tables. See `fill_dfast_after_match`.
            fill_dfast_after_match(
                tables,
                src,
                found_ip,
                long_anchor,
                end,
                fill_ends,
                smask,
                dtag_shift,
                dlong_shift,
                ilimit,
                fill_packed,
                fill_stag_live,
                fill_ltag_live,
            );
            // GATE 12 @ L3: the density knob DFast never had. Off by default.
            let dfs = fill_stride;
            if dfs != 0 {
                // BRICK 7: OUTLINED. This stride fill is OFF by default (`dfast_fill_stride`
                // resolves to 0), so the loop never ran in production -- yet it sat inline
                // in the L3 per-position loop holding four table bases, two shifts, the
                // mask and three flags LIVE across the hottest code in the crate. The
                // census read that loop at 865 instructions with 201 stack reloads per
                // position, the two table bases alone reloaded 12x and 10x. Moving the
                // loop into its own frame is pressure relief for the caller; the loop's
                // own cost is unchanged and only ever paid when the knob is on.
                dfast_stride_fill(
                    tables,
                    src,
                    best_ip + 2 + dfs,
                    end.saturating_sub(2).min(ilimit + 1),
                    dfs,
                    dtag_shift,
                    dlong_shift,
                    smask,
                    (packed, stag_live, ltag_live),
                );
            }
            ip = end;
            anchor = ip;
            main_rep2_run!();
            #[cfg(feature = "profile")]
            r2.after(&seqs, src, ip, lowest_rep, ilimit, block_end);
            // The two fills rewrite many entries, so anything speculated before
            // them is stale.
            spec_dropped += u64::from(carried.live);
            carried.live = false;
        } else {
            ip += dstep + ((ip - anchor) >> accel);
        }
    }
    // THE SHIPPING EPILOGUE IS ONE NON-GENERIC CALL, stamped once instead of
    // once per HLOG copy (five in this symbol) -- the `fast_finder_epilogue`
    // treatment. The `#[cfg(profile)]` census flushes stay here: they are
    // cfg'd out of shipping builds and reference profile-only locals.
    let spec_used = spec_made
        .saturating_sub(spec_dropped)
        .saturating_sub(u64::from(carried.live));
    #[cfg(feature = "profile")]
    r2.flush();
    #[cfg(feature = "profile")]
    {
        use core::sync::atomic::Ordering::Relaxed;
        MM_TOTAL.fetch_add(mm_total, Relaxed);
        DFAST_SPEC_MADE.fetch_add(spec_made, Relaxed);
        DFAST_SPEC_USED.fetch_add(spec_used, Relaxed);
    }
    #[cfg(feature = "profile")]
    {
        use core::sync::atomic::Ordering::Relaxed;
        let mb: u64 = seqs.iter().map(|q| q.matchlen as u64).sum();
        DFAST_MATCH_BYTES.fetch_add(mb, Relaxed);
        DFAST_SEQS.fetch_add(seqs.len() as u64, Relaxed);
        DFAST_BLOCK_BYTES.fetch_add((block_end - block_start) as u64, Relaxed);
        DFAST_REP_BYTES.fetch_add(d_rep_bytes, Relaxed);
        DFAST_REP_HITS.fetch_add(rep_hits, Relaxed);
        DFAST_BLOCKS.fetch_add(1, Relaxed);
        if use_rep {
            DFAST_REP_BLOCKS.fetch_add(1, Relaxed);
            DFAST_REP_POS.fetch_add((block_end - block_start) as u64, Relaxed);
        }
    }
    #[cfg(not(feature = "profile"))]
    let _ = d_rep_bytes;
    // EWMA so one atypical block cannot flip the route -- the Gate 6 lesson.
    #[cfg(feature = "profile")]
    {
        use core::sync::atomic::Ordering::Relaxed;
        NL_PROBES_G.fetch_add(nl_probes, Relaxed);
        NL_HITS_G.fetch_add(nl_hits, Relaxed);
    }
    // GATE 14 @ L3: feed this block's measured offset trade to the next block.
    // Attribute ONLY when the band actually fired -- a block that measured
    // nothing must not move the EWMA, which is what would latch the gate.
    dfast_finder_epilogue(
        tables, src, &seqs, &mut lits, anchor, block_end, rep_hits, spec_used, spec_made, dpipe,
        nl_probes, nl_hits, band_worse, band_hits, probes, hits,
    );
    (seqs, lits)
}

/// GATE 9: DFast probe density. C's `_doubleFast` probes every position; 2 halves
/// the hash work at some ratio cost. Swept via `RZSTD_DFAST_STEP`.
/// Mean match length at or above which DFast may probe every OTHER position.
pub(crate) fn dfast_ml_min() -> f32 {
    #[cfg(feature = "profile")]
    ENVHIT[5].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    #[cfg(feature = "std")]
    {
        // Was a raw env::var per block; cached like `dfast_spec_min`.
        use core::sync::atomic::Ordering;
        let c = DFAST_ML_MIN_CACHE.load(Ordering::Relaxed);
        if c != u32::MAX {
            return f32::from_bits(c);
        }
        let v: f32 = crate::env_knob_parse("RZSTD_DFAST_ML").unwrap_or(14.0);
        DFAST_ML_MIN_CACHE.store(v.to_bits(), Ordering::Relaxed);
        v
    }
    #[cfg(not(feature = "std"))]
    14.0
}
#[cfg(feature = "std")]
pub(crate) static DFAST_ML_MIN_CACHE: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(u32::MAX);

/// The shipped `dfast_step_forced`: 0, the dispatch. Both builds return it
/// when the knob is not read; `no_std` returned 1, a fixed density, and wrote
/// different bytes at levels 3 and 4 (tests/no_std_output.rs).
const DFAST_STEP_SHIPPED: usize = 0;

/// Non-zero forces a fixed density (measurement arm); 0 = dispatch.
pub(crate) fn dfast_step_forced() -> usize {
    #[cfg(feature = "std")]
    {
        use core::sync::atomic::Ordering;
        // OFFSET SENTINEL. This stored the value RAW and treated 0 as "not
        // cached" -- but 0 is also the value an UNSET knob resolves to, which is
        // the shipping default. So the cache never took, and every call re-read
        // the environment: a `std::env::var` allocation and an OS lookup once
        // per block, forever, to answer a question fixed for the life of the
        // process. Storing `v + 1` makes 0 mean "unread" and nothing else.
        let c = DFAST_STEP_ARM.load(Ordering::Relaxed);
        if c != 0 {
            return (c - 1) as usize;
        }
        let v: usize = crate::env_knob_parse("RZSTD_DFAST_STEP")
            .filter(|v| *v >= 1)
            .unwrap_or(DFAST_STEP_SHIPPED);
        DFAST_STEP_ARM.store(v as u32 + 1, Ordering::Relaxed);
        v
    }
    #[cfg(not(feature = "std"))]
    DFAST_STEP_SHIPPED
}

pub static DFAST_MATCH_BYTES: crate::census64::AtomicU64 = crate::census64::AtomicU64::new(0);
pub static DFAST_SEQS: crate::census64::AtomicU64 = crate::census64::AtomicU64::new(0);
pub static DFAST_BLOCK_BYTES: crate::census64::AtomicU64 = crate::census64::AtomicU64::new(0);

pub static DFAST_BLOCKS: crate::census64::AtomicU64 = crate::census64::AtomicU64::new(0);
pub static DFAST_REP_BLOCKS: crate::census64::AtomicU64 = crate::census64::AtomicU64::new(0);
/// Positions over which `try_rep1` is live -- the work a rep dispatch removes.
pub static DFAST_REP_POS: crate::census64::AtomicU64 = crate::census64::AtomicU64::new(0);

/// `(blocks, rep_blocks, rep_positions)`
pub fn take_dfast_rep_blocks() -> (u64, u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    (
        DFAST_BLOCKS.swap(0, Relaxed),
        DFAST_REP_BLOCKS.swap(0, Relaxed),
        DFAST_REP_POS.swap(0, Relaxed),
    )
}

pub static DFAST_REP_BYTES: crate::census64::AtomicU64 = crate::census64::AtomicU64::new(0);
pub static DFAST_REP_HITS: crate::census64::AtomicU64 = crate::census64::AtomicU64::new(0);

/// `(match_bytes, seqs, block_bytes, rep_bytes, rep_hits)` for DFast.
pub fn take_dfast_match_stats() -> (u64, u64, u64, u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    (
        DFAST_MATCH_BYTES.swap(0, Relaxed),
        DFAST_SEQS.swap(0, Relaxed),
        DFAST_BLOCK_BYTES.swap(0, Relaxed),
        DFAST_REP_BYTES.swap(0, Relaxed),
        DFAST_REP_HITS.swap(0, Relaxed),
    )
}

pub(crate) static DFAST_STEP_ARM: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// Set the DFast probe density in-process.
pub fn set_dfast_step_arm(v: usize) {
    // `+ 1` to match the reader's offset sentinel: 0 means "never read",
    // so a stored value must be biased the same way or it reads back one low.
    DFAST_STEP_ARM.store(v as u32 + 1, core::sync::atomic::Ordering::Relaxed);
}

/// Blocks between forced DFast-pipeline re-probes.
pub(crate) const DFAST_PROBE_PERIOD: u32 = 16;

/// Minimum share of speculated loads that must be CONSUMED for the DFast
/// pipeline to run. Below it the speculation is net added work.
/// MEASURED INERT (`dispatchaudit.rs`, every level INCLUDING L3/L4, its own
/// strategy). Unlike the two above this bar IS reached -- `dpipe` evaluates it
/// per block -- but `dfast_spec_yield` never falls to the 0.70 bar on the
/// board, so the guard is one-sided and the branch always goes the same way.
/// Same shape as `walk_rep_max`, whose signal also never approaches its bar,
/// and the opposite of `walk_first_max`, whose signal sits right on top of
/// its own. A bar is only a dispatch if its signal crosses it.
pub(crate) fn dfast_spec_min() -> f32 {
    #[cfg(feature = "std")]
    {
        use core::sync::atomic::Ordering;
        let c = DFAST_SPEC_MIN_ARM.load(Ordering::Relaxed);
        if c != u32::MAX {
            return f32::from_bits(c);
        }
        let v: f32 = crate::env_knob_parse("RZSTD_DFAST_SPECMIN").unwrap_or(0.70);
        DFAST_SPEC_MIN_ARM.store(v.to_bits(), Ordering::Relaxed);
        v
    }
    #[cfg(not(feature = "std"))]
    0.70
}

pub(crate) static DFAST_SPEC_MIN_ARM: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(u32::MAX);

/// Set the Gate 8 speculation-yield threshold in-process.
pub fn set_dfast_spec_min_arm(v: f32) {
    DFAST_SPEC_MIN_ARM.store(v.to_bits(), core::sync::atomic::Ordering::Relaxed);
}

pub(crate) static DFAST_PIPE_ARM: core::sync::atomic::AtomicU8 =
    core::sync::atomic::AtomicU8::new(0);

/// A/B the DFast 2-way software pipeline in-process -- both shapes, one binary,
/// so the comparison is immune to cross-binary drift.
pub static DFAST_SPEC_MADE: crate::census64::AtomicU64 = crate::census64::AtomicU64::new(0);
pub static DFAST_SPEC_USED: crate::census64::AtomicU64 = crate::census64::AtomicU64::new(0);

/// Read and clear `(speculations_made, speculations_consumed)`.
pub fn take_dfast_spec() -> (u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    (
        DFAST_SPEC_MADE.swap(0, Relaxed),
        DFAST_SPEC_USED.swap(0, Relaxed),
    )
}

pub fn set_dfast_pipe_arm(on: bool) {
    DFAST_PIPE_ARM.store(u8::from(on) + 1, core::sync::atomic::Ordering::Relaxed);
}

#[inline]
pub(crate) fn dfast_pipe_enabled() -> bool {
    DFAST_PIPE_ARM.load(core::sync::atomic::Ordering::Relaxed) != 1
}

pub(crate) fn note_finder_work(count: bool, probes: u64, hits: u64, seqs: &[Seq], lits: &[u8]) {
    let match_bytes: u64 = if count {
        seqs.iter().map(|s| u64::from(s.matchlen)).sum()
    } else {
        0
    };
    crate::prof::note_search(
        probes,
        hits,
        seqs.len() as u64,
        match_bytes,
        lits.len() as u64,
    );
}
