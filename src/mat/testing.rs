// SPDX-License-Identifier: LGPL-3.0-or-later
//! Captures built as Kodi lays them out, for tests (feature `test-support`): access units
//! placed in MAT frame bodies, wrapped in type-22 bursts on a 16-bit carrier.

use super::{BODY, HALF, MAT_LEN, MID_POS, PERIOD_BYTES, PERIOD_WORDS, SLOT_BODY, START_CODE, END_POS};
use truehd::process::extract::Extractor;

/// A fixture of `tests/data/truehd/`.
pub fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/tests/data/truehd/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// The access units of a TrueHD stream, as the `truehd` crate's extractor splits them.
pub fn units(stream: &[u8]) -> Vec<Vec<u8>> {
    let mut x = Extractor::default();
    x.push_bytes(stream);
    x.filter_map(|f| f.ok()).map(|f| f.data.to_vec()).collect()
}

/// `n` units spaced evenly, 24 to a frame: unit k at 2 × round(k × SLOT_BODY / 2).
pub fn equal_spacing(n: usize) -> Vec<u64> {
    (0..n).map(|k| 2 * (k as f64 * SLOT_BODY / 2.0).round() as u64).collect()
}

/// One MAT frame to wrap: its body, and which of its codes and flag are right.
#[derive(Clone)]
pub struct Frame {
    pub body: Vec<u8>,
    pub start_ok: bool,
    pub mid_ok: bool,
    pub end_ok: bool,
    pub flag: bool,
}

/// A flat body of `units` at `positions` (or right after the unit before, when that one runs
/// past), cut into frames; `extra`: one empty frame more.
pub fn frames<U: AsRef<[u8]>>(units: &[U], positions: &[u64], extra: bool) -> Vec<Frame> {
    let mut flat = Vec::new();
    for (u, &p) in units.iter().zip(positions) {
        if (flat.len() as u64) < p {
            flat.resize(p as usize, 0);
        }
        flat.extend_from_slice(u.as_ref());
    }
    let mut n = flat.len().div_ceil(BODY);
    if extra {
        n += 1;
    }
    flat.resize(n * BODY, 0);
    flat.chunks(BODY)
        .map(|b| Frame { body: b.to_vec(), start_ok: true, mid_ok: true, end_ok: true, flag: false })
        .collect()
}

/// A burst: sync, Pc, Pd, the payload's bytes big-endian in each word, zeros to `period`
/// bytes; S16_LE.
pub fn burst(pc: u16, pd: u16, payload: &[u8], period: usize) -> Vec<u8> {
    let mut words = vec![0xf872u16, 0x4e1f, pc, pd];
    words.extend(payload.chunks(2).map(|p| u16::from_be_bytes([p[0], *p.get(1).unwrap_or(&0)])));
    if words.len() * 2 < period {
        words.resize(period / 2, 0);
    }
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// Frames wrapped as type-22 bursts: the start code whole, the first 4 bytes of the middle
/// and end codes (the rest zero), one burst per period.
pub fn wrap(frames: &[Frame]) -> Vec<u8> {
    let mut out = Vec::with_capacity(frames.len() * PERIOD_BYTES);
    let mut payload = vec![0u8; MAT_LEN];
    for f in frames {
        payload.fill(0);
        payload[..20].copy_from_slice(&START_CODE);
        if !f.start_ok {
            payload[0] ^= 0xff;
        }
        payload[20..20 + HALF].copy_from_slice(&f.body[..HALF]);
        payload[MID_POS..MID_POS + 4].copy_from_slice(&[0xc3, 0xc1, 0x42, 0x49]);
        if !f.mid_ok {
            payload[MID_POS + 2] ^= 0xff;
        }
        payload[MID_POS + 12..END_POS].copy_from_slice(&f.body[HALF..]);
        payload[END_POS..END_POS + 4].copy_from_slice(&[0xc3, 0xc2, 0xc0, 0xc4]);
        if !f.end_ok {
            payload[END_POS + 3] ^= 0xff;
        }
        let pc = 22 | if f.flag { 0x80 } else { 0 };
        out.extend(burst(pc, MAT_LEN as u16, &payload, PERIOD_BYTES));
    }
    out
}

/// `units` at `positions`, wrapped.
pub fn placed<U: AsRef<[u8]>>(units: &[U], positions: &[u64], extra: bool) -> Vec<u8> {
    wrap(&frames(units, positions, extra))
}

/// One period of a pause burst (Pc 3, Pd 32 bits).
pub fn pause_period() -> Vec<u8> {
    burst(3, 32, &[0; 4], PERIOD_BYTES)
}

/// A golden capture: 4096 frames of 8 zero channels, then the stream's units with their FIFO
/// delay zeroed, `loops` times over, where Kodi's packer places them, and one empty frame.
pub fn golden_capture(stream: &[u8], loops: usize) -> Vec<u8> {
    let one = units(stream);
    let mut all: Vec<Vec<u8>> = one.iter().cycle().take(one.len() * loops).cloned().collect();
    super::timing::zero_fifo(&mut all);
    let pos = super::packer::place_all(&all);
    let mut out = vec![0u8; 4096 * 8 * 2];
    out.extend(placed(&all, &pos, true));
    debug_assert_eq!(PERIOD_WORDS * 2, PERIOD_BYTES);
    out
}
