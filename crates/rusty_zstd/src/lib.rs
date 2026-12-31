//! Pure-Rust Zstandard (RFC 8878) codec.
//!
//! The crate README is the module documentation, so its examples are compiled
//! and run by `cargo test --doc` -- an install guide that cannot go stale.
#![doc = include_str!("../README.md")]
#![cfg_attr(not(feature = "std"), no_std)]
#![deny(unsafe_code)]
// ATTRIBUTE HIJACK GUARD. Deleting a function's `fn` line while leaving its
// attribute block, or inserting a new function between an existing block and
// its `fn`, silently re-parents those attributes onto the next item. This has
// happened twice here. Once it re-parented `#[target_feature(enable = "avx2")]`
// onto a twin dispatched on `has_bmi2()` alone -- a latent illegal-instruction
// bug on parts that ship BMI2 with AVX2 fused off, which no test on any host
// that runs the suite can observe. Once it stole `#[inline(always)]` from
// `encode::lz_insert_rowknown`. The duplicate-attribute case is the half the
// compiler can see, so it is denied rather than warned; `scripts/twinguard.py`
// covers the half it cannot (see that script's header).
#![deny(unused_attributes)]
// Under `no_std` the runtime ISA dispatch and every env knob compile out -- both
// need `std` -- which strands the caches, `*_on()` predicates and SIMD entry
// points they are the only callers of. They are live in every `std`
// configuration; see `env_knob` below.
#![cfg_attr(
    not(feature = "std"),
    allow(dead_code, unused_variables, unused_imports)
)]
// Without `bench-arms` the campaign setters and counters are not exported
// (issue #33), which strands their definitions and the statics only they
// touch. A `bench-arms` build exports every one of them, so it is the build
// that still reports genuinely dead code; CI checks it with `-D warnings`.
#![cfg_attr(not(feature = "bench-arms"), allow(dead_code, unused_imports))]

#[cfg(feature = "alloc")]
extern crate alloc;

// Linking `rusty_alloc_default` is what INSTALLS the allocator: that crate holds
// the `#[global_allocator]`, and Cargo links an rlib only when something in the
// build actually references it. Turning the feature on without this line
// compiles the dependency and links nothing -- the process quietly keeps the
// platform allocator, and the feature reads as working while doing nothing.
#[cfg(feature = "rusty-alloc")]
extern crate rusty_alloc_default;

// The supported floor is `no_std + alloc` (docs/plans/rusty-zstd-mission.md
// §3.6: "Core decode + one-shot encode: no_std + alloc"). Core-only is NOT a
// configuration this crate has ever built in -- every entry point returns or
// fills a `Vec`. Say so in one line instead of emitting 64 confusing errors
// about `Vec` and missing modules.
#[cfg(not(feature = "alloc"))]
compile_error!(
    "rusty_zstd requires the `alloc` feature (implied by `std`). \
     The minimum supported configuration is `--no-default-features --features alloc`."
);

/// `std::env::var` with the `bench-arms` feature, `Err(())` without it.
///
/// Every env knob in this crate is a BENCH ARM with a shipping default.
/// Until 0.4.1 they were read in every `std` build, so the environment of a
/// process using the library could change compressed output (an L19 frame
/// grew 85% under one knob) and lift the decoder's 8 MiB reserve cap on
/// hostile headers (issue #33). Now only builds that ask for the arms read
/// them. Routing every knob through this one shim keeps the call sites
/// unchanged and also covers `no_std + alloc`, which has no `std::env`.
#[cfg(all(feature = "alloc", feature = "std", feature = "bench-arms"))]
#[inline]
pub(crate) fn env_knob(name: &str) -> Result<alloc::string::String, ()> {
    // Every read is an OS lookup AND a `String` allocation, for a value fixed
    // for the life of the process. A knob read more than once per process has
    // a broken cache; this counter is how that is detected rather than
    // grepped for.
    #[cfg(feature = "profile")]
    ENV_READS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    std::env::var(name).map_err(|_| ())
}

