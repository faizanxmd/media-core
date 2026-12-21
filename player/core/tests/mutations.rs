//! Bounded, reproducible mutation smoke test. CI rotates the seed and runs a longer pass.
use coreplayer::{
    codec::{dovi, nal},
    media::Codec,
    subtitle::file,
};

#[test]
fn parser_mutations() {
    let mut seed = std::env::var("MEDIA_TEST_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(13579u64);
    let cases = std::env::var("MEDIA_TEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(128usize);
    eprintln!("parser mutations seed={seed} cases={cases}");
    let seeds: &[&[u8]] = &[
        include_bytes!("data/dovi-p7.rpu"),
        b"WEBVTT\n\n00:01.000 --> 00:02.000\nhello",
        b"[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,,,,,,,hi",
        b"\x01\x64\x00\x1f\xff\xe1\x00\x02\x67\x64\x01\x00\x01\x68",
    ];
    for i in 0..cases {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let source = seeds[i % seeds.len()];
        let mut data = source[..source.len().min(4096)].to_vec();
        let at = (seed >> 32) as usize % data.len();
        if (seed >> 16) & 7 == 0 {
            data.truncate(at)
        } else {
            data[at] ^= 1 << ((seed >> 24) % 8)
        }
        let _ = nal::parse_avcc(&data);
        let _ = nal::parse_hvcc(&data);
        let _ = dovi::convert_rpu(&data, &mut None);
        for codec in [Codec::Srt, Codec::Ass] {
            let cues = file::parse(&data, &codec);
            assert!(cues.iter().all(|c| c.end > c.start));
            assert!(cues.windows(2).all(|w| w[0].start <= w[1].start));
        }
    }
}
