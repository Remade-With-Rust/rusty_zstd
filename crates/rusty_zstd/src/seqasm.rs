//! The sequence loop's common case in x86-64 assembly (BMI2).
//!
//! WHY ASSEMBLY. The Rust loop does what this one does, but its reader, table
//! entries and cursors are more than LLVM will keep in registers: it parks the
//! bit word, its pointer and the three entries on the stack between
//! sequences, and the next sequence waits about five cycles for each. Six
//! rearrangements of the Rust moved those spills and removed none
//! (`tools/cyclebench/README.md`). Here they stay in registers.
//!
//! WHAT IT DOES NOT DO. Everything unusual is handed back to the Rust loop,
//! which remains the whole decoder on every other target, the tail of every
//! block here, and the oracle in the tests:
//!
//! * [`Exit::Pending`]: a decoded sequence whose match is not in the frame's
//!   own output (a dictionary's, or none), or that must be refused (beyond the
//!   window, more literals or output than there are);
//! * [`Exit::Stopped`]: the last sequence is next, or the stream is used up;
//! * [`Exit::Corrupt`]: a repeat code that yields offset 0.
//!
//! TWO BODIES. A sequence whose lengths are both short takes the first one,
//! 62 instructions and one copy of each kind. Any other has a second,
//! which reads the lengths' extra bits and copies 64 match bytes at once, not
//! 32. One body for both was 1.3% slower on average and 4% on nci: its length
//! tests came after the copies, for sequences whose entries had settled them.
//!
//! So no bound is decided here that the Rust loop does not also decide, and
//! no error is reported from here except that last one.

use crate::fse::FseEntry;

/// Everything the loop reads and writes, at fixed offsets from one register.
#[repr(C, align(16))]
pub(crate) struct Ctx {
    /// Offset history, in the order the loop keeps it in one register: newest,
    /// second, unused, third ([`Ctx::set_reps`]).
    reps: [u32; 4],
    /// Byte shuffles that move history slot 0, 1 or 2 to the front.
    front: [[u8; 16]; 3],
    pub word: u64,
    pub ip: *const u8,
    pub op: *mut u8,
    pub lit: *const u8,
    /// Where the block's output must end.
    pub op_end: usize,
    /// The literals' end, with 16 more bytes to read.
    pub lit_end: usize,
    /// First byte a match may read: the frame's own output starts here.
    pub base: usize,
    /// `ip` below this ends the loop: the stream is used up, or two more
    /// refills could leave the payload.
    pub ip_min: usize,
    /// The first byte of the stream. Everything before it is the same payload.
    stream: *const u8,
    pub ll_tab: *const FseEntry,
    pub ml_tab: *const FseEntry,
    pub of_tab: *const FseEntry,
    pub avail: i32,
    /// Sequences after the current one.
    pub after: u32,
    pub ll: u32,
    pub ml: u32,
    pub of: u32,
    /// Largest offset less 16.
    pub far: u32,
    /// The sequence of an [`Exit::Pending`].
    pub litlen: u32,
    pub matchlen: u32,
    pub offset: u32,
}

/// Length code to value, packed: `extra bits | base << 8`.
#[repr(C)]
struct Codes {
    ll: [u32; 36],
    ml: [u32; 53],
}

static CODES: Codes = {
    use crate::compressed::{LL_BASE, LL_BITS, ML_BASE, ML_BITS};
    let mut c = Codes {
        ll: [0; 36],
        ml: [0; 53],
    };
    let mut i = 0;
    while i < 36 {
        c.ll[i] = LL_BASE[i] << 8 | LL_BITS[i] as u32;
        i += 1;
    }
    i = 0;
    while i < 53 {
        c.ml[i] = ML_BASE[i] << 8 | ML_BITS[i] as u32;
        i += 1;
    }
    c
};

const FRONT: [[u8; 16]; 3] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [4, 5, 6, 7, 0, 1, 2, 3, 8, 9, 10, 11, 12, 13, 14, 15],
    [12, 13, 14, 15, 0, 1, 2, 3, 8, 9, 10, 11, 4, 5, 6, 7],
];

/// For an offset under 16, the shuffle that repeats its pattern over 16 bytes;
/// and, in row 0, the smallest multiple of each that is 16 or more.
#[repr(C, align(16))]
struct Repeat([[u8; 16]; 16]);

static REPEAT: Repeat = {
    let mut t = [[0u8; 16]; 16];
    let mut offset = 1;
    while offset < 16 {
        t[0][offset] = (15 + offset as u8) / offset as u8 * offset as u8;
        let mut i = 0;
        while i < 16 {
            t[offset][i] = (i % offset) as u8;
            i += 1;
        }
        offset += 1;
    }
    Repeat(t)
};

/// Why the loop stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Exit {
    Stopped,
    Pending,
    Corrupt,
}