/// Cold, outlined: read a knob and PARSE it (trimmed), or `None`.
///
/// Every knob reader used to spell this chain out at its own call site --
/// `env_knob(..).ok().and_then(|x| x.trim().parse().ok())` -- and LLVM
/// inlined it, so `std::env::var`, the `String` drop, `trim`'s
/// `is_whitespace` walk and `from_str` were laid out inside the encoder's
/// hottest functions: `find_lazy` carried FIVE `env::var` call sites and
/// THIRTEEN `__rust_dealloc` call sites for values fixed for the life of the
/// process. The hot path of a knob is one atomic load and a compare; this
/// is everything else, behind one call the hot path never takes.
#[cold]
#[inline(never)]
pub(crate) fn env_knob_parse<T: core::str::FromStr>(name: &str) -> Option<T> {
    env_knob(name).ok().and_then(|x| x.trim().parse().ok())
}

/// Cold, outlined: a boolean knob that is ON unless set to `"0"`.
#[cold]
#[inline(never)]
pub(crate) fn env_knob_not0(name: &str, default: bool) -> bool {
    match env_knob(name) {
        Ok(v) => v.trim() != "0",
        Err(()) => default,
    }
}

/// Cold, outlined: a boolean knob that is ON only when set to `"1"`.
#[cold]
#[inline(never)]
pub(crate) fn env_knob_is1(name: &str) -> bool {
    env_knob(name).map(|v| v.trim() == "1").unwrap_or(false)
}

/// Count of `env_knob` reads -- see the note there.
#[cfg(feature = "profile")]
pub static ENV_READS: crate::census64::AtomicU64 = crate::census64::AtomicU64::new(0);

/// Read and clear the env-read counter.
#[cfg(feature = "profile")]
pub fn take_env_reads() -> u64 {
    ENV_READS.swap(0, core::sync::atomic::Ordering::Relaxed)
}

/// Without `bench-arms` (or without `std`) every knob reads as unset, so
/// every call site takes its shipping default.
#[cfg(all(feature = "alloc", not(all(feature = "std", feature = "bench-arms"))))]
#[inline]
pub(crate) fn env_knob(_name: &str) -> Result<alloc::string::String, ()> {
    Err(())
}

mod bit;
mod block;
/// The census counters' 64-bit atomic, and the zero-sized stub it becomes
/// on a part without 64-bit atomics. See the module docs: a zero read there
/// means "not measurable on this target", never "measured zero".
pub mod census64;
mod compressed;
/// Copy census: how many times does the encoder move each input byte?
pub mod copies;
mod decode;
#[cfg(feature = "alloc")]
mod dict;
#[cfg(feature = "alloc")]
mod encode;
mod error;
mod frame;
mod fse;
#[cfg(feature = "alloc")]
mod grow;
#[cfg_attr(
    not(all(
        target_arch = "x86_64",
        target_pointer_width = "64",
        feature = "std",
        not(miri)
    )),
    path = "hufasm_none.rs"
)]
#[allow(unsafe_code)]
mod hufasm;
mod huffman;
#[cfg(all(feature = "alloc", feature = "std"))]
mod in_bench;
/// Kernel-reach census: does the shipping path actually call each kernel?
pub mod kreach;
#[cfg(feature = "alloc")]
mod ldm;
#[cfg(feature = "std")]
mod mt;
#[cfg(feature = "alloc")]
mod params;
#[cfg(feature = "alloc")]
mod prof;
#[cfg(feature = "profile")]
mod profclock;
mod reader;
mod rowfind;
#[cfg(feature = "alloc")]
mod scratch;
#[cfg(feature = "alloc")]
mod seekable;
// On AArch64, `std` keeps the loop to hosted targets: its loads and stores
// are unaligned, which a bare-metal target may forbid (`strict-align`, or
// the MMU off). Windows on Arm keeps the Rust loop: an alignment directive
// in it stops LLVM from writing the SEH unwind information there.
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
#[allow(unsafe_code)]
mod seqasm;
/// Runtime-dispatched AVX2/NEON kernels; callers stay safe. Scalar twins
/// remain the oracle and the fallback. Not the only `unsafe` in the crate:
/// `tools/unsafe_census.py` counts every site per module.
#[allow(unsafe_code)]
mod simd;
#[cfg(feature = "alloc")]
mod stream;
#[cfg(all(feature = "alloc", feature = "std"))]
mod train;
mod xxh64;
pub use xxh64::xxh64;

// ---------------------------------------------------------------------------
// Public API -- the codec surface. Everything below this block is the
// product; everything in the `#[doc(hidden)]` block at the bottom of this file
// is campaign instrumentation and is NOT part of the semver contract.
// ---------------------------------------------------------------------------

