//! Re-coding dictionary matches with the input's own offsets (issue #73).
//!
//! The finders take the match they find, and a dictionary's content is in the
//! same buffer as the input, so a dictionary match of 9 to 15 bytes wins
//! wherever it is the longest. On input whose records repeat each other that
//! can be a bad trade: the dictionary's offset is a long one, and it pushes one
//! of the input's own offsets out of the three-offset history, so later
//! matches have to spell that offset out again. @rickeyski found frames that
//! grew by 7% with a dictionary this way.
//!
//! A higher minimum length for dictionary matches is not the answer. It mends
//! those frames and costs ordinary text 5% to 25%, because most of what a
//! dictionary gives text IS short matches.
//!
//! So the finders stay as they are, and this pass looks at each dictionary
//! match once the block's sequences are known. The same bytes are often mostly
//! covered by an offset the input is already using, minus a digit or two. If
//! coding them that way costs fewer bits, counting what it does to the next few
//! sequences' offsets, the pass does so.

use super::*;

/// What a literal is taken to cost, in bits. High on purpose: a small frame
/// that needs literals its dictionary does not expect pays for them.
const LIT_BITS: i32 = 7;
/// What a sequence costs besides its offset: its length codes and their bits.
const SEQ_BITS: i32 = 10;
/// Bits a change must save while the frame is shorter than `SHORT_INPUT`. The
/// estimates are least reliable there: the frame leans on the dictionary's own
/// entropy tables, which fit the matches the finder chose.
const SHORT_MARGIN: i32 = 24;
const SHORT_INPUT: usize = 2048;
/// Sequences after the match that are priced both ways. More made no difference
/// to sizes.
const AHEAD: usize = 2;
/// More than what follows is likely to add, in bits.
const MOST_AHEAD: i32 = 20;
/// Matches one dictionary match may be split into.
const MAX_RUNS: usize = 2;
const MIN_RUN: usize = 4;
/// Shorter dictionary matches are left alone: they rarely change for the
/// better, and ordinary text is full of them.
const MIN_LEN: u32 = 6;
/// Dictionary matches looked at in a block before the pass gives up on it, and
/// how many more each change is good for. Ordinary text has hundreds in a small
/// block and almost never one worth changing.
const BUDGET: i32 = 32;
const BUDGET_PER_CHANGE: i32 = 16;

/// What an offset costs, in bits, given its coded value.
#[inline]
fn offset_bits(v: u32) -> i32 {
    if v <= 3 {
        2
    } else {
        4 + (31 - v.leading_zeros()) as i32
    }
}

/// Code `offset` against the history `h`, move the history on, and return what
/// the offset costs.
#[inline]
fn step(h: &mut [u32; 3], offset: u32, litlen: u32) -> i32 {
    let bits = offset_bits(crate::compressed::offset_value_for(offset, litlen, h));
    if offset == h[0] && litlen != 0 {
        return bits;
    }
    *h = if offset == h[1] {
        [offset, h[0], h[2]]
    } else {
        [offset, h[0], h[1]]
    };
    bits
}

/// One way to code the bytes a dictionary match covers: up to `MAX_RUNS`
/// matches at one offset.
#[derive(Clone, Copy)]
struct Recoding {
    gain: i32,
    runs: [Seq; MAX_RUNS],
    n: usize,
    /// Where the last run ends.
    end: usize,
}

/// The block and what is in front of it, in `src` indices.
#[derive(Clone, Copy)]
pub(crate) struct DictBlock {
    pub(crate) start: usize,
    pub(crate) end: usize,
    /// Where the dictionary ends and the input begins.
    pub(crate) dict_end: usize,
    pub(crate) window: usize,
}

/// Do levels with this strategy take the pass? The binary-tree finders do not:
/// the optimal parsers price offsets themselves.
#[inline]
pub(crate) fn recodes_dict_matches(s: Strategy) -> bool {
    matches!(
        s,
        Strategy::Fast | Strategy::DFast | Strategy::Greedy | Strategy::Lazy | Strategy::Lazy2
    )
}

