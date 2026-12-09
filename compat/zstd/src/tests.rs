use super::*;

fn text(n: usize) -> Vec<u8> {
    let words: [&[u8]; 6] = [
        b"parquet ",
        b"arrow ",
        b"column ",
        b"page ",
        b"row group ",
        b"ipc\n",
    ];
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    let mut v = Vec::with_capacity(n + 16);
    while v.len() < n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.extend_from_slice(words[(x % 6) as usize]);
    }
    v.truncate(n);
    v
}

#[test]
fn bulk_round_trip_records_content_size() {
    for n in [0usize, 1, 100, 70_000, 1 << 20] {
        let src = text(n);
        for level in [-7, 0, 1, 3, 19, 22, -200, 99] {
            let mut c = bulk::Compressor::new(level).unwrap();
            let z = c.compress(&src).unwrap();
            assert_eq!(
                zstd_safe::get_frame_content_size(&z).unwrap(),
                Some(n as u64),
                "n={n} level={level}"
            );
            let mut d = bulk::Decompressor::new().unwrap();
            assert_eq!(d.decompress(&z, n).unwrap(), src);
            // libzstd's own decoder reads these frames: rusty_zstd's frames
            // are checked against facebook/zstd in rusty_zstd's own CI.
            assert_eq!(rusty_zstd::decompress(&z).unwrap(), src);
        }
    }
}

#[test]
fn decompress_refuses_to_exceed_capacity() {
    let src = text(10_000);
    let z = bulk::compress(&src, 3).unwrap();
    assert!(bulk::decompress(&z, 9_999).is_err());
    assert_eq!(bulk::decompress(&z, 10_000).unwrap(), src);
}

#[test]
fn content_size_errors_on_garbage() {
    assert!(zstd_safe::get_frame_content_size(b"not a frame").is_err());
}

#[test]
fn streaming_round_trip_and_interop() {
    let src = text(1 << 20);
    let mut e = Encoder::new(Vec::new(), 3).unwrap();
    for chunk in src.chunks(7_777) {
        e.write_all(chunk).unwrap();
    }
    e.flush().unwrap();
    let z = e.finish().unwrap();
    assert_eq!(rusty_zstd::decompress(&z).unwrap(), src);

    let mut out = Vec::new();
    Decoder::new(&z[..]).unwrap().read_to_end(&mut out).unwrap();
    assert_eq!(out, src);

    // Small reads exercise the resumable path.
    let mut d = Decoder::new(&z[..]).unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 333];
    loop {
        let n = d.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        got.extend_from_slice(&buf[..n]);
    }
    assert_eq!(got, src);
}

#[test]
fn decoder_reads_concatenated_frames_and_rejects_truncation() {
    let a = text(5_000);
    let b = text(9_000);
    let mut z = encode_all(&a[..], 1).unwrap();
    z.extend_from_slice(&encode_all(&b[..], 19).unwrap());
    let mut out = Vec::new();
    Decoder::new(&z[..]).unwrap().read_to_end(&mut out).unwrap();
    assert_eq!(out, [a.clone(), b].concat());
    assert_eq!(decode_all(&z[..]).unwrap().len(), 14_000);

    let one = encode_all(&a[..], 3).unwrap();
    let cut = &one[..one.len() - 3];
    let mut sink = Vec::new();
    let err = Decoder::new(cut)
        .unwrap()
        .read_to_end(&mut sink)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
}

#[test]
fn auto_finish_ends_the_frame() {
    let src = text(50_000);
    let mut sink = Vec::new();
    {
        let mut e = Encoder::new(&mut sink, 5).unwrap().auto_finish();
        e.write_all(&src).unwrap();
    }
    assert_eq!(rusty_zstd::decompress(&sink).unwrap(), src);
}

#[test]
fn dictionaries_round_trip() {
    let dict = text(4_096);
    let src = text(2_000);
    let mut c = bulk::Compressor::with_dictionary(3, &dict).unwrap();
    let z = c.compress(&src).unwrap();
    let mut d = bulk::Decompressor::with_dictionary(&dict).unwrap();
    assert_eq!(d.decompress(&z, 2_000).unwrap(), src);
    assert!(d.decompress(&z, 1_999).is_err());

    let mut e = Encoder::with_dictionary(Vec::new(), 3, &dict).unwrap();
    e.write_all(&src).unwrap();
    let z = e.finish().unwrap();
    let mut out = Vec::new();
    Decoder::with_dictionary(&z[..], &dict)
        .unwrap()
        .read_to_end(&mut out)
        .unwrap();
    assert_eq!(out, src);
}

#[test]
fn write_buf_targets() {
    let src = text(3_000);
    let mut c = bulk::Compressor::new(3).unwrap();
    let mut small = [0u8; 4];
    assert!(c.compress_to_buffer(&src, &mut small[..]).is_err());
    let mut v = Vec::with_capacity(zstd_safe::compress_bound(src.len()));
    let n = c.compress_to_buffer(&src, &mut v).unwrap();
    assert_eq!(n, v.len());
    let mut back = vec![0u8; 3_000];
    let m = bulk::Decompressor::new()
        .unwrap()
        .decompress_to_buffer(&v, &mut back[..])
        .unwrap();
    assert_eq!((m, &back[..]), (3_000, &src[..]));
}

#[test]
fn level_helpers() {
    assert!(compression_level_range().contains(&DEFAULT_COMPRESSION_LEVEL));
    assert_eq!(zstd_safe::CLEVEL_DEFAULT, 3);
}