pub use decode::{content_size, decompress_with, find_frame_compressed_size, DecompressOptions};
pub use error::Error;
pub use frame::{
    get_frame_header, FrameHeader, FrameKind, BLOCKSIZE_MAX, DEFAULT_WINDOW_MAX, MAGIC,
    MAGIC_SKIPPABLE_MAX, MAGIC_SKIPPABLE_MIN,
};

#[cfg(feature = "alloc")]
pub use decode::{
    decompress, decompress_into, decompress_into_with, decompress_into_with_limit,
    decompress_using_dict, decompress_using_dict_with, decompress_using_prefix,
    decompress_using_prefix_with, decompress_with_limit, inspect_frames, ListedFrame,
};
#[cfg(feature = "alloc")]
pub use dict::{
    public_dict_id, Dictionary, DICT_ID_PUBLIC_MAX, DICT_ID_PUBLIC_MIN, MAGIC_DICTIONARY,
};
#[cfg(feature = "profile")]
pub use encode::take_fused;
#[cfg(feature = "profile")]
pub use encode::take_row_bucket;
#[cfg(feature = "alloc")]
pub use encode::{
    compress, compress_into_with, compress_using_dict, compress_using_dict_with,
    compress_using_prefix, compress_with, compress_with_advanced, compress_with_history,
    compress_with_params, AdvancedOptions, CompressOptions,
};
#[cfg(all(feature = "alloc", feature = "std"))]
pub use in_bench::{
    bench_roundtrip, bench_roundtrip_clocked, mbps, mbps_best, time_loops, InProcessBench,
    LoopTiming,
};
#[cfg(feature = "profile")]
pub use ldm::take_ldm_stats;
#[cfg(feature = "alloc")]
pub use ldm::{LdmParams, DEFAULT_LONG_WINDOW_LOG};
#[cfg(feature = "std")]
pub use mt::{
    compress_mt, default_nb_workers, default_overlap_log, overlap_size, resolve_job_size,
    JOB_SIZE_MIN, NB_WORKERS_MAX,
};
#[doc(hidden)]
#[cfg(feature = "bench-arms")]
#[allow(deprecated)]
pub use params::set_hash_tight_arm;
#[cfg(feature = "alloc")]
pub use params::{compression_params, CompressionParameters, Strategy};
#[cfg(feature = "profile")]
pub use rowfind::take_row_walk;
#[cfg(feature = "profile")]
pub use scratch::take_pool_census;
#[cfg(feature = "alloc")]
pub use seekable::{
    compress_seekable, compress_seekable_adv, decompress_frame_at, parse_seek_table, SeekEntry,
    SeekTable, DEFAULT_FRAME_SIZE, SEEKABLE_MAGIC, SEEKABLE_SKIPPABLE_MAGIC,
};
#[cfg(feature = "alloc")]
pub use stream::{
    compress_stream_in_size, compress_stream_out_size, decompress_stream_in_size,
    decompress_stream_out_size, Compressor, Decompressor, Flush, StreamStatus,
};
#[cfg(feature = "profile")]
pub use stream::{take_dec_compact, take_enc_slide};
#[cfg(all(feature = "alloc", feature = "std"))]
pub use train::{train, TrainAlgo, TrainOptions, DEFAULT_MAX_DICT};

/// Library version (semver of this crate, not the zstd format).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Minimum negative compression level (matches libzstd `ZSTD_minCLevel`).
pub const MIN_CLEVEL: i32 = -7;

/// Maximum compression level (matches libzstd `--ultra` 22).
pub const MAX_CLEVEL: i32 = 22;

/// Default compression level (matches libzstd `ZSTD_CLEVEL_DEFAULT`).
pub const DEFAULT_CLEVEL: i32 = 3;

/// Worst-case compressed size for a single-pass frame (libzstd `ZSTD_compressBound`).
///
/// Formula from the zstd source: `src + (src >> 8) + 64` when src < 256 KB extra
/// padding path is covered by the `+ 64`. Exact C formula is
/// `src + (src >> 8) + (src < 128 KiB ? extra : 0)` -- we use a conservative
/// bound that is never smaller than C's.
pub fn compress_bound(src_len: usize) -> usize {
    src_len
        .saturating_add(src_len >> 8)
        .saturating_add(64)
        .saturating_add(if src_len < 128 * 1024 { 32 } else { 0 })
}