/// Bytes the refills of one pass can move `ip` down: two of at most 7. A pass
/// has a second one only on the long path, when lengths took most of the first.
pub(crate) const PASS_BYTES: usize = 14;

/// Decode and copy sequences until something needs the Rust loop.
///
/// # Safety
///
/// The CPU has BMI2 and SSSE3. `ctx` is a state of the sequence loop:
/// * [`Ctx::enter`] set the reader and said yes;
/// * the entries came from the tables, whose every reachable state is in
///   range, with symbols at most 35, 52 and 31 (`seq_table` checks) and
///   [`crate::fse::SHORT`] on short length codes only;
/// * the three tables' logs add up to 25 at most, or no offset code is 31;
/// * `op_end + 64` bytes of output are writable from `op`, and everything in
///   `base..op` is initialised;
/// * `lit <= lit_end` and `lit..lit_end + 16` is readable;
/// * `after >= 1`, and no repeat offset is 0.
#[allow(unsafe_code)]
pub(crate) unsafe fn run(ctx: &mut Ctx) -> Exit {
    use core::mem::offset_of;
    let status: u32;
    // REGISTERS, for the whole loop:
    //   ebx ecx edx    the LL, ML and OF table entries (their bytes 1 can be
    //                  read as bh, ch, dh)
    //   r8  word       r9  avail; ONLY ITS LOW BYTE counts
    //   r10 ip         r11 ctx       r15 sequences after this one
    //   rdi op         rsi literals  xmm1 offset history
    //   rax litlen + 128             rbp matchlen + 125
    //   r12 r13 r14    offset, scratch
    // A length entry is `state bits | code << 8 | byte offset << 16`, an offset
    // entry `code | state bits << 8 | byte offset << 16`. `sub r9d, entry`
    // subtracts its low byte: shrx takes 6 bits of the result, the compares
    // take 8, and bzhi takes 8 bits of an entry.
    //
    // WHAT LIMITS IT on large inputs is not how much there is to do but the
    // chain from one offset entry to the next: code, state bits of all three,
    // shift, mask, load. So the table address is added up beside that chain,
    // not in it, and an offset entry has its code where it needs no shift.
    unsafe {
        core::arch::asm!(
            "push rbx",
            "push rbp",
            "mov r8, [r11 + {word}]",
            "mov r9d, [r11 + {avail}]",
            "mov r10, [r11 + {ip}]",
            "mov rdi, [r11 + {op}]",
            "mov rsi, [r11 + {lit}]",
            "mov ebx, [r11 + {ll}]",
            "mov ecx, [r11 + {ml}]",
            "mov edx, [r11 + {of}]",
            "mov r15d, [r11 + {after}]",
            "movaps xmm1, [r11 + {reps}]",
            ".p2align 6",
            "2:",
            // Offset value: a one above the code's extra bits.
            "sub r9d, edx",
            "shrx r12, r8, r9",
            "bzhi r12d, r12d, edx",
            "bts r12d, edx",
            // Both lengths short? Then the codes are the lengths.
            "test bh, ch",
            "jns 20f",
            "movzx eax, bh",
            "movzx ebp, ch",
            // Next states, looked up at once: LL, ML, OF.
            "sub r9d, ebx",
            "shrx r13, r8, r9",
            "bzhi r13d, r13d, ebx",
            "shr ebx, 16",
            "add rbx, [r11 + {ll_tab}]",
            "mov ebx, [rbx + r13*4]",
            "sub r9d, ecx",
            "shrx r13, r8, r9",
            "bzhi r13d, r13d, ecx",
            "shr ecx, 16",
            "add rcx, [r11 + {ml_tab}]",
            "mov ecx, [rcx + r13*4]",
            "rorx r13d, edx, 8",
            "sub r9d, r13d",
            "shrx r14, r8, r9",
            "bzhi r13d, r14d, r13d",
            "shr edx, 16",
            "add rdx, [r11 + {of_tab}]",
            "mov edx, [rdx + r13*4]",
            // Refill: drop whole consumed bytes.
            "movzx r13d, r9b",
            "shr r13d, 3",
            "lea r10, [r10 + r13 - 7]",
            "or r9d, 56",
            "mov r8, [r10]",
            // Offset, and its place in the history.
            "sub r12d, 3",
            "jbe 30f",
            "4:",
            "movd xmm0, r12d",
            "punpckldq xmm0, xmm1",
            "movdqa xmm1, xmm0",
            "5:",
            // 16 literal bytes, needed or not: `lit` and `op` allow it.
            "movups xmm0, [rsi]",
            "movups [rdi], xmm0",
            "lea rsi, [rsi + rax - 128]",
            "lea rdi, [rdi + rax - 128]",
            // rdi = where the match goes, r13 = the next `op`.
            "lea r13, [rdi + rbp - 125]",
            "cmp rsi, [r11 + {lit_end}]",
            "ja 40f",
            "cmp r13, [r11 + {op_end}]",
            "ja 40f",
            "lea r14d, [r12 - 16]",
            "cmp r14d, [r11 + {far}]",
            "ja 45f",
            "mov r14, rdi",
            "sub r14, r12",
            // SIGNED: with the output at a low address a far offset wraps below 0.
            "cmp r14, [r11 + {base}]",
            "jl 40f",
            "movups xmm0, [r14]",
            "movups [rdi], xmm0",
            "movups xmm0, [r14 + 16]",
            "movups [rdi + 16], xmm0",
            "7:",
            "mov rdi, r13",
            "sub r15d, 1",
            "jz 8f",
            "cmp r10, [r11 + {ip_min}]",
            "jae 2b",
            "8:",
            "xor eax, eax",
            "jmp 90f",
            // Repeat codes: r12d = history slot 0..2 less two, plus one when
            // there are no literals. Slot 3 is "slot 0, minus one".
            "30:",
            "cmp eax, 129",
            "adc r12d, 2",
            "cmp r12d, 3",
            "je 31f",
            "shl r12d, 4",
            "pshufb xmm1, [r11 + r12 + {front}]",
            "movd r12d, xmm1",
            "jmp 5b",
            "31:",
            "movd r12d, xmm1",
            "sub r12d, 1",
            "jnz 4b",
            "mov eax, 2",
            "jmp 90f",
            // Copies that need care: hand the sequence back undone.
            "40:",
            "add rax, -128",
            "sub rdi, rax",
            "sub rsi, rax",
            "sub ebp, 125",
            "mov [r11 + {litlen}], eax",
            "mov [r11 + {matchlen}], ebp",
            "mov [r11 + {offset}], r12d",
            "mov eax, 1",
            "jmp 90f",
            // Offset 1 to 15, or beyond the window. The first 16 bytes are the
            // pattern, repeated by a shuffle; from there on it is a match at
            // the smallest multiple of the offset that is 16 or more.
            "45:",
            "cmp r12d, 16",
            "jae 40b",
            "mov r14, rdi",
            "sub r14, r12",
            "cmp r14, [r11 + {base}]",
            "jl 40b",
            "movups xmm0, [r14]",
            "lea rax, [rip + {repeat}]",
            "movzx r14d, byte ptr [rax + r12]",
            "shl r12d, 4",
            "pshufb xmm0, [rax + r12]",
            "movups [rdi], xmm0",
            "mov r12d, r14d",
            "mov r14, r13",
            "sub r14, r12",
            "mov eax, 125 + 16",
            "sub rax, rbp",
            "46:",
            "movups xmm0, [r14 + rax]",
            "movups [r13 + rax], xmm0",
            "movups xmm0, [r14 + rax + 16]",
            "movups [r13 + rax + 16], xmm0",
            "add rax, 32",
            "jl 46b",
            "jmp 7b",
            // A long length, or both: base and extra bits from the table.
            "20:",
            "movzx eax, ch",
            "and eax, 127",
            "lea r13, [rip + {codes} + {ml_code}]",
            "mov ebp, [r13 + rax*4]",
            "sub r9d, ebp",
            "shrx r13, r8, r9",
            "bzhi r13d, r13d, ebp",
            "shr ebp, 8",
            "lea ebp, [rbp + r13 + 125]",
            "21:",
            "movzx eax, bh",
            "and eax, 127",
            "lea r13, [rip + {codes}]",
            "mov eax, [r13 + rax*4]",
            "sub r9d, eax",
            "shrx r13, r8, r9",
            "bzhi r13d, r13d, eax",
            "shr eax, 8",
            "lea eax, [rax + r13 + 128]",
            // The three state updates need up to 26 bits.
            "cmp r9b, 26",
            "jl 22f",
            // Next states, looked up at once: LL, ML, OF.
            "sub r9d, ebx",
            "shrx r13, r8, r9",
            "bzhi r13d, r13d, ebx",
            "shr ebx, 16",
            "add rbx, [r11 + {ll_tab}]",
            "mov ebx, [rbx + r13*4]",
            "sub r9d, ecx",
            "shrx r13, r8, r9",
            "bzhi r13d, r13d, ecx",
            "shr ecx, 16",
            "add rcx, [r11 + {ml_tab}]",
            "mov ecx, [rcx + r13*4]",
            "rorx r13d, edx, 8",
            "sub r9d, r13d",
            "shrx r14, r8, r9",
            "bzhi r13d, r14d, r13d",
            "shr edx, 16",
            "add rdx, [r11 + {of_tab}]",
            "mov edx, [rdx + r13*4]",
            // Refill: drop whole consumed bytes.
            "movzx r13d, r9b",
            "shr r13d, 3",
            "lea r10, [r10 + r13 - 7]",
            "or r9d, 56",
            "mov r8, [r10]",
            // Offset, and its place in the history.
            "sub r12d, 3",
            "jbe 32f",
            "24:",
            "movd xmm0, r12d",
            "punpckldq xmm0, xmm1",
            "movdqa xmm1, xmm0",
            "25:",
            // 16 literal bytes, needed or not: `lit` and `op` allow it.
            "movups xmm0, [rsi]",
            "movups [rdi], xmm0",
            "lea rsi, [rsi + rax - 128]",
            "lea rdi, [rdi + rax - 128]",
            // rdi = where the match goes, r13 = the next `op`.
            "lea r13, [rdi + rbp - 125]",
            "cmp rsi, [r11 + {lit_end}]",
            "ja 40b",
            "cmp r13, [r11 + {op_end}]",
            "ja 40b",
            "cmp eax, 128 + 16",
            "ja 50f",
            "26:",
            "lea r14d, [r12 - 16]",
            "cmp r14d, [r11 + {far}]",
            "ja 45b",
            "mov r14, rdi",
            "sub r14, r12",
            // SIGNED: with the output at a low address a far offset wraps below 0.
            "cmp r14, [r11 + {base}]",
            "jl 40b",
            "movups xmm0, [r14]",
            "movups [rdi], xmm0",
            "movups xmm0, [r14 + 16]",
            "movups [rdi + 16], xmm0",
            "movups xmm0, [r14 + 32]",
            "movups [rdi + 32], xmm0",
            "movups xmm0, [r14 + 48]",
            "movups [rdi + 48], xmm0",
            "cmp ebp, 125 + 64",
            "ja 60f",
            "27:",
            "mov rdi, r13",
            "sub r15d, 1",
            "jz 8b",
            "cmp r10, [r11 + {ip_min}]",
            "jae 2b",
            "jmp 8b",
            "22:",
            // Too few, or none: at least 9 were left before the literal
            // length, so give its bits back, refill and read it again.
            "movzx eax, bh",
            "and eax, 127",
            "lea r13, [rip + {codes}]",
            "add r9d, [r13 + rax*4]",
            "movzx r13d, r9b",
            "shr r13d, 3",
            "lea r10, [r10 + r13 - 7]",
            "or r9d, 56",
            "mov r8, [r10]",
            "jmp 21b",
            // Repeat codes: r12d = history slot 0..2 less two, plus one when
            // there are no literals. Slot 3 is "slot 0, minus one".
            "32:",
            "cmp eax, 129",
            "adc r12d, 2",
            "cmp r12d, 3",
            "je 33f",
            "shl r12d, 4",
            "pshufb xmm1, [r11 + r12 + {front}]",
            "movd r12d, xmm1",
            "jmp 25b",
            "33:",
            "movd r12d, xmm1",
            "sub r12d, 1",
            "jnz 24b",
            "mov eax, 2",
            "jmp 90f",
            // Literals past the first 16; both pointers are past the run.
            "50:",
            "mov r14d, 128 + 16",
            "sub r14, rax",
            "51:",
            "movups xmm0, [rsi + r14]",
            "movups [rdi + r14], xmm0",
            "add r14, 16",
            "jl 51b",
            "jmp 26b",
            // Match bytes past the first 64, from the ends.
            "60:",
            "mov r14, r13",
            "sub r14, r12",
            "mov eax, 125 + 64",
            "sub rax, rbp",
            "61:",
            "movups xmm0, [r14 + rax]",
            "movups [r13 + rax], xmm0",
            "movups xmm0, [r14 + rax + 16]",
            "movups [r13 + rax + 16], xmm0",
            "add rax, 32",
            "jl 61b",
            "jmp 27b",
            "90:",
            "movsx r9d, r9b",
            "mov [r11 + {word}], r8",
            "mov [r11 + {avail}], r9d",
            "mov [r11 + {ip}], r10",
            "mov [r11 + {op}], rdi",
            "mov [r11 + {lit}], rsi",
            "mov [r11 + {ll}], ebx",
            "mov [r11 + {ml}], ecx",
            "mov [r11 + {of}], edx",
            "mov [r11 + {after}], r15d",
            "movaps [r11 + {reps}], xmm1",
            "pop rbp",
            "pop rbx",
            word = const offset_of!(Ctx, word),
            avail = const offset_of!(Ctx, avail),
            ip = const offset_of!(Ctx, ip),
            op = const offset_of!(Ctx, op),
            lit = const offset_of!(Ctx, lit),
            op_end = const offset_of!(Ctx, op_end),
            lit_end = const offset_of!(Ctx, lit_end),
            base = const offset_of!(Ctx, base),
            far = const offset_of!(Ctx, far),
            ip_min = const offset_of!(Ctx, ip_min),
            ll_tab = const offset_of!(Ctx, ll_tab),
            ml_tab = const offset_of!(Ctx, ml_tab),
            of_tab = const offset_of!(Ctx, of_tab),
            after = const offset_of!(Ctx, after),
            ll = const offset_of!(Ctx, ll),
            ml = const offset_of!(Ctx, ml),
            of = const offset_of!(Ctx, of),
            reps = const offset_of!(Ctx, reps),
            front = const offset_of!(Ctx, front),
            litlen = const offset_of!(Ctx, litlen),
            matchlen = const offset_of!(Ctx, matchlen),
            offset = const offset_of!(Ctx, offset),
            ml_code = const offset_of!(Codes, ml),
            codes = sym CODES,
            repeat = sym REPEAT,
            in("r11") ctx as *mut Ctx,
            out("eax") status,
            out("rcx") _,
            out("rdx") _,
            out("rsi") _,
            out("rdi") _,
            out("r8") _,
            out("r9") _,
            out("r10") _,
            out("r12") _,
            out("r13") _,
            out("r14") _,
            out("r15") _,
            out("xmm0") _,
            out("xmm1") _,
        );
    }
    #[cfg(test)]
    tests::EXITS[status as usize].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    match status {
        0 => Exit::Stopped,
        1 => Exit::Pending,
        _ => Exit::Corrupt,
    }
}