/// See the module text. `reps` is the history the block starts with.
#[inline(never)]
pub(crate) fn recode_dict_matches(
    src: &[u8],
    b: DictBlock,
    reps: [u32; 3],
    seqs: &mut Vec<Seq>,
    lits: &mut Vec<u8>,
) {
    if b.start - b.dict_end > b.window {
        return; // the dictionary is out of reach
    }
    let margin = if b.end - b.dict_end < SHORT_INPUT {
        SHORT_MARGIN
    } else {
        0
    };
    // Empty until something changes; from then on it holds the new sequences.
    let mut out: Vec<Seq> = Vec::new();
    let mut changed = false;
    // The history in front of `seqs[known]`, brought up to date when needed.
    let mut h = reps;
    let mut known = 0;
    // The last three offsets matched inside the input, 0 for none. A dictionary
    // match may have pushed them out of `h` already.
    let mut recent = [0u32; 3];
    // Dictionary matches the pass may still look at.
    let mut budget = BUDGET;
    let mut pos = b.start;
    let mut i = 0;
    while i < seqs.len() {
        let q = seqs[i];
        let at = pos + q.litlen as usize;
        if q.offset as usize <= at - b.dict_end {
            note(&mut recent, q.offset);
        } else if q.matchlen >= MIN_LEN && recent[0] != 0 {
            budget -= 1;
            if budget < 0 {
                break;
            }
            let cands = worth_pricing(src, b, pos, at, q.matchlen as usize, recent);
            if cands != [0; 3] {
                for x in &seqs[known..i] {
                    note(&mut h, x.offset);
                }
                known = i;
                if crate::compressed::offset_value_for(q.offset, q.litlen, &h) > 3 {
                    if let Some(r) = best_recoding(src, &seqs[i..], pos, h, cands, margin) {
                        budget += BUDGET_PER_CHANGE;
                        if !changed {
                            changed = true;
                            out.reserve(seqs.len() + 16);
                            out.extend_from_slice(&seqs[..i]);
                        }
                        let c = r.runs[0].offset;
                        let stop = at
                            + q.matchlen as usize
                            + seqs.get(i + 1).map_or(0, |x| x.litlen as usize);
                        let mut keep = r.n;
                        pos = r.end;
                        if let Some(x) = seqs.get_mut(i + 1) {
                            if r.end == stop && x.offset == c {
                                // The last run continues as the next match: make them one.
                                let last = r.runs[r.n - 1];
                                x.litlen = last.litlen;
                                x.matchlen += last.matchlen;
                                pos -= (last.litlen + last.matchlen) as usize;
                                keep -= 1;
                            } else {
                                x.litlen = (stop - r.end) as u32;
                            }
                        }
                        out.extend_from_slice(&r.runs[..keep]);
                        if keep != 0 {
                            note(&mut h, c);
                        }
                        note(&mut recent, c);
                        i += 1;
                        known = i;
                        continue;
                    }
                }
            }
        }
        if changed {
            out.push(q);
        }
        pos = at + q.matchlen as usize;
        i += 1;
    }
    if !changed {
        return;
    }
    out.extend_from_slice(&seqs[i..]);
    *seqs = out;
    lits.clear();
    let mut p = b.start;
    for q in seqs.iter() {
        let m = p + q.litlen as usize;
        lits.extend_from_slice(&src[p..m]);
        p = m + q.matchlen as usize;
    }
    lits.extend_from_slice(&src[p..b.end]);
}

/// Move `offset` to the front of the last three.
#[inline(always)]
fn note(last: &mut [u32; 3], offset: u32) {
    if offset != last[0] {
        let third = if offset == last[1] { last[2] } else { last[1] };
        *last = [offset, last[0], third];
    }
}

