//! A reused decompressor must decode a dictionary's treeless literals with the
//! dictionary's tree, whatever large table the frame before left behind.
#![cfg(feature = "std")]
use rusty_zstd::*;

fn letters(x: &mut u64, n: usize, flip: bool) -> Vec<u8> {
    let mut next = || {
        *x ^= *x << 13;
        *x ^= *x >> 7;
        *x ^= *x << 17;
        *x >> 40
    };
    (0..n)
        .map(|_| {
            let v = (next() % 26).min(next() % 26) as u8;
            if flip {
                b'z' - v
            } else {
                b'a' + v
            }
        })
        .collect()
}

#[test]
fn a_dictionarys_tree_is_not_the_last_frames() {
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    let samples: Vec<Vec<u8>> = (0..200).map(|_| letters(&mut x, 1000, false)).collect();
    let refs: Vec<&[u8]> = samples.iter().map(|s| &s[..]).collect();
    let dict = Dictionary::from_bytes(&train(&refs, Default::default()).unwrap()).unwrap();
    // Its own tree, large enough for the wide table.
    let (a, b) = (letters(&mut x, 60_000, true), letters(&mut x, 7_000, false));
    let za = compress_using_dict(&a, &dict, 1).unwrap();
    let zb = compress_using_dict(&b, &dict, 1).unwrap();
    let flags = usize::from(zb[4]);
    let single = flags >> 5 & 1;
    let h = 5 + (1 - single) + [0, 1, 2, 4][flags & 3] + [single, 2, 4, 8][flags >> 6];
    assert_eq!((zb[h] >> 1 & 3, zb[h + 3] & 3), (2, 3), "treeless literals");

    // One-shot calls keep a small decoder's memory from one to the next.
    let small = letters(&mut x, 20_000, true);
    let zs = compress_using_dict(&small, &dict, 1).unwrap();
    for _ in 0..3 {
        assert!(decompress_using_dict(&zs, &dict).unwrap() == small);
        assert!(decompress_using_dict(&zb, &dict).unwrap() == b);
        assert!(decompress(&zb).is_err(), "no dictionary, no tree");
    }

    let both = [&za[..], &zb[..]].concat();
    let want = [&a[..], &b[..]].concat();
    let one_shot = decompress_using_dict(&both, &dict);
    let mut d = Decompressor::new();
    d.set_dictionary(dict);
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let mut i = 0;
    let streamed = loop {
        match d.stream(&both[i..], &mut buf, true) {
            Err(e) => break Err(e),
            Ok(s) => {
                i += s.input_consumed;
                out.extend_from_slice(&buf[..s.output_produced]);
                if s.input_consumed == 0 && s.output_produced == 0 {
                    break Ok(());
                }
            }
        }
    };
    let verdict = |ok: bool, same: bool| {
        if !ok {
            "ERROR"
        } else if same {
            "right"
        } else {
            "WRONG BYTES"
        }
    };
    let one = verdict(
        one_shot.is_ok(),
        one_shot.as_ref().is_ok_and(|o| *o == want),
    );
    let st = verdict(streamed.is_ok(), out == want);
    println!("two frames, one call: {one}; streamed: {st}");
    assert_eq!((one, st), ("right", "right"));
}
