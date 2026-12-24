// Output buffers at LOW addresses (from 16 MiB up) and offsets larger than the address: a match source that wraps below zero must be refused, not read.
use std::alloc::{GlobalAlloc, Layout, System}; use std::ffi::c_void; use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::*};
extern "system" { fn VirtualAlloc(a: *mut c_void, n: usize, t: u32, p: u32) -> *mut c_void; }
static ON: AtomicBool = AtomicBool::new(false); static AT: AtomicUsize = AtomicUsize::new(0); static GOT: AtomicUsize = AtomicUsize::new(0);
struct G;
unsafe impl GlobalAlloc for G {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if ON.load(Relaxed) && l.size() >= 100_000 { let mut a = 0x0100_0000usize; while a < 0x3000_0000 { let p = VirtualAlloc(a as *mut c_void, l.size(), 0x3000, 4) as *mut u8; if !p.is_null() { AT.fetch_max(p as usize, Relaxed); GOT.fetch_add(1, Relaxed); return p } a += 0x10000; } }
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) { if (p as usize) >= 0x3000_0000 || l.size() < 100_000 { System.dealloc(p, l) } } // low ones are kept: a few hundred, freed at exit
}
#[global_allocator] static A: G = G;
fn main() {
    let mut x = 0x9E3779B97F4A7C15u64; let mut r = move || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x }; let (mut n, mut bad) = (0, 0);
    for of in 20u8..=27 { for (ll, ml) in [(0u8, 0u8), (1, 0), (1, 20), (0, 40)] { for _ in 0..6 {
        let mut body = vec![250 << 3 | 1, b'x', 100, 0x54, ll, of, ml]; body[0] = 31 << 3 | 1; for _ in 0..900 { body.push(r() as u8 | 1); }
        let mut z = vec![0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x88]; z.extend_from_slice(&((body.len() as u32) << 3 | 2 << 1 | 1).to_le_bytes()[..3]); z.extend_from_slice(&body);
        ON.store(true, Relaxed); let a = new::decompress_with_limit(&z, new::DecompressOptions::default(), 1 << 20); ON.store(false, Relaxed); n += 1; bad += a.is_err() as u32; } } }
    println!("{n} hostile frames, {bad} refused; {} low buffers, highest at {:#x}", GOT.load(Relaxed), AT.load(Relaxed)); assert!(n == bad && GOT.load(Relaxed) > 0);
}