impl Ctx {
    /// What stays the same for a block. The rest is set before each [`run`].
    #[inline(always)]
    pub(crate) fn new(
        [ll_tab, ml_tab, of_tab]: [*const FseEntry; 3],
        payload: &[u8],
        stream_at: usize,
        lit_end: usize,
        window: usize,
    ) -> Self {
        debug_assert!(window >= 16);
        let first = payload.as_ptr();
        let stream = first.wrapping_add(stream_at);
        // With 56 to 63 unread bits in the word, the word is 7 bytes before
        // the stream when under 8 bits of the stream are unread, and lower
        // only when it was overrun.
        let used_up = (stream as usize).wrapping_sub(7);
        Ctx {
            reps: [0; 4],
            front: FRONT,
            word: 0,
            ip: core::ptr::null(),
            op: core::ptr::null_mut(),
            lit: core::ptr::null(),
            op_end: 0,
            lit_end,
            base: 0,
            ip_min: used_up.max((first as usize).wrapping_add(PASS_BYTES)),
            stream,
            ll_tab,
            ml_tab,
            of_tab,
            avail: 0,
            after: 0,
            ll: 0,
            ml: 0,
            of: 0,
            far: window.min(u32::MAX as usize) as u32 - 16,
            litlen: 0,
            matchlen: 0,
            offset: 0,
        }
    }