/// `cands` without those that match neither the first nor the last four bytes
/// of the dictionary match at `at`; 0 takes their place. Pricing every match
/// made level 1 take up to three times the instructions on ordinary text,
/// nearly always for nothing; this turns those away and keeps nearly all of
/// what the pass saves.
#[inline(always)]
fn worth_pricing(
    src: &[u8],
    b: DictBlock,
    start: usize,
    at: usize,
    len: usize,
    cands: [u32; 3],
) -> [u32; 3] {
    // Inside the input only.
    let reach = (start - b.dict_end).min(b.window);
    let tail = at + len - 4;
    let (first, last) = (load_u32le(src, at), load_u32le(src, tail));
    cands.map(|c| {
        let back = c as usize;
        let hit = back <= reach
            && (load_u32le(src, at - back) == first || load_u32le(src, tail - back) == last);
        if hit {
            c
        } else {
            0
        }
    })
}

/// The cheapest way to code `seqs[0]`, a dictionary match whose literals start
/// at `start`, with one of `cands`; `None` if none saves more than `margin`.
fn best_recoding(
    src: &[u8],
    seqs: &[Seq],
    start: usize,
    h: [u32; 3],
    cands: [u32; 3],
    margin: i32,
) -> Option<Recoding> {
    let q = seqs[0];
    let next = seqs.get(1);
    let q_end = start + (q.litlen + q.matchlen) as usize;
    // The span to code again: the match and the literals on both sides of it.
    let stop = q_end + next.map_or(0, |x| x.litlen as usize);
    let mut best: Option<Recoding> = None;
    for c in cands {
        let back = c as usize;
        if c == 0 {
            continue;
        }
        let meets_next = next.is_some_and(|x| x.offset == c);
        let mut r = Recoding {
            gain: 0,
            runs: [Seq {
                litlen: 0,
                matchlen: 0,
                offset: c,
            }; MAX_RUNS],
            n: 0,
            end: start,
        };
        let mut p = start;
        while p < stop && r.n < MAX_RUNS {
            let len = count_match(src, p - back, p, stop);
            let e = p + len;
            if len >= MIN_RUN || (len > 0 && e == stop && meets_next) {
                r.runs[r.n].litlen = (p - r.end) as u32;
                r.runs[r.n].matchlen = len as u32;
                r.n += 1;
                r.end = e;
            }
            p = e + 1;
        }
        if r.n == 0 {
            continue;
        }
        // Bits of the span as it is, less its bits re-coded.
        let (mut with, mut without) = (h, h);
        r.gain = step(&mut with, q.offset, q.litlen) + SEQ_BITS;
        let mut fewer_lits = q.litlen as i32 + (stop - q_end) as i32 - (stop - start) as i32;
        for run in &r.runs[..r.n] {
            r.gain -= step(&mut without, run.offset, run.litlen) + SEQ_BITS;
            fewer_lits += run.matchlen as i32;
        }
        r.gain += LIT_BITS * fewer_lits;
        if r.gain + MOST_AHEAD <= best.map_or(margin, |b| b.gain) {
            continue;
        }
        // And what the two histories make of the sequences that follow.
        for (k, x) in seqs[1..].iter().take(AHEAD).enumerate() {
            r.gain += step(&mut with, x.offset, x.litlen);
            if k == 0 && r.end == stop && meets_next {
                r.gain += SEQ_BITS; // it becomes part of the last run
            } else {
                let litlen = if k == 0 {
                    (stop - r.end) as u32
                } else {
                    x.litlen
                };
                r.gain -= step(&mut without, x.offset, litlen);
            }
            if with == without {
                break;
            }
        }
        if r.gain > margin && best.is_none_or(|b| r.gain > b.gain) {
            best = Some(r);
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;
    use alloc::string::String;

    /// 64 records of one shape. `count`: fields that count up, as in issue #73's
    /// input; otherwise fields that look random, as in its training data.
    fn records(seed: u64, count: bool) -> Vec<u8> {
        let mut x = seed | 1;
        let mut rnd = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut s = String::new();
        for i in 0..64u64 {
            let (id, size, time, a, b) = if count {
                (448 + i, 100_448 + i, 1_700_000_448 + i, 0, 448 + i)
            } else {
                (
                    rnd() % 1_000_000,
                    rnd() % 100_000_000,
                    1_600_000_000 + rnd() % 100_000_000,
                    rnd(),
                    rnd(),
                )
            };
            s += &format!(
                "{{\"id\":{id:07},\"path\":\"/media/library/file_{id:07}.mkv\",\"size\":{size:09},\"mtime\":{time},\"md5\":\"{a:016x}{b:016x}\"}}\n"
            );
        }
        s.into_bytes()
    }

    /// Issue #73: a dictionary of same-shaped records with other values made
    /// this input up to 42% bigger than no dictionary at all.
    #[test]
    fn a_dictionary_of_the_same_shape_does_not_grow_the_input() {
        let mut content = Vec::new();
        for b in 0..7 {
            content.extend_from_slice(&records(0x9E37_79B9 + b, false));
        }
        let dict = crate::dict::Dictionary::raw(content);
        let src = records(1, true);
        for level in 1..=7 {
            let without = crate::compress(&src, level).unwrap().len();
            let z = crate::compress_using_dict(&src, &dict, level).unwrap();
            assert_eq!(crate::decompress_using_dict(&z, &dict).unwrap(), src);
            // Not closed from level 5 up: libzstd's grow a little there too.
            let most = if level < 5 { 108 } else { 115 };
            assert!(
                z.len() * 100 <= without * most,
                "level {level}: {without} bytes without the dictionary, {} with it",
                z.len()
            );
        }
    }

    /// The pass may only change how the block is coded, never what it says.
    #[test]
    fn the_new_sequences_spell_the_same_block() {
        let dict = records(7, false);
        let mut changed = 0;
        for seed in 1..40u64 {
            let mut src = dict.clone();
            let input = records(seed, seed % 2 == 0);
            src.extend_from_slice(&input[..(seed as usize * 211).min(input.len())]);
            let (start, end) = (dict.len(), src.len());
            // A plain greedy parse that prefers the dictionary, as the finders can.
            let (mut seqs, mut lits) = (Vec::new(), Vec::new());
            let (mut p, mut anchor) = (start, start);
            while p + 8 < end {
                let found = (0..p)
                    .filter(|&m| (m < start || m % 3 == 0) && src[m..m + 5] == src[p..p + 5])
                    .map(|m| (count_match(&src, m, p, end), m))
                    .max();
                if let Some((n, m)) = found {
                    lits.extend_from_slice(&src[anchor..p]);
                    seqs.push(Seq {
                        litlen: (p - anchor) as u32,
                        matchlen: n as u32,
                        offset: (p - m) as u32,
                    });
                    p += n;
                    anchor = p;
                } else {
                    p += 1;
                }
            }
            lits.extend_from_slice(&src[anchor..end]);
            let before = seqs.len();
            let old: Vec<u32> = seqs.iter().map(|q| q.offset).collect();
            let b = DictBlock {
                start,
                end,
                dict_end: start,
                window: 1 << 20,
            };
            recode_dict_matches(&src, b, [1, 4, 8], &mut seqs, &mut lits);
            changed += usize::from(
                before != seqs.len() || seqs.iter().map(|q| q.offset).ne(old.iter().copied()),
            );
            let mut out = src[..start].to_vec();
            let mut l = 0;
            for q in &seqs {
                out.extend_from_slice(&lits[l..l + q.litlen as usize]);
                l += q.litlen as usize;
                assert!(q.matchlen >= 3 && q.offset as usize <= out.len());
                for _ in 0..q.matchlen {
                    out.push(out[out.len() - q.offset as usize]);
                }
            }
            out.extend_from_slice(&lits[l..]);
            assert_eq!(out, src, "seed {seed}");
        }
        assert!(changed > 10, "the pass changed only {changed} of 39 blocks");
    }
}