// ---------------------------------------------------------------------------
// Campaign instrumentation -- `#[doc(hidden)]`, NOT public API.
//
// These are the A/B arms and counters the M7 speed campaign drives from
// `rusty_zstd-bench`. Every one has a shipping default and exists to be flipped
// inside a measurement harness. They are hidden from the rendered docs and
// carry NO semver promise: they may be renamed or removed in any release.
// Calling a setter DOES change behaviour and output bytes -- that is what an
// arm is for -- so since 0.5.0 every item here exists only with the
// `bench-arms` feature (issue #33), the same gate as the `RZSTD_*`
// environment variables that drive the same arms. A default build compiles
// none of them and has no way to move an arm off its shipping default.
// ---------------------------------------------------------------------------

/// Issue #33's standing check, run by `cargo test --doc`: without
/// `bench-arms` none of the campaign setters exists.
#[cfg_attr(
    not(feature = "bench-arms"),
    doc = "```compile_fail\nrusty_zstd::set_row_arm(false);\n```"
)]
#[cfg_attr(
    not(feature = "bench-arms"),
    doc = "```compile_fail\nrusty_zstd::reset_env_arms();\n```"
)]
#[cfg_attr(
    not(feature = "bench-arms"),
    doc = "```compile_fail\n#[allow(deprecated)]\nrusty_zstd::set_hash_tight_arm(1);\n```"
)]
#[cfg_attr(
    not(feature = "bench-arms"),
    doc = "```\nlet _ = rusty_zstd::compress(b\"still here\", 3).unwrap();\n```"
)]
#[allow(dead_code)]
const ARMS_NEED_BENCH_ARMS: () = ();

#[doc(hidden)]
#[cfg(feature = "profile")]
pub use bit::take_reload_calls;
#[doc(hidden)]
#[cfg(feature = "profile")]
pub use bit::take_reload_refills;
#[doc(hidden)]
#[cfg(feature = "dupladder")]
pub use compressed::{set_dup_arm, set_dup_k};
#[doc(hidden)]
#[cfg(feature = "bench-arms")]
pub use compressed::{
    set_litcopy_arm, set_lut_arm, set_matchcopy_arm, set_pipe1_arm, set_pipeline_arm,
    set_prefetch_arm, set_seqasm_arm, set_seqcheck_arm, set_seqloop_avx2_arm,
};
#[doc(hidden)]
#[cfg(feature = "profile")]
pub use compressed::{
    take_d3_iters, take_d4_paths, take_dec_bands, take_dec_copies, take_dec_lit64,
    take_dec_untiered, take_n21_predef,
};
#[doc(hidden)]
#[cfg(feature = "bench-arms")]
pub use decode::{frame_block_census, BlockCensus};
#[doc(hidden)]
#[cfg(feature = "bench-arms")]
pub use decode::{set_ck_fuse_arm, set_ck_stream_arm};
#[doc(hidden)]
#[cfg(feature = "bench-arms")]
pub use encode::{set_enc_avx2_arm, set_fast_hash_arm, set_fast_pack_arm};
#[doc(hidden)]
#[cfg(feature = "profile")]
pub use encode::{
    take_bext, take_envhits, take_ff_arms, take_ff_waste, take_link_tag, take_long_tag,
    take_long_tag_residual, take_raw_exits, take_raw_margin, take_row_census,
    take_short_tag_residual, take_step_forfeit, take_tag_reads, take_walk_census,
    take_walk_classes, take_walk_phantom, take_walk_signals, FF_LATCH, FF_LAZY_FIRES,
};
#[doc(hidden)]
#[cfg(feature = "bench-arms")]
pub use encode::{take_ent_save, take_n9_basic};
#[doc(hidden)]
#[cfg(feature = "profile")]
pub use fse::take_d6_spread;
#[doc(hidden)]
#[cfg(feature = "bench-arms")]
pub use hufasm::set_hufasm_arm;