    /// Set the reader to where the stream has `unread` bits left, with a full
    /// word. `false` if the loop may not start there.
    #[inline(always)]
    #[allow(unsafe_code)]
    pub(crate) fn enter(&mut self, unread: isize) -> bool {
        self.avail = 56 + (unread as i32 & 7);
        self.ip = self.stream.wrapping_offset((unread >> 3) - 7);
        if (self.ip as usize) < self.ip_min {
            return false;
        }
        // SAFETY: at or above `ip_min`, so inside the payload, and at least 8
        // bytes before the stream's end: `unread` counts bits of the stream.
        self.word = unsafe { self.ip.cast::<u64>().read_unaligned() };
        true
    }

    /// Unread bits in the whole stream, below 0 if [`run`] went past its start.
    #[inline(always)]
    pub(crate) fn unread_total(&self) -> isize {
        8 * (self.ip as isize - self.stream as isize) + self.avail as isize
    }

    #[inline(always)]
    pub(crate) fn set_reps(&mut self, [a, b, c]: [u32; 3]) {
        self.reps = [a, b, 0, c];
    }

    #[inline(always)]
    pub(crate) fn reps(&self) -> [u32; 3] {
        [self.reps[0], self.reps[1], self.reps[3]]
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        compress, compress_using_dict, compress_using_prefix, decompress_using_dict,
        decompress_using_prefix, decompress_with_limit, Compressor, DecompressOptions,
        Decompressor, Dictionary, Error, Flush,
    };
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicU64, Ordering};

    /// How often `run` left through each [`super::Exit`].
    pub(super) static EXITS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// Data that reaches every path: words, noise, short periods (offsets
    /// below 16), long literals, long and far matches.
    fn mixed(r: &mut Rng, n: usize) -> Vec<u8> {
        let mut v: Vec<u8> = Vec::new();
        while v.len() < n {
            match r.below(12) {
                0 => {
                    for _ in 0..r.below(90) {
                        v.push(r.next() as u8);
                    }
                }
                1 => {
                    let p = 1 + r.below(15);
                    let from = v.len().saturating_sub(p);
                    for i in 0..r.below(60) {
                        v.push(v.get(from + i % p).copied().unwrap_or(7));
                    }
                }
                2 if v.len() > 100 => {
                    let at = r.below(v.len() - 80);
                    let len = r.below(3000).min(v.len() - at);
                    v.extend_from_within(at..at + len);
                }
                k => {
                    let words = [
                        "alpha ", "beta", "{\"id\":", "gamma\n", "delta,", "0x", "eps ", "zeta-",
                        "9",
                    ];
                    v.extend_from_slice(words[(k + r.below(5)) % words.len()].as_bytes());
                }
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

    /// Run `f` with the assembly loop and without it.
    fn both<T>(f: impl Fn() -> T) -> (T, T) {
        crate::compressed::set_seqasm_arm(true);
        let fast = f();
        crate::compressed::set_seqasm_arm(false);
        let slow = f();
        crate::compressed::set_seqasm_arm(true);
        (fast, slow)
    }

    /// The assembly loop against the Rust loop it replaces: the same bytes for
    /// good input, the same verdict for bad, and every way out taken.
    ///
    /// ONE test: the arm is process-wide.
    #[test]
    fn assembly_matches_the_rust_loop() {
        if !(crate::simd::has_bmi2() && crate::simd::has_ssse3()) {
            return;
        }
        let mut r = Rng(0x9E37_79B9_7F4A_7C15);
        let opts = DecompressOptions {
            force_ignore_checksum: true,
            ..Default::default()
        };
        let mut frames = Vec::new();
        for (n, level) in [
            (40, 3),
            (700, 3),
            (5_000, 1),
            (60_000, 3),
            (60_000, 19),
            (400_000, 5),
            (400_000, -5),
            (900_000, 12),
        ] {
            let src = mixed(&mut r, n);
            let z = compress(&src, level).unwrap();
            let (a, b) = both(|| decompress_with_limit(&z, opts, n));
            assert!(a.as_deref() == Ok(&src[..]) && b == a, "{n} L{level}");
            let (a, b) = both(|| stream(&z));
            assert!(
                a.as_deref() == Ok(&src[..]) && b == a,
                "stream {n} L{level}"
            );

            // History before the frame's own output is the Rust loop's.
            let hist = mixed(&mut r, 20_000);
            let mut tail = hist[5_000..15_000].to_vec();
            tail.extend_from_slice(&src);
            let dict = Dictionary::raw(hist.clone());
            let zd = compress_using_dict(&tail, &dict, level).unwrap();
            let (a, b) = both(|| decompress_using_dict(&zd, &dict));
            assert!(a.as_deref() == Ok(&tail[..]) && b == a, "dict {n}");
            let zp = compress_using_prefix(&tail, &hist, level).unwrap();
            let (a, b) = both(|| decompress_using_prefix(&zp, &hist));
            assert!(a.as_deref() == Ok(&tail[..]) && b == a, "prefix {n}");
            frames.push(z);
        }

        // No literals at all: their buffer is empty and its pointer dangling
        // (address 1), which once wrapped `lit_last` round to "all of memory".
        let hist = mixed(&mut r, 20_000);
        let dict = Dictionary::raw(hist.clone());
        let copy: Vec<u8> = (0..40)
            .flat_map(|i| hist[(i * 451) % 19_000..][..300].to_vec())
            .collect();
        let z = compress_using_dict(&copy, &dict, 19).unwrap();
        let (a, b) = both(|| decompress_using_dict(&z, &dict));
        assert!(a.as_deref() == Ok(&copy[..]) && b == a, "no literals");

        // A window smaller than the output: old offsets must be refused.
        let src = mixed(&mut r, 3 << 20);
        let mut c = Compressor::new(1).unwrap();
        let mut z = vec![0u8; crate::compress_bound(src.len()) + 1024];
        let (mut i, mut o) = (0, 0);
        loop {
            let e = (i + 65_536).min(src.len());
            let flush = if e == src.len() {
                Flush::End
            } else {
                Flush::Continue
            };
            let st = c.stream(&src[i..e], &mut z[o..], flush).unwrap();
            i += st.input_consumed;
            o += st.output_produced;
            if st.done {
                break;
            }
        }
        let (a, b) = both(|| stream(&z[..o]));
        assert!(a.as_deref() == Ok(&src[..]) && b == a, "window");

        // Corrupt input: same verdict, and the same bytes when it is "yes".
        let (mut good, mut bad) = (0, 0);
        for _ in 0..4_000 {
            let mut z = frames[r.below(frames.len() - 2)].clone();
            for _ in 0..1 + r.below(3) {
                let at = r.below(z.len());
                z[at] = if r.below(2) == 0 {
                    z[at] ^ (1 << r.below(8))
                } else {
                    r.next() as u8
                };
            }
            let (a, b) = both(|| decompress_with_limit(&z, opts, 1 << 20));
            match (&a, &b) {
                (Ok(x), Ok(y)) => {
                    assert!(x == y, "bytes differ");
                    good += 1;
                }
                (Err(_), Err(_)) => bad += 1,
                _ => panic!("verdicts differ: {:?} {:?}", a.is_ok(), b.is_ok()),
            }
        }
        assert!(good > 100 && bad > 100, "{good} accepted, {bad} rejected");
        // More extra bits than a word holds, and offset code 31: only a hostile
        // block has them. One-symbol tables, so every sequence is that one.
        for (ll, of, ml) in [(35u8, 25u8, 52u8), (0, 31, 0), (35, 31, 52), (0, 25, 52)] {
            for seqs in [3u8, 100] {
                let mut body = vec![20 << 3 | 1, b'x', seqs, 0x54, ll, of, ml];
                for _ in 0..600 {
                    body.push(r.next() as u8 | 1);
                }
                let mut z = vec![0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x38];
                let head = (body.len() as u32) << 3 | 2 << 1 | 1;
                z.extend_from_slice(&head.to_le_bytes()[..3]);
                z.extend_from_slice(&body);
                let (a, b) = both(|| decompress_with_limit(&z, opts, 1 << 20));
                assert!(a.is_err() && a == b, "{ll} {of} {ml}: {a:?} {b:?}");
            }
        }
        let exits = EXITS.each_ref().map(|e| e.load(Ordering::Relaxed));
        assert!(
            exits[0] > 50 && exits[1] > 50 && exits[2] > 0,
            "exits taken: {exits:?}"
        );
    }

    /// Sequences the encoder never writes, straight into [`run`]: every length
    /// code with every offset code and the extremes of their extra bits, repeat
    /// codes with and without literals. Each is handed back (the literals or
    /// the output end too soon), so what the loop made of it can be read.
    #[test]
    fn every_code_decodes_as_the_format_says() {
        use super::{run, Ctx, Exit};
        use crate::compressed::{LL_BASE, LL_BITS, ML_BASE, ML_BITS};
        if !(crate::simd::has_bmi2() && crate::simd::has_ssse3()) {
            return;
        }
        let mut out = [0u8; 256];
        let tab = [crate::fse::FseEntry {
            num_bits: 0,
            symbol: 0,
            baseline_x4: 0,
        }];
        let entry = |code: usize, max: usize| {
            let e = crate::fse::Kind::of(max).entry(code as u8, 0, 7);
            u32::from(e.num_bits) | u32::from(e.symbol) << 8 | u32::from(e.baseline_x4) << 16
        };
        // Entry 7 of nothing: the next states are never looked at, but the
        // loop loads them.
        let tab = [tab[0]; 8];
        for avail in [56, 63] {
            for of in 0..32usize {
                for ml in 0..53usize {
                    for ll in 0..36usize {
                        for ones in [false, true] {
                            // A stream of all zeros or all ones: every extra
                            // bit is that, whichever refill it came from.
                            let stream = [if ones { 0xFF } else { 0u8 }; 64];
                            let x = |bits: u32| if ones { (1u64 << bits) - 1 } else { 0 };
                            let lits = [0u8; 16];
                            let mut c = Ctx::new(
                                [tab.as_ptr(); 3],
                                &stream,
                                0,
                                lits.as_ptr() as usize,
                                1 << 20,
                            );
                            let unread = 8 * 56 + avail as isize;
                            assert!(c.enter(unread) && c.avail == avail);
                            (c.op, c.lit) = (out.as_mut_ptr(), lits.as_ptr());
                            // Nothing fits: handed back before any match copy.
                            c.op_end = out.as_ptr() as usize;
                            c.base = c.op_end;
                            c.after = 9;
                            (c.ll, c.ml, c.of) = (entry(ll, 35), entry(ml, 52), entry(of, 31));
                            let mut want = [40u32, 50, 60];
                            c.set_reps(want);
                            let litlen = LL_BASE[ll] + x(u32::from(LL_BITS[ll])) as u32;
                            let matchlen = ML_BASE[ml] + x(u32::from(ML_BITS[ml])) as u32;
                            let value = (1u64 << of) + x(of as u32);
                            let offset =
                                crate::compressed::resolve_offset(value as u32, litlen, &mut want)
                                    .unwrap();
                            // SAFETY: a refilled reader inside `stream`; every
                            // state is 7 plus no bits, inside `tab`; 16 bytes
                            // of literals; the output has 256.
                            assert_eq!(unsafe { run(&mut c) }, Exit::Pending);
                            let what = (ll, ml, of, avail, ones);
                            assert_eq!(
                                (c.litlen, c.matchlen, c.offset, c.reps()),
                                (litlen, matchlen, offset, want),
                                "{what:?}"
                            );
                            assert_eq!(
                                (c.op as *const u8, c.lit, c.after),
                                (out.as_ptr(), lits.as_ptr(), 9),
                                "{what:?}"
                            );
                            // The reader: every extra bit gone, at least 56 left.
                            let used = of as isize + LL_BITS[ll] as isize + ML_BITS[ml] as isize;
                            assert_eq!(unread - c.unread_total(), used, "{what:?}");
                            assert!((56..64).contains(&c.avail), "{what:?}");
                        }
                    }
                }
            }
        }
        // "Newest offset, less one" when that is nothing.
        let (stream, lits) = ([0xFFu8; 64], [0u8; 16]);
        let mut c = Ctx::new(
            [tab.as_ptr(); 3],
            &stream,
            0,
            lits.as_ptr() as usize,
            1 << 20,
        );
        assert!(c.enter(8 * 56 + 56));
        (c.op, c.lit, c.after) = (out.as_mut_ptr(), lits.as_ptr(), 9);
        (c.ll, c.ml, c.of) = (entry(0, 35), entry(0, 52), entry(1, 31));
        c.set_reps([1, 50, 60]);
        // SAFETY: as above.
        assert_eq!(unsafe { run(&mut c) }, Exit::Corrupt);
    }

    /// Every short offset with every length up to where the copies only repeat
    /// themselves, against a byte-by-byte copy; and nothing written where the
    /// next sequence would not write anyway.
    #[test]
    fn copies_match_the_plain_ones() {
        use super::{run, Ctx, Exit};
        use crate::compressed::{LL_BASE, LL_BITS, ML_BASE, ML_BITS};
        if !(crate::simd::has_bmi2() && crate::simd::has_ssse3()) {
            return;
        }
        let tab = [crate::fse::FseEntry {
            num_bits: 0,
            symbol: 0,
            baseline_x4: 0,
        }];
        let code = |base: &[u32], n: usize| base.iter().rposition(|&b| b as usize <= n).unwrap();
        let word = |code: usize, max: usize| {
            let e = crate::fse::Kind::of(max).entry(code as u8, 0, 0);
            u32::from(e.num_bits) | u32::from(e.symbol) << 8 | u32::from(e.baseline_x4) << 16
        };
        let lits: Vec<u8> = (0..96u8).map(|i| i ^ 0xA5).collect();
        for litlen in [0usize, 1, 7, 15, 16, 17, 33, 80] {
            for offset in 1..=70usize {
                for matchlen in (3..=90).chain([127, 128, 129, 200]) {
                    let mut want: Vec<u8> = (0..80u32).map(|i| (i * 7 + 3) as u8).collect();
                    let start = want.len();
                    let end = start + litlen + matchlen;
                    let mut got = want.clone();
                    got.resize(end + 64 + 8, 0xEE);
                    want.extend_from_slice(&lits[..litlen]);
                    for _ in 0..matchlen {
                        want.push(want[want.len() - offset]);
                    }
                    // Extra bits: of the match length, then of the literals.
                    let (l, m) = (code(&LL_BASE, litlen), code(&ML_BASE, matchlen));
                    let (lb, mb) = (u32::from(LL_BITS[l]), u32::from(ML_BITS[m]));
                    let bits = (matchlen as u64 - u64::from(ML_BASE[m])) << lb
                        | (litlen as u64 - u64::from(LL_BASE[l]));
                    let mut stream = [0u8; 40];
                    stream[32..].copy_from_slice(&(bits << (56 - lb - mb)).to_le_bytes());
                    let lit_end = lits.as_ptr() as usize + 80;
                    let mut c = Ctx::new([tab.as_ptr(); 3], &stream, 0, lit_end, 1 << 20);
                    assert!(c.enter(8 * 32 + 56));
                    // SAFETY: inside `got`.
                    c.op = unsafe { got.as_mut_ptr().add(start) };
                    c.base = got.as_ptr() as usize;
                    c.op_end = c.base + end;
                    (c.lit, c.after) = (lits.as_ptr(), 1);
                    // The newest offset with literals, else the second.
                    let reps = [offset as u32; 3];
                    c.set_reps(reps);
                    (c.ll, c.ml, c.of) = (word(l, 35), word(m, 52), word(0, 31));
                    // SAFETY: a full reader inside `stream`; state 0 of
                    // one-entry tables; 16 bytes after the literals' end; 64
                    // after the output's.
                    let exit = unsafe { run(&mut c) };
                    let what = (litlen, offset, matchlen);
                    assert_eq!(exit, Exit::Stopped, "{what:?}");
                    assert_eq!(c.op as usize, c.op_end, "{what:?}");
                    assert_eq!(&got[..end], &want[..], "{what:?}");
                    assert!(got[end + 64..].iter().all(|&b| b == 0xEE), "{what:?}");
                }
            }
        }
    }
}
