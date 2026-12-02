// SPDX-License-Identifier: LGPL-3.0-or-later
//! The DTS unwrapper on noise full of burst headers.

use bitstream_decoders::dts::spdif::Unwrapper;
use bitstream_decoders::iec;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() % n as u64) as usize }
    }
}

fn iters(default: usize) -> usize {
    std::env::var("FUZZ_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// Noise full of burst headers of every DTS type and length, in pieces of any
/// size: no panic and no hang (what it holds is bounded in its unit tests).
#[test]
fn the_unwrapper_holds_a_burst_at_most_on_noise() {
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    let mut u = Unwrapper::default();
    for _ in 0..iters(2000) {
        let mut words: Vec<u16> = (0..1 + r.below(5000)).map(|_| r.next() as u16).collect();
        for at in (0..words.len().saturating_sub(4)).step_by(61) {
            let pc = [11u16, 12, 13, 17, 17 | 5 << 8, 17 | 4 << 8][r.below(6)];
            words[at..at + 4].copy_from_slice(&[iec::SYNC_A, iec::SYNC_B, pc, r.next() as u16]);
        }
        u.push_s16le(&words.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>());
        while u.next_burst().is_some() {}
    }
    assert!(u.oversize > 0 && u.bursts > 0);
}