#[doc(hidden)]
#[cfg(feature = "bench-arms")]
pub use encode::set_dfast_bext_arm;
#[doc(hidden)]
#[cfg(feature = "profile")]
pub use encode::take_dfast_bext;
#[doc(hidden)]
#[cfg(feature = "profile")]
pub use encode::take_rep2_prize;
#[doc(hidden)]
#[cfg(feature = "profile")]
pub use encode::take_walk_exit;
#[doc(hidden)]
#[cfg(feature = "profile")]
pub use encode::take_wide_latch;
#[doc(hidden)]
#[cfg(feature = "bench-arms")]
pub use encode::{set_digest_arm, set_digest_verify_arm};
#[doc(hidden)]
#[cfg(feature = "profile")]
pub use huffman::{
    take_e11_walked, take_e12_scan, take_n13_stats, take_x2_lazy_fills, take_x2_stats,
};
#[doc(hidden)]
#[cfg(feature = "profile")]
pub use huffman::{take_f4x2_arm, take_x4_arms, take_x4_x1_calls};
#[doc(hidden)]
#[cfg(feature = "bench-arms")]
pub use params::set_cparam_clamp_arm;
#[doc(hidden)]
#[cfg(feature = "bench-arms")]
pub use params::set_strategy_arm;
#[doc(hidden)]
#[cfg(all(feature = "alloc", feature = "profile"))]
pub use simd::{bench_eq_avx2, bench_eq_words, set_eqlen_arm, take_eq_ops, take_eqlen_stats};
#[doc(hidden)]
#[cfg(feature = "profile")]
pub use xxh64::census as xxh_census;
#[doc(hidden)]
#[cfg(feature = "bench-arms")]
pub use xxh64::{set_xxh_avx2_arm, Xxh64 as Xxh64Pub};

/// Bench-only re-export of the frame checksum hash (GATE 20 ceiling work).
#[doc(hidden)]
#[cfg(feature = "bench-arms")]
pub fn xxh64_pub(d: &[u8]) -> u64 {
    xxh64::xxh64(d)
}

#[doc(hidden)]
#[cfg(feature = "profile")]
pub use encode::take_digest_census;
#[doc(hidden)]
#[cfg(feature = "profile")]
pub use encode::take_ltag_audit;
#[doc(hidden)]
#[cfg(feature = "bench-arms")]
pub use encode::{
    reset_env_arms, set_accel_shift_arm, set_bt_spec_arm, set_chain_tag_arm,
    set_dfast_fill_anchor_arm, set_dfast_fill_n_arm, set_dfast_fill_stride_arm,
    set_dfast_good_ml2_arm, set_dfast_good_ml_arm, set_dfast_pipe_arm, set_dfast_spec_arm,
    set_dfast_spec_min_arm, set_dfast_step_arm, set_dfast_tag_arm, set_fast_lazy_arm,
    set_fast_spec_arm, set_finder_scratch_arm, set_g5_arms, set_g5_band_arm, set_g5_fast_arms,
    set_g5_fast_len_arm, set_g5_opt_arms, set_g5_tiny_arm, set_huff_fast_arm, set_incomp_skip_arm,
    set_lazy_accel_arm, set_lazy_fill_arm, set_lazy_fill_stride_arm, set_lazy_fill_threshold_arm,
    set_lazy_gain_arm, set_lit_short_arm, set_litpush_arm, set_litpush_hoist_arm, set_long_tag_arm,
    set_next_long_arm, set_nl_dispatch_arm, set_nl_off_worse_arm, set_opt_fill_max_arm,
    set_opt_fill_stride_arm, set_opt_hoist_arm, set_opt_lit_arm, set_opt_mlbits_arm,
    set_opt_ops_arm, set_opt_rep_arm, set_pair_gain_arm, set_pair_hi_arm, set_pair_lo_arm,
    set_pair_on_arm, set_payload_arm, set_pipe_arm, set_pipe_rep1_arm, set_prefix_bound_arm,
    set_prefix_window_arm, set_prime_bt_arm, set_prime_bt_depth_arm, set_prime_bt_extent_arm,
    set_prime_bt_tree_arm, set_prime_stride_arm, set_raw_probe_arm, set_raw_run_min_arm,
    set_raw_skip_arm, set_rep1_mode, set_rep_reprobe_arm, set_replen_pipe_arm, set_row_arm,
    set_row_arm_auto, set_row_fill_stride_arm, set_row_geom_arm, set_row_greedy_accel_arm,
    set_row_greedy_arm, set_row_greedy_htag_arm, set_row_greedy_pos0_arm, set_row_l6_arm,
    set_row_lazy_htag_arm, set_row_nice_arm, set_row_parse_arm, set_row_pf_arm, set_row_policy_arm,
    set_row_repskip_arm, set_row_reptake_arm, set_row_skip_arm, set_row_wide_arm,
    set_search_log_delta, set_step0_arm, set_step_forfeit_arm, set_step_probe_arm,
    set_tag_alloc_arm, set_tag_arm, set_walk_cont_arm, set_walk_first_max_arm,
    set_walk_rep_max_arm, set_wide_chain_arm, set_wide_first_max_arm, set_wide_spb_min_arm,
    take_bt_calls, take_bt_iters, take_bt_probe_stats, take_content_signals, take_dfast_calls,
    take_dfast_endfill, take_dfast_fill, take_dfast_match_stats, take_dfast_rep_blocks,
    take_dfast_spec, take_ff_pipe, take_finder_calls, take_g5, take_g5_inputs, take_lazy_fill,
    take_lp_guard, take_lp_stats, take_mm, take_next_long, take_nl_band, take_nl_off, take_opt_bt,
    take_opt_fill_ins, take_opt_rep, take_opt_skips, take_pair_split, take_pair_stats,
    take_prime_iters, take_rep_rate, take_route_hist, take_tag_rejects,
};
#[doc(hidden)]
#[cfg(feature = "bench-arms")]
pub use encode::{
    set_bt_deep_arm, set_bt_deep_min_arm, set_bt_depth_cached_arm, set_bt_depth_target_arm,
    set_dfast_litpush_arm, set_lit_push_tiers_arm, take_lit_hist, take_lit_push, take_lit_tiers,
    take_opt_signals,
};
/// EXPERIMENT (exp/l3-lean): wall time spent in the match finder, bench-arms
/// builds only. `take_finder_ns` returns and clears it.
#[cfg(all(feature = "std", feature = "bench-arms"))]
static FINDER_NS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
#[cfg(all(feature = "std", feature = "bench-arms"))]
pub(crate) struct FinderTimer(std::time::Instant);
#[cfg(all(feature = "std", feature = "bench-arms"))]
impl Drop for FinderTimer {
    fn drop(&mut self) {
        FINDER_NS.fetch_add(
            self.0.elapsed().as_nanos() as u64,
            core::sync::atomic::Ordering::Relaxed,
        );
    }
}
#[cfg(all(feature = "std", feature = "bench-arms"))]
#[inline(always)]
pub(crate) fn finder_timer() -> FinderTimer {
    FinderTimer(std::time::Instant::now())
}
#[cfg(not(all(feature = "std", feature = "bench-arms")))]
#[inline(always)]
pub(crate) fn finder_timer() {}
#[doc(hidden)]
#[cfg(all(feature = "std", feature = "bench-arms"))]
pub fn take_finder_ns() -> u64 {
    FINDER_NS.swap(0, core::sync::atomic::Ordering::Relaxed)
}

