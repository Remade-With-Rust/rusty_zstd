//! The sequence loop's common case in x86-64 assembly (BMI2), and in AArch64
//! assembly, block for block the same.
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
//! 32. One body for both was 1.3% slower on average and 4% on nci (x86-64):
//! its length tests came after the copies, for sequences whose entries had
//! settled them.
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
#[cfg(target_arch = "x86_64")]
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
    tests::note(status as usize);
    match status {
        0 => Exit::Stopped,
        1 => Exit::Pending,
        _ => Exit::Corrupt,
    }
}

/// Decode and copy sequences until something needs the Rust loop: the AArch64
/// twin of the x86-64 loop above, block for block, with its labels, its
/// [`Ctx`] and its exits.
///
/// # Safety
///
/// As for the x86-64 loop, except the CPU: Advanced SIMD and unaligned
/// loads and stores are part of every target this is built for (the
/// module's gate: hosted, little-endian, not Windows).
#[cfg(target_arch = "aarch64")]
#[allow(unsafe_code)]
pub(crate) unsafe fn run(ctx: &mut Ctx) -> Exit {
    use core::mem::offset_of;
    let status: u64;
    // REGISTERS, for the whole loop:
    //   w3 w4 w5    the LL, ML and OF table entries
    //   x1  word    w2  avail, exact (x86 keeps only its low byte)
    //   x6  ip      x7  op       x8  literals     x0  ctx
    //   x9  litlen  x10 matchlen x11 offset       x30 the next `op`
    //   x12 x13 x14 scratch     w15 sequences after this one
    //   x16 x17 x20 the LL, ML and OF tables
    //   x21 lit_end x22 op_end   x23 base   x24 ip_min   w25 far
    //   x26 CODES   x27 REPEAT   x28 all ones   v1 offset history
    // The limits and tables live in registers here: x86-64 has too few, and
    // reads them from `ctx`. Reading n bits is `avail -= n`, the word shifted
    // right by `avail`, then the bits above n cleared with `-1 << n`: `lsl`
    // and `lsr` by a register take its low six bits, which in an entry are
    // its bit count. `sub ..., uxtb` subtracts an entry's low byte alone.
    // SAFETY: the caller keeps `run`'s contract, which bounds every address
    // the loop forms: the reader inside the payload, entries inside their
    // tables, 16 bytes past `lit_end`, 64 past `op_end`, matches at or above
    // `base`. Every register it writes is an output here, and it uses no stack.
    unsafe {
        core::arch::asm!(
            "ldr x1, [x0, #{word}]",
            "ldr w2, [x0, #{avail}]",
            "ldr x6, [x0, #{ip}]",
            "ldr x7, [x0, #{op}]",
            "ldr x8, [x0, #{lit}]",
            "ldr w3, [x0, #{ll}]",
            "ldr w4, [x0, #{ml}]",
            "ldr w5, [x0, #{of}]",
            "ldr w15, [x0, #{after}]",
            "ldr q1, [x0, #{reps}]",
            "ldr x16, [x0, #{ll_tab}]",
            "ldr x17, [x0, #{ml_tab}]",
            "ldr x20, [x0, #{of_tab}]",
            "ldr x21, [x0, #{lit_end}]",
            "ldr x22, [x0, #{op_end}]",
            "ldr x23, [x0, #{base}]",
            "ldr x24, [x0, #{ip_min}]",
            "ldr w25, [x0, #{far}]",
            // Bit 63 of x25 (only w25 is compared): prefetch the output, for
            // windows up to 4 MiB. See the fast path.
            "cmp w25, #0x400, lsl #12",
            "cset x13, lo",
            "orr x25, x25, x13, lsl #63",
            "mov x28, #-1",
            ".p2align 6",
            "2:",
            // Offset value: the code's extra bits less `-1 << code`, which is
            // a one above them.
            "sub w2, w2, w5, uxtb",
            "lsr x11, x1, x2",
            "lsl x12, x28, x5",
            "bic x11, x11, x12",
            "sub w11, w11, w12",
            // Both lengths short? Then the codes are the lengths.
            "and w12, w3, w4",
            "tbz w12, #15, 20f",
            "ubfx w9, w3, #8, #7",
            "ubfx w10, w4, #8, #7",
            "add w10, w10, #3",
            // Next states, looked up at once: LL, ML, OF.
            "sub w2, w2, w3, uxtb",
            "lsr x12, x1, x2",
            "lsl x13, x28, x3",
            "bic x12, x12, x13",
            "add x13, x16, x3, lsr #16",
            "ldr w3, [x13, x12, lsl #2]",
            "sub w2, w2, w4, uxtb",
            "lsr x12, x1, x2",
            "lsl x13, x28, x4",
            "bic x12, x12, x13",
            "add x13, x17, x4, lsr #16",
            "ldr w4, [x13, x12, lsl #2]",
            "lsr w13, w5, #8",
            "sub w2, w2, w13, uxtb",
            "lsr x12, x1, x2",
            "lsl x14, x28, x13",
            "bic x12, x12, x14",
            "add x14, x20, x5, lsr #16",
            "ldr w5, [x14, x12, lsl #2]",
            // Refill: drop whole consumed bytes.
            "add x6, x6, x2, lsr #3",
            "ldr x1, [x6, #-7]!",
            "orr w2, w2, #56",
            // Offset, and its place in the history.
            "subs w11, w11, #3",
            "b.ls 30f",
            "4:",
            "fmov s0, w11",
            "zip1 v1.4s, v0.4s, v1.4s",
            "5:",
            // The Cortex-A76 seems to write a run of missed lines without
            // allocating them (write streaming): its counters showed a match
            // that read recent output missing L2. Taking the line two ahead
            // for writing keeps the output cached. Paired against this loop
            // without it, large frames with windows of at most 4 MiB decode
            // in 8-23% less time on a Pi 5, and within 3% either way on
            // Graviton 4 and 5. Above 4 MiB it is off: in short sweeps of an
            // earlier version it cost Graviton 4 2-5% on nested JSON at level
            // 19, and gained 0-4% on the Pi and Graviton 3. The long copies
            // of the other path never take it.
            "tbz x25, #63, 3f",
            "prfm pstl1keep, [x7, #128]",
            "3:",
            // 16 literal bytes, needed or not: `lit` and `op` allow it.
            "ldr q0, [x8]",
            "str q0, [x7]",
            "add x8, x8, x9",
            "add x7, x7, x9",
            // x7 = where the match goes, x30 = the next `op`.
            "add x30, x7, x10",
            "cmp x8, x21",
            "b.hi 40f",
            "cmp x30, x22",
            "b.hi 40f",
            "sub w12, w11, #16",
            "cmp w12, w25",
            "b.hi 45f",
            "sub x14, x7, x11",
            // SIGNED: with the output at a low address a far offset wraps below 0.
            "cmp x14, x23",
            "b.lt 40f",
            "ldr q0, [x14]",
            "str q0, [x7]",
            "ldr q0, [x14, #16]",
            "str q0, [x7, #16]",
            "7:",
            "mov x7, x30",
            "subs w15, w15, #1",
            "b.eq 8f",
            "cmp x6, x24",
            "b.hs 2b",
            "8:",
            "mov x12, #0",
            "b 90f",
            // Repeat codes: w11 = history slot 0..2 less two, plus one when
            // there are no literals. Slot 3 is "slot 0, minus one".
            "30:",
            "add w11, w11, #2",
            "cmp w9, #0",
            "cinc w11, w11, eq",
            "cmp w11, #3",
            "b.eq 31f",
            "add x12, x0, #{front}",
            "ldr q2, [x12, x11, lsl #4]",
            "tbl v1.16b, {{v1.16b}}, v2.16b",
            "fmov w11, s1",
            "b 5b",
            "31:",
            "fmov w11, s1",
            "subs w11, w11, #1",
            "b.ne 4b",
            "mov x12, #2",
            "b 90f",
            // Copies that need care: hand the sequence back undone.
            "40:",
            "sub x7, x7, x9",
            "sub x8, x8, x9",
            "str w9, [x0, #{litlen}]",
            "str w10, [x0, #{matchlen}]",
            "str w11, [x0, #{offset}]",
            "mov x12, #1",
            "b 90f",
            // Offset 1 to 15, or beyond the window. The first 16 bytes are the
            // pattern, repeated by a table lookup; from there on it is a match
            // at the smallest multiple of the offset that is 16 or more.
            "45:",
            "cmp w11, #16",
            "b.hs 40b",
            "sub x14, x7, x11",
            "cmp x14, x23",
            "b.lt 40b",
            "ldr q0, [x14]",
            "ldr q2, [x27, x11, lsl #4]",
            "ldrb w12, [x27, x11]",
            "tbl v0.16b, {{v0.16b}}, v2.16b",
            "str q0, [x7]",
            "sub x14, x30, x12",
            "mov x13, #16",
            "sub x13, x13, x10",
            "46:",
            "ldr q0, [x14, x13]",
            "str q0, [x30, x13]",
            "add x12, x13, #16",
            "ldr q0, [x14, x12]",
            "str q0, [x30, x12]",
            "adds x13, x13, #32",
            "b.lt 46b",
            "b 7b",
            // A long length, or both: base and extra bits from the table.
            "20:",
            "ubfx w12, w4, #8, #7",
            "add x13, x26, #{ml_code}",
            "ldr w10, [x13, x12, lsl #2]",
            "sub w2, w2, w10, uxtb",
            "lsr x12, x1, x2",
            "lsl x13, x28, x10",
            "bic x12, x12, x13",
            "add w10, w12, w10, lsr #8",
            "21:",
            "ubfx w12, w3, #8, #7",
            "ldr w9, [x26, x12, lsl #2]",
            "sub w2, w2, w9, uxtb",
            "lsr x12, x1, x2",
            "lsl x13, x28, x9",
            "bic x12, x12, x13",
            "add w9, w12, w9, lsr #8",
            // The three state updates need up to 26 bits.
            "cmp w2, #26",
            "b.lt 22f",
            // Next states, looked up at once: LL, ML, OF.
            "sub w2, w2, w3, uxtb",
            "lsr x12, x1, x2",
            "lsl x13, x28, x3",
            "bic x12, x12, x13",
            "add x13, x16, x3, lsr #16",
            "ldr w3, [x13, x12, lsl #2]",
            "sub w2, w2, w4, uxtb",
            "lsr x12, x1, x2",
            "lsl x13, x28, x4",
            "bic x12, x12, x13",
            "add x13, x17, x4, lsr #16",
            "ldr w4, [x13, x12, lsl #2]",
            "lsr w13, w5, #8",
            "sub w2, w2, w13, uxtb",
            "lsr x12, x1, x2",
            "lsl x14, x28, x13",
            "bic x12, x12, x14",
            "add x14, x20, x5, lsr #16",
            "ldr w5, [x14, x12, lsl #2]",
            // Refill: drop whole consumed bytes.
            "add x6, x6, x2, lsr #3",
            "ldr x1, [x6, #-7]!",
            "orr w2, w2, #56",
            // Offset, and its place in the history.
            "subs w11, w11, #3",
            "b.ls 32f",
            "24:",
            "fmov s0, w11",
            "zip1 v1.4s, v0.4s, v1.4s",
            "25:",
            // 16 literal bytes, needed or not: `lit` and `op` allow it.
            "ldr q0, [x8]",
            "str q0, [x7]",
            "add x8, x8, x9",
            "add x7, x7, x9",
            // x7 = where the match goes, x30 = the next `op`.
            "add x30, x7, x10",
            "cmp x8, x21",
            "b.hi 40b",
            "cmp x30, x22",
            "b.hi 40b",
            "cmp w9, #16",
            "b.hi 50f",
            "26:",
            "sub w12, w11, #16",
            "cmp w12, w25",
            "b.hi 45b",
            "sub x14, x7, x11",
            // SIGNED: with the output at a low address a far offset wraps below 0.
            "cmp x14, x23",
            "b.lt 40b",
            "ldr q0, [x14]",
            "str q0, [x7]",
            "ldr q0, [x14, #16]",
            "str q0, [x7, #16]",
            "ldr q0, [x14, #32]",
            "str q0, [x7, #32]",
            "ldr q0, [x14, #48]",
            "str q0, [x7, #48]",
            "cmp w10, #64",
            "b.hi 60f",
            "27:",
            "mov x7, x30",
            "subs w15, w15, #1",
            "b.eq 8b",
            "cmp x6, x24",
            "b.hs 2b",
            "b 8b",
            "22:",
            // Too few, or none: at least 9 were left before the literal
            // length, so give its bits back, refill and read it again.
            "ubfx w12, w3, #8, #7",
            "ldr w12, [x26, x12, lsl #2]",
            "add w2, w2, w12, uxtb",
            "add x6, x6, x2, lsr #3",
            "ldr x1, [x6, #-7]!",
            "orr w2, w2, #56",
            "b 21b",
            // Repeat codes: w11 = history slot 0..2 less two, plus one when
            // there are no literals. Slot 3 is "slot 0, minus one".
            "32:",
            "add w11, w11, #2",
            "cmp w9, #0",
            "cinc w11, w11, eq",
            "cmp w11, #3",
            "b.eq 33f",
            "add x12, x0, #{front}",
            "ldr q2, [x12, x11, lsl #4]",
            "tbl v1.16b, {{v1.16b}}, v2.16b",
            "fmov w11, s1",
            "b 25b",
            "33:",
            "fmov w11, s1",
            "subs w11, w11, #1",
            "b.ne 24b",
            "mov x12, #2",
            "b 90f",
            // Literals past the first 16; both pointers are past the run.
            "50:",
            "mov x13, #16",
            "sub x13, x13, x9",
            "51:",
            "ldr q0, [x8, x13]",
            "str q0, [x7, x13]",
            "adds x13, x13, #16",
            "b.lt 51b",
            "b 26b",
            // Match bytes past the first 64, from the ends.
            "60:",
            "sub x14, x30, x11",
            "mov x13, #64",
            "sub x13, x13, x10",
            "61:",
            "ldr q0, [x14, x13]",
            "str q0, [x30, x13]",
            "add x12, x13, #16",
            "ldr q0, [x14, x12]",
            "str q0, [x30, x12]",
            "adds x13, x13, #32",
            "b.lt 61b",
            "b 27b",
            "90:",
            "str x1, [x0, #{word}]",
            "str w2, [x0, #{avail}]",
            "str x6, [x0, #{ip}]",
            "str x7, [x0, #{op}]",
            "str x8, [x0, #{lit}]",
            "str w3, [x0, #{ll}]",
            "str w4, [x0, #{ml}]",
            "str w5, [x0, #{of}]",
            "str w15, [x0, #{after}]",
            "str q1, [x0, #{reps}]",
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
            in("x0") ctx as *mut Ctx,
            in("x26") core::ptr::addr_of!(CODES),
            in("x27") core::ptr::addr_of!(REPEAT),
            out("x12") status,
            out("x1") _,
            out("x2") _,
            out("x3") _,
            out("x4") _,
            out("x5") _,
            out("x6") _,
            out("x7") _,
            out("x8") _,
            out("x9") _,
            out("x10") _,
            out("x11") _,
            out("x13") _,
            out("x14") _,
            out("x15") _,
            out("x16") _,
            out("x17") _,
            out("x20") _,
            out("x21") _,
            out("x22") _,
            out("x23") _,
            out("x24") _,
            out("x25") _,
            out("x28") _,
            out("x30") _,
            out("v0") _,
            out("v1") _,
            out("v2") _,
            options(nostack),
        );
    }
    #[cfg(test)]
    tests::note(status as usize);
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

    /// Whether this CPU runs [`super::run`]. AArch64 builds of this module
    /// always do.
    fn runs() -> bool {
        #[cfg(target_arch = "x86_64")]
        let yes = crate::simd::has_bmi2() && crate::simd::has_ssse3();
        #[cfg(target_arch = "aarch64")]
        let yes = true;
        yes
    }

    std::thread_local! {
        /// How often `run` left through each [`super::Exit`], on this thread:
        /// tests run in parallel, and those that call `run` directly would
        /// otherwise count for the others.
        static MINE: core::cell::Cell<[u64; 3]> = const { core::cell::Cell::new([0; 3]) };
    }

    /// The arm is process-wide: whoever sets it holds this.
    static ARM: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub(super) fn note(status: usize) {
        MINE.with(|m| {
            let mut a = m.get();
            a[status] += 1;
            m.set(a);
        });
    }

    fn mine() -> u64 {
        exits().iter().sum()
    }

    fn exits() -> [u64; 3] {
        MINE.with(|m| m.get())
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
        let _arm = ARM
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        if !runs() {
            return;
        }
        let start = exits();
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
        let now = exits();
        let exits: [u64; 3] = core::array::from_fn(|i| now[i] - start[i]);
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
        if !runs() {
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
        if !runs() {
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

    /// Every public way into the sequence loop reaches [`super::run`] with the
    /// arm on, and none does with it off. Counted on this thread only, so the
    /// direct-call tests running beside it cannot make it pass.
    #[test]
    fn every_entry_point_reaches_the_assembly_loop() {
        if !runs() {
            return;
        }
        let mut r = Rng(0x0DDB_A11C_0FFE_E123);
        let src = mixed(&mut r, 300_000);
        let z = compress(&src, 3).unwrap();
        let hist = mixed(&mut r, 20_000);
        let mut tail = hist[5_000..15_000].to_vec();
        tail.extend_from_slice(&src);
        let dict = Dictionary::raw(hist.clone());
        let zd = compress_using_dict(&tail, &dict, 3).unwrap();
        let zp = compress_using_prefix(&tail, &hist, 3).unwrap();
        // A window under 4 MiB and one over it: both states of the prefetch
        // gate, through the public API.
        let big = mixed(&mut r, 9 << 20);
        let zbig = {
            let mut c = Compressor::new(1).unwrap();
            let mut z = vec![0u8; crate::compress_bound(big.len()) + 1024];
            let (mut i, mut o) = (0, 0);
            loop {
                let e = (i + (1 << 20)).min(big.len());
                let flush = if e == big.len() {
                    Flush::End
                } else {
                    Flush::Continue
                };
                let st = c.stream(&big[i..e], &mut z[o..], flush).unwrap();
                i += st.input_consumed;
                o += st.output_produced;
                if st.done {
                    break;
                }
            }
            z.truncate(o);
            z
        };
        let zbig19 = {
            let mut p = crate::compression_params(1, Some(6 << 20)).unwrap();
            p.window_log = 23;
            crate::compress_with_params(&big[..6 << 20], p, false).unwrap()
        };
        type Case<'a> = (
            &'a str,
            Box<dyn Fn() -> Result<Vec<u8>, Error> + 'a>,
            &'a [u8],
        );
        let cases: Vec<Case<'_>> = vec![
            ("decompress", Box::new(|| crate::decompress(&z)), &src),
            (
                "with_limit",
                Box::new(|| decompress_with_limit(&z, DecompressOptions::default(), src.len())),
                &src,
            ),
            (
                "into, after bytes of its own",
                Box::new(|| {
                    let mut v = b"not this frame's".to_vec();
                    crate::decompress_into(&mut v, &z)?;
                    Ok(v[16..].to_vec())
                }),
                &src,
            ),
            ("stream", Box::new(|| stream(&z)), &src),
            (
                "dict",
                Box::new(|| decompress_using_dict(&zd, &dict)),
                &tail,
            ),
            (
                "prefix",
                Box::new(|| decompress_using_prefix(&zp, &hist)),
                &tail,
            ),
            (
                "streamed L1, small window",
                Box::new(|| stream(&zbig)),
                &big,
            ),
            (
                "L1, window over 4 MiB",
                Box::new(|| crate::decompress(&zbig19)),
                &big[..6 << 20],
            ),
        ];
        // One window over 4 MiB, one under.
        let window = |z: &[u8]| match crate::get_frame_header(z).unwrap() {
            crate::FrameKind::Zstd(h) => h.window_size,
            _ => unreachable!(),
        };
        let (w1, w19) = (window(&zbig), window(&zbig19));
        assert!(w19 > 4 << 20 && w1 <= 4 << 20, "windows {w1} {w19}");
        let _arm = ARM
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (name, f, want) in &cases {
            for on in [true, false] {
                crate::compressed::set_seqasm_arm(on);
                let before = mine();
                let got = f();
                let calls = mine() - before;
                assert!(got.as_deref() == Ok(*want), "{name}, arm {on}");
                if on {
                    assert!(calls > 0, "{name}: the assembly loop never ran");
                } else {
                    assert_eq!(calls, 0, "{name}: the assembly loop ran with its arm off");
                }
            }
        }
        crate::compressed::set_seqasm_arm(true);
    }

    /// The window bound, read from the low half of the register whose top bit
    /// gates the prefetch: an offset of exactly the window is copied and one
    /// more is handed back, on both sides of 4 MiB, in both bodies, and for
    /// windows past `u32::MAX` (clamped).
    #[test]
    fn window_bound_on_both_sides_of_the_prefetch_gate() {
        use super::{run, Ctx, Exit};
        use crate::compressed::{LL_BASE, LL_BITS, ML_BASE, ML_BITS};
        if !runs() {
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
        let lits: Vec<u8> = (0..96u8).map(|i| i ^ 0x5A).collect();
        const M: usize = 1 << 20;
        let windows = [
            16usize,
            17,
            31,
            32,
            33,
            1000,
            4 * M - 1,
            4 * M,
            4 * M + 15,
            4 * M + 16,
            4 * M + 17,
            8 * M,
            u32::MAX as usize,
            1 << 33,
        ];
        let (mut copied, mut refused) = (0, 0);
        for window in windows {
            // History a little longer than the window, so the window alone
            // can refuse an offset (capped for the clamped ones).
            let hist = window.min(9 * M) + 64;
            let mut got: Vec<u8> = (0..hist as u32)
                .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
                .collect();
            got.resize(hist + 1024, 0xEE);
            for (litlen, matchlen) in [(1usize, 4usize), (0, 3), (15, 32), (20, 40), (3, 100)] {
                let mut offsets = vec![1usize, 7, 15, 16, 17, 40, 1000];
                if window < 9 * M {
                    offsets.extend([window - 1, window, window + 1, window + 16, window + 17]);
                }
                for offset in offsets {
                    if offset == 0 {
                        continue;
                    }
                    let start = hist;
                    let end = start + litlen + matchlen;
                    let (l, m) = (code(&LL_BASE, litlen), code(&ML_BASE, matchlen));
                    let (lb, mb) = (u32::from(LL_BITS[l]), u32::from(ML_BITS[m]));
                    let bits = (matchlen as u64 - u64::from(ML_BASE[m])) << lb
                        | (litlen as u64 - u64::from(LL_BASE[l]));
                    let mut stream = [0u8; 40];
                    stream[32..].copy_from_slice(&(bits << (56 - lb - mb)).to_le_bytes());
                    let lit_end = lits.as_ptr() as usize + 80;
                    let mut c = Ctx::new([tab.as_ptr(); 3], &stream, 0, lit_end, window);
                    assert!(c.enter(8 * 32 + 56));
                    // SAFETY: inside `got`.
                    c.op = unsafe { got.as_mut_ptr().add(start) };
                    c.base = got.as_ptr() as usize;
                    c.op_end = c.base + end;
                    (c.lit, c.after) = (lits.as_ptr(), 1);
                    c.set_reps([offset as u32; 3]);
                    (c.ll, c.ml, c.of) = (word(l, 35), word(m, 52), word(0, 31));
                    // SAFETY: as in `copies_match_the_plain_ones`; the window
                    // or less behind `op` is all `got`.
                    let exit = unsafe { run(&mut c) };
                    let what = (window, litlen, matchlen, offset);
                    if offset > window {
                        refused += 1;
                        assert_eq!(exit, Exit::Pending, "{what:?}");
                        assert_eq!(
                            (c.litlen, c.matchlen, c.offset),
                            (litlen as u32, matchlen as u32, offset as u32),
                            "{what:?}"
                        );
                        assert_eq!((c.op as usize, c.lit), (c.base + start, lits.as_ptr()));
                    } else {
                        copied += 1;
                        let mut want = lits[..litlen].to_vec();
                        for i in start + litlen..end {
                            let from = i - offset;
                            want.push(if from >= start {
                                want[from - start]
                            } else {
                                got[from]
                            });
                        }
                        assert_eq!(exit, Exit::Stopped, "{what:?}");
                        assert_eq!(c.op as usize, c.op_end, "{what:?}");
                        assert!(got[start..end] == want[..], "{what:?}");
                    }
                    assert!(got[end + 64..].iter().all(|&b| b == 0xEE), "{what:?}");
                    got[start..].fill(0xEE);
                }
            }
        }
        assert!(copied > 300 && refused > 100, "{copied} {refused}");
    }

    /// Long random streams through tables whose entries all differ, against
    /// a model that reads the payload one bit at a time: every refill at every
    /// alignment, the long path's second refill, both ways `Stopped` is
    /// reached (no sequences left, or the stream used up -- with the stream
    /// at the payload's start and further in), `Pending` and `Corrupt`, with
    /// windows on both sides of the prefetch gate.
    #[test]
    fn random_streams_match_a_bit_by_bit_model() {
        use super::{run, Ctx, Exit, PASS_BYTES};
        use crate::compressed::{resolve_offset, LL_BASE, LL_BITS, ML_BASE, ML_BITS};
        use crate::fse::{FseEntry, Kind};
        if !runs() {
            return;
        }
        fn pack(e: FseEntry) -> u32 {
            u32::from(e.num_bits) | u32::from(e.symbol) << 8 | u32::from(e.baseline_x4) << 16
        }
        /// `(entries, [(code, state bits, baseline)])`, 64 of each.
        fn table(r: &mut Rng, max: usize, codes: &[u8]) -> (Vec<FseEntry>, Vec<(u8, u8, u16)>) {
            let mut e = Vec::new();
            let mut f = Vec::new();
            for _ in 0..64 {
                let nb = 4 + r.below(3) as u8;
                let base = r.below(64 - (1 << nb) + 1) as u16;
                let code = codes[r.below(codes.len())];
                e.push(Kind::of(max).entry(code, nb, base));
                f.push((code, nb, base));
            }
            (e, f)
        }
        fn bits(p: &[u8], at: usize, n: u32) -> u32 {
            let mut v = 0u32;
            for i in 0..n as usize {
                let b = at + i;
                v |= u32::from(p[b / 8] >> (b % 8) & 1) << i;
            }
            v
        }
        let ll_codes: Vec<u8> = (0..16).chain(0..16).chain(16..=28).collect();
        let ml_codes: Vec<u8> = (0..30).chain(30..=45).collect();
        let of_codes: Vec<u8> = [0, 0, 1, 1, 2, 2].into_iter().chain(3..=16).collect();
        const H: usize = 256 << 10;
        const OUT: usize = 640 << 10;
        let mut r = Rng(0xA5A5_5A5A_1234_8765);
        let mut real: Vec<u8> = (0..H).map(|_| r.next() as u8).collect();
        real.resize(H + OUT, 0xEE);
        let mut model = real.clone();
        let lits: Vec<u8> = (0..(512 << 10) + 16).map(|_| r.next() as u8).collect();
        let lit_len = lits.len() - 16;
        let mut seen = [0u32; 3];
        let (mut by_after, mut by_ip, mut long2, mut seqs) = (0, 0, 0, 0u64);
        for seed in 0..48u64 {
            let mut r = Rng(0x9E37_79B9_7F4A_7C15 ^ seed.wrapping_mul(0x2545_F491_4F6C_DD1D));
            let (lle, llf) = table(&mut r, 35, &ll_codes);
            let (mle, mlf) = table(&mut r, 52, &ml_codes);
            let (ofe, off) = table(&mut r, 31, &of_codes);
            for stream_at in [0usize, 40] {
                let len = 300 + r.below(200);
                let payload: Vec<u8> = (0..stream_at + len).map(|_| r.next() as u8).collect();
                for window in [64usize << 10, 2 << 20, 8 << 20] {
                    for k in 1..=8isize {
                        let unread0 = 8 * len as isize - k;
                        let after0 = if r.below(3) == 0 {
                            1 + r.below(40) as u32
                        } else {
                            1 << 20
                        };
                        let (s_ll, s_ml, s_of) = (r.below(64), r.below(64), r.below(64));
                        let reps0 = [1 + r.below(8) as u32, 4, 8 + r.below(1000) as u32];
                        let lit0 = r.below(1000);
                        // The model.
                        let s0 = 8 * stream_at as isize;
                        let ip_min = (stream_at as isize - 7).max(PASS_BYTES as isize);
                        let mut u = unread0;
                        let read = |u: &mut isize, n: u8| {
                            *u -= isize::from(n);
                            assert!(s0 + *u >= 0);
                            bits(&payload, (s0 + *u) as usize, u32::from(n))
                        };
                        let (mut sl, mut sm, mut so) = (s_ll, s_ml, s_of);
                        let mut reps = reps0;
                        let (mut op, mut lit, mut after) = (H, lit0, after0);
                        let mut pending = (0, 0, 0);
                        let op_end = H + OUT - 128;
                        let exit = loop {
                            let (lc, lnb, lbase) = llf[sl];
                            let (mc, mnb, mbase) = mlf[sm];
                            let (oc, onb, obase) = off[so];
                            let value = (1u32 << oc) + read(&mut u, oc);
                            let mx = read(&mut u, ML_BITS[mc as usize]);
                            let lx = read(&mut u, LL_BITS[lc as usize]);
                            // Extra bits enough to need the long path's second
                            // refill at some alignment.
                            if LL_BITS[lc as usize] + ML_BITS[mc as usize] + oc > 30 {
                                long2 += 1;
                            }
                            let litlen = LL_BASE[lc as usize] + lx;
                            let matchlen = ML_BASE[mc as usize] + mx;
                            sl = lbase as usize + read(&mut u, lnb) as usize;
                            sm = mbase as usize + read(&mut u, mnb) as usize;
                            so = obase as usize + read(&mut u, onb) as usize;
                            let Ok(offset) = resolve_offset(value, litlen, &mut reps) else {
                                break Exit::Corrupt;
                            };
                            let (n, m, o) = (litlen as usize, matchlen as usize, offset as usize);
                            if lit + n > lit_len || op + n + m > op_end || o > window || op + n < o
                            {
                                pending = (litlen, matchlen, offset);
                                break Exit::Pending;
                            }
                            model[op..op + n].copy_from_slice(&lits[lit..lit + n]);
                            for i in op + n..op + n + m {
                                model[i] = model[i - o];
                            }
                            (op, lit) = (op + n + m, lit + n);
                            seqs += 1;
                            after -= 1;
                            if after == 0 {
                                by_after += 1;
                                break Exit::Stopped;
                            }
                            let ip = stream_at as isize + u.div_euclid(8) - 7;
                            if ip < ip_min {
                                by_ip += 1;
                                break Exit::Stopped;
                            }
                        };
                        // The loop.
                        let mut c = Ctx::new(
                            [lle.as_ptr(), mle.as_ptr(), ofe.as_ptr()],
                            &payload,
                            stream_at,
                            lits.as_ptr() as usize + lit_len,
                            window,
                        );
                        assert!(c.enter(unread0));
                        // SAFETY: inside `real`.
                        c.op = unsafe { real.as_mut_ptr().add(H) };
                        c.base = real.as_ptr() as usize;
                        c.op_end = c.base + op_end;
                        // SAFETY: inside `lits`.
                        c.lit = unsafe { lits.as_ptr().add(lit0) };
                        c.after = after0;
                        (c.ll, c.ml, c.of) = (pack(lle[s_ll]), pack(mle[s_ml]), pack(ofe[s_of]));
                        c.set_reps(reps0);
                        // SAFETY: a full reader inside `payload`; states inside
                        // 64-entry tables (baseline + 2^bits <= 64), logs 6 + 6
                        // + 6 and offset codes 16 at most; `op_end + 64` inside
                        // `real`, `H` initialised bytes below `op`; 16 readable
                        // past the literals' end; reps non-zero.
                        let got = unsafe { run(&mut c) };
                        let what = (seed, stream_at, window, k);
                        assert_eq!(got, exit, "{what:?}");
                        seen[got as usize] += 1;
                        assert_eq!(c.unread_total(), u, "{what:?}");
                        assert_eq!(c.after, after, "{what:?}");
                        assert_eq!(c.op as usize - c.base, op, "{what:?}");
                        assert_eq!(c.lit as usize - lits.as_ptr() as usize, lit, "{what:?}");
                        assert_eq!(
                            (c.ll, c.ml, c.of),
                            (pack(lle[sl]), pack(mle[sm]), pack(ofe[so])),
                            "{what:?}"
                        );
                        if exit != Exit::Corrupt {
                            assert_eq!(c.reps(), reps, "{what:?}");
                        }
                        if exit == Exit::Pending {
                            assert_eq!((c.litlen, c.matchlen, c.offset), pending, "{what:?}");
                        }
                        assert!(real[H..op] == model[H..op], "{what:?}");
                        assert!(real[op_end + 64..].iter().all(|&b| b == 0xEE), "{what:?}");
                        let touched = (op + 2048).min(H + OUT);
                        real[H..touched].fill(0xEE);
                        model[H..touched].fill(0xEE);
                    }
                }
            }
        }
        assert!(
            seen[0] > 100
                && seen[1] > 100
                && seen[2] > 3
                && by_after > 50
                && by_ip > 50
                && long2 > 40,
            "exits {seen:?}, stopped by count {by_after}, by stream {by_ip}, \
             second refills {long2}, sequences {seqs}"
        );
    }

    /// Every code again, with random extra bits and random state bits, against
    /// a model that reads the stream one bit at a time: the order the fields
    /// are read in and where each starts, which the all-zero and all-one
    /// streams of `every_code_decodes_as_the_format_says` cannot tell apart.
    /// The state bits add up to as many as the loop is given (26, or 25
    /// beside offset code 31), so the long path refills whenever it must.
    #[test]
    fn random_bits_for_every_code() {
        use super::{run, Ctx, Exit};
        use crate::compressed::{resolve_offset, LL_BASE, LL_BITS, ML_BASE, ML_BITS};
        use crate::fse::{FseEntry, Kind};
        if !runs() {
            return;
        }
        /// The `n` bits below bit `*at` of `s`, the lowest first, moving `*at`
        /// down past them: the stream is read from its end.
        fn take(s: &[u8], at: &mut usize, n: usize) -> u64 {
            *at -= n;
            (0..n).fold(0, |v, k| {
                let b = *at + k;
                v | u64::from(s[b / 8] >> (b % 8) & 1) << k
            })
        }
        fn entry(code: usize, max: usize, nb: usize, base: usize) -> u32 {
            let e = Kind::of(max).entry(code as u8, nb as u8, base as u16);
            u32::from(e.num_bits) | u32::from(e.symbol) << 8 | u32::from(e.baseline_x4) << 16
        }
        // Entry i has baseline i, so the state the loop moved to reads back
        // from the entry it loaded.
        let tab: Vec<FseEntry> = (0..1024u16)
            .map(|i| FseEntry {
                num_bits: 0,
                symbol: 0,
                baseline_x4: i << 2,
            })
            .collect();
        let mut r = Rng(77);
        let mut out = [0u8; 256];
        let lits = [0u8; 16];
        for i in 0..200_000 {
            // Offset codes from 25 up, a third of the time: most of the long
            // path's refills.
            let of = if r.below(3) == 0 {
                25 + r.below(7)
            } else {
                r.below(32)
            };
            let (ml, ll) = (r.below(53), r.below(36));
            let budget = if of == 31 { 25 } else { 26 };
            let mut nb = [r.below(10), r.below(10), r.below(9)];
            while nb.iter().sum::<usize>() > budget {
                let k = r.below(3);
                nb[k] = nb[k].saturating_sub(1);
            }
            let base = nb.map(|n| r.below(1024 - (1 << n)));
            let stream: [u8; 64] = core::array::from_fn(|_| r.next() as u8);
            let avail = 56 + r.below(8) as isize;
            let unread = 8 * 56 + avail;
            let mut c = Ctx::new(
                [tab.as_ptr(); 3],
                &stream,
                0,
                lits.as_ptr() as usize,
                1 << 20,
            );
            assert!(c.enter(unread));
            (c.op, c.lit) = (out.as_mut_ptr(), lits.as_ptr());
            // Nothing fits: handed back before any match copy.
            c.op_end = out.as_ptr() as usize;
            c.base = c.op_end;
            c.after = 9;
            (c.ll, c.ml, c.of) = (
                entry(ll, 35, nb[0], base[0]),
                entry(ml, 52, nb[1], base[1]),
                entry(of, 31, nb[2], base[2]),
            );
            let mut reps = [
                1 + r.below(1 << 20) as u32,
                1 + r.below(1000) as u32,
                1 + r.below(70_000) as u32,
            ];
            // A newest offset of 1 to 3 at times, so a repeat code can make 0.
            if r.below(4) == 0 {
                reps[0] = 1 + r.below(3) as u32;
            }
            c.set_reps(reps);
            // The model: offset, match and literal extra bits, then the LL,
            // ML and OF states.
            let mut at = unread as usize;
            let value = (1u64 << of) + take(&stream, &mut at, of);
            let mx = take(&stream, &mut at, usize::from(ML_BITS[ml]));
            let lx = take(&stream, &mut at, usize::from(LL_BITS[ll]));
            let mut states = [0u64; 3];
            for t in 0..3 {
                states[t] = base[t] as u64 + take(&stream, &mut at, nb[t]);
            }
            let litlen = LL_BASE[ll] + lx as u32;
            let matchlen = ML_BASE[ml] + mx as u32;
            let want = resolve_offset(value as u32, litlen, &mut reps);
            // SAFETY: a full reader inside `stream`; states inside `tab`
            // (baseline + 2^bits <= 1024); state bits within the budget
            // above; 16 readable bytes at the literals' end; `op_end + 64`
            // inside `out`; reps non-zero.
            let exit = unsafe { run(&mut c) };
            let what = (i, ll, ml, of, nb, avail);
            match want {
                Err(_) => {
                    assert_eq!(exit, Exit::Corrupt, "{what:?}");
                    continue;
                }
                Ok(offset) => {
                    assert_eq!(exit, Exit::Pending, "{what:?}");
                    assert_eq!(
                        (c.litlen, c.matchlen, c.offset, c.reps()),
                        (litlen, matchlen, offset, reps),
                        "{what:?}"
                    );
                }
            }
            assert_eq!(
                [c.ll, c.ml, c.of].map(|e| u64::from(e >> 18)),
                states,
                "{what:?}"
            );
            assert_eq!(c.unread_total(), at as isize, "{what:?}");
            assert!((56..64).contains(&c.avail), "{what:?}");
            assert_eq!(
                (c.op as *const u8, c.lit, c.after),
                (out.as_ptr(), lits.as_ptr(), 9),
                "{what:?}"
            );
        }
    }
}
