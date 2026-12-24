//! Every decode-side bench arm must decode to the same bytes as the default.
//!
//! The arms are process-global bench hooks (`profile` builds only), so one
//! test flips each in turn and compares against the decode made with every
//! arm at its default. ONE test, on purpose: the harness runs tests on
//! parallel threads, and this file is its own process.
#![cfg(feature = "profile")]

fn text(n: usize) -> Vec<u8> {
    const WORDS: &[&str] = &[
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
        "juliett", "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo",
    ];
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut out = Vec::with_capacity(n + 16);
    while out.len() < n {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        out.extend_from_slice(WORDS[(seed % WORDS.len() as u64) as usize].as_bytes());
        out.push(if seed & 0x30 == 0 { b'\n' } else { b' ' });
    }
    out.truncate(n);
    out
}

#[test]
fn decode_arms_decode_the_same_bytes() {
    type Arm = (&'static str, fn(bool));
    let arms: [Arm; 2] = [
        ("pipeline (D10)", rusty_zstd::set_pipeline_arm),
        ("pipe1 (D11)", rusty_zstd::set_pipe1_arm),
    ];
    let src = text(300_000);
    for level in [1, 3, 9, 19] {
        let frame = rusty_zstd::compress(&src, level).expect("compress");
        assert_eq!(
            rusty_zstd::decompress(&frame).expect("default"),
            src,
            "L{level} default"
        );
        for (name, set) in arms {
            set(true);
            let got = rusty_zstd::decompress(&frame);
            set(false);
            match got {
                Ok(out) => assert!(out == src, "L{level} {name}: wrong bytes"),
                Err(e) => panic!("L{level} {name}: {e:?}"),
            }
        }
    }
}