#[doc(hidden)]
#[cfg(feature = "bench-arms")]
pub use prof::{
    dump as prof_dump, encode_counts as prof_encode_counts, note_hash_fill as prof_note_hash_fill,
    reset as prof_reset, scope as prof_scope, stage_calls as prof_stage_calls,
    stage_ns as prof_stage_ns, take_block_taps as prof_take_block_taps,
    take_lit_margin as prof_take_lit_margin, BlockTap as ProfBlockTap,
    EncodeCounts as ProfEncodeCounts, Stage as ProfStage,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compress_rejects_bad_level() {
        assert_eq!(compress(b"hi", 99).unwrap_err(), Error::InvalidLevel);
        assert_eq!(compress(b"hi", -8).unwrap_err(), Error::InvalidLevel);
    }

    #[test]
    fn compress_roundtrip_default() {
        let zst = compress(b"hello", DEFAULT_CLEVEL).unwrap();
        assert_eq!(decompress(&zst).unwrap(), b"hello");
    }

    #[test]
    fn decompress_truncated_magic_is_eof() {
        assert_eq!(
            decompress(&[0x28, 0xB5, 0x2F, 0xFD]).unwrap_err(),
            Error::UnexpectedEof
        );
    }

    #[test]
    fn compress_bound_grows_with_input() {
        assert!(compress_bound(0) >= 64);
        assert!(compress_bound(1_000_000) > 1_000_000);
    }
}

/// D9 prefetch coverage counters. Behind `pfcensus`, NOT `profile`: they fire
/// per sequence, and a build carrying them cannot honestly time the brick
/// they describe (codec-measurement 6).
#[cfg(feature = "pfcensus")]
pub use compressed::take_pf_census;
