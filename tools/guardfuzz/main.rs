// Every allocation of 64 bytes or more sits against an inaccessible page: after it (mode 0) or before it (mode 1).
use std::alloc::{GlobalAlloc, Layout, System}; use std::cell::Cell; use std::ffi::c_void;
extern "system" { fn VirtualAlloc(a: *mut c_void, n: usize, t: u32, p: u32) -> *mut c_void; fn VirtualFree(a: *mut c_void, n: usize, t: u32) -> i32; }
thread_local! { static MODE: Cell<u8> = const { Cell::new(9) }; }
struct G;
unsafe impl GlobalAlloc for G {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let m = MODE.get(); if m == 9 { let p = System.alloc(Layout::from_size_align_unchecked(l.size() + 32, 32)); if p.is_null() { return p } *(p as *mut usize) = 0; return p.add(32); }
        let body = (l.size() + 32 + 4095) & !4095; let r = VirtualAlloc(std::ptr::null_mut(), body + 3 * 4096, 0x2000, 1) as *mut u8; if r.is_null() { return r }
        // [header page][guard][body][guard]
        if VirtualAlloc(r.cast(), 4096, 0x1000, 4).is_null() || VirtualAlloc(r.add(8192).cast(), body, 0x1000, 4).is_null() { return std::ptr::null_mut() }
        std::ptr::write_bytes(r.add(8192), 0xAA, body);
        let p = if m == 0 { ((r as usize + 8192 + body - l.size()) & !(l.align() - 1)) as *mut u8 } else { r.add(8192) };
        LIVE.with(|v| (*v.get()).push((p as usize, r as usize))); p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        let hit = LIVE.try_with(|v| { let v = &mut *v.get(); v.iter().rposition(|e| e.0 == p as usize).map(|i| v.swap_remove(i).1) }).ok().flatten();
        match hit { Some(r) => { VirtualFree(r as *mut c_void, 0, 0x8000); } None => System.dealloc(p.sub(32), Layout::from_size_align_unchecked(l.size() + 32, 32)) }
    }
}
struct Small { n: usize, a: [(usize, usize); 512] } impl Small { fn push(&mut self, e: (usize, usize)) { assert!(self.n < 512); self.a[self.n] = e; self.n += 1; } fn iter(&self) -> std::slice::Iter<'_, (usize, usize)> { self.a[..self.n].iter() } fn swap_remove(&mut self, i: usize) -> (usize, usize) { let e = self.a[i]; self.n -= 1; self.a[i] = self.a[self.n]; e } }
thread_local! { static LIVE: std::cell::UnsafeCell<Small> = const { std::cell::UnsafeCell::new(Small { n: 0, a: [(0, 0); 512] }) }; }
#[global_allocator] static A: G = G;
fn main() {
    let secs: u64 = std::env::args().nth(1).unwrap().parse().unwrap(); let root = "E:/coding/rusty_zstd/corpora/data/silesia/";
    let xml = std::fs::read(format!("{root}xml")).unwrap(); let hist = xml[..30_000].to_vec(); let dict = new::Dictionary::raw(hist.clone());
    let mut frames: Vec<(bool, Vec<u8>)> = vec![];
    for f in ["dickens", "xml", "samba", "mozilla", "nci", "x-ray"] { let s = std::fs::read(format!("{root}{f}")).unwrap(); for (n, l) in [(1500, 3), (9000, 1), (40_000, 3), (40_000, 19), (200_000, 5)] { frames.push((false, new::compress(&s[50_000..50_000 + n], l).unwrap())); frames.push((true, new::compress_using_dict(&[&hist[3000..9000], &s[50_000..50_000 + n]].concat(), &dict, l).unwrap())); } }
    if std::env::args().nth(2).is_some() { MODE.set(0); let v = vec![1u8; 100]; MODE.set(9); println!("reading one byte past a buffer on purpose"); unsafe { std::hint::black_box(std::ptr::read_volatile(v.as_ptr().add(100))) }; println!("NOT CAUGHT"); return }
    let h: Vec<_> = (0..6u64).map(|t| { let (frames, dict) = (frames.clone(), dict.clone()); std::thread::spawn(move || { let mut x = 0xD1B54A32D192ED03u64.wrapping_mul(t + 1); let mut r = move || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x };
        let o = new::DecompressOptions { force_ignore_checksum: true, ..Default::default() }; let (s, mut n, mut ok) = (std::time::Instant::now(), 0u64, 0u64); let mut buf = vec![0u8; 5000];
        while s.elapsed().as_secs() < secs { let (d, z) = &frames[(r() % frames.len() as u64) as usize]; let mut z = z.clone(); for _ in 0..r() % 4 { let i = (r() % z.len() as u64) as usize; if r() % 2 == 0 { z[i] ^= 1 << (r() % 8) } else { z[i] = r() as u8 } }
            MODE.set((n % 2) as u8); let tight = z.clone().into_boxed_slice();
            let good = if *d { new::decompress_using_dict_with(&tight, &dict, o).is_ok() } else if n % 3 == 0 { let mut dc = new::Decompressor::with_options(o); dc.stream(&tight, &mut buf, true).is_ok() } else { new::decompress_with_limit(&tight, o, 1 << 20).is_ok() };
            drop(tight); MODE.set(9); n += 1; ok += good as u64; } (n, ok) }) }).collect();
    let t = h.into_iter().map(|h| h.join().unwrap()).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1)); println!("{} frames decoded between guard pages, {} accepted, no stray access", t.0, t.1);
}
