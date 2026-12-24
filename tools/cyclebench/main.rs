// thread CYCLES, best and median-of-rounds, for a (reference), b, c and C zstd (dll), interleaved in one process
use std::{ffi::c_void, hint::black_box};
extern "system" { fn LoadLibraryA(n: *const u8) -> *mut c_void; fn GetProcAddress(h: *mut c_void, n: *const u8) -> *mut c_void; fn QueryThreadCycleTime(t: *mut c_void, c: *mut u64) -> i32; fn GetCurrentThread() -> *mut c_void; }
fn cyc() -> u64 { let mut c = 0; unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut c) }; c }
type Dec = unsafe extern "C" fn(*mut u8, usize, *const u8, usize) -> usize;
fn main() {
    let secs: f64 = std::env::args().nth(1).map_or(1.5, |s| s.parse().unwrap());
    let cdec: Dec = unsafe { let h = LoadLibraryA(c"E:\\coding\\rusty_zstd\\third_party\\zstd\\extracted\\zstd-v1.5.7-win64\\dll\\libzstd.dll".as_ptr().cast()); assert!(!h.is_null()); std::mem::transmute(GetProcAddress(h, c"ZSTD_decompress".as_ptr().cast())) };
    let d = "frames/";
    let mut cases: Vec<(String, Vec<Vec<u8>>)> = ["dickens.3", "dickens.19", "xml.3", "samba.3", "mozilla.3", "nci.3"].iter().map(|f| (f.to_string(), vec![std::fs::read(format!("{d}{f}")).unwrap()])).collect();
    let xml = a::decompress(&cases[2].1[0]).unwrap();
    for n in [1024usize, 4096] { cases.push((format!("rows {n}"), xml.chunks(n).take(400).map(|x| a::compress_with(x, a::CompressOptions { level: 3, checksum: false }).unwrap()).collect())); }
    println!("{:<11}{:>8}{:>8}{:>8}{:>8} | speed vs a: {:>7}{:>8}{:>8} | share of C: {:>6}{:>7}{:>7}", "cyc/byte", "a", "b", "c", "C", "b", "c", "null", "a", "b", "c");
    let mut g = [0.0f64; 6];
    for (name, zs) in &cases {
        let mut out: Vec<u8> = Vec::with_capacity(4 << 20); let n: usize = zs.iter().map(|z| a::decompress(z).unwrap().len()).sum(); let mut t: [Vec<u64>; 5] = Default::default();
        let s = std::time::Instant::now();
        while s.elapsed().as_secs_f64() < secs || t[0].len() < 20 { for k in [0usize, 1, 2, 3, 4, 4, 3, 2, 1, 0] { let c0 = cyc(); for z in zs { out.clear(); match k { 0 | 4 => { a::decompress_into(&mut out, z).unwrap(); } 1 => { b::decompress_into(&mut out, z).unwrap(); } 2 => { c::decompress_into(&mut out, z).unwrap(); } _ => unsafe { assert!(cdec(out.as_mut_ptr(), 4 << 20, z.as_ptr(), z.len()) < 1 << 40); } } black_box(&out); } t[k].push(cyc() - c0); } }
        let q: Vec<f64> = t.iter_mut().map(|v| { v.sort(); v[v.len() / 50] as f64 / n as f64 }).collect();
        let r = [q[0] / q[1], q[0] / q[2], q[0] / q[4], q[3] / q[0], q[3] / q[1], q[3] / q[2]]; for i in 0..6 { g[i] += r[i].ln() }
        println!("{name:<11}{:>8.3}{:>8.3}{:>8.3}{:>8.3} |            {:>+7.1}{:>+8.1}{:>+8.1} |            {:>6.0}%{:>6.0}%{:>6.0}%", q[0], q[1], q[2], q[3], (r[0] - 1.) * 100., (r[1] - 1.) * 100., (r[2] - 1.) * 100., r[3] * 100., r[4] * 100., r[5] * 100.);
    }
    let k = cases.len() as f64; let e = |x: f64| (x / k).exp(); println!("{:<43} |            {:>+7.1}{:>+8.1}{:>+8.1} |            {:>6.0}%{:>6.0}%{:>6.0}%", "geomean", (e(g[0]) - 1.) * 100., (e(g[1]) - 1.) * 100., (e(g[2]) - 1.) * 100., e(g[3]) * 100., e(g[4]) * 100., e(g[5]) * 100.);
}
