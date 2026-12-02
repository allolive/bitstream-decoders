// SPDX-License-Identifier: LGPL-3.0-or-later
//! What a TrueHD access unit says of its timing, and where MAT body positions lie in Kodi's
//! frame buffers.
//!
//! A unit's input timing (its bytes 2..3) counts samples at the stream's rate; a major sync
//! with a restart header gives the output timing too. Their difference, less a unit, is the
//! FIFO delay the stream declares; TrueHD's buffer model keeps it within 75 ms.

use super::{BODY, BUF_HEAD, BUF_MID, BUF_LIMIT, HALF, MAJOR_SIG, PERIOD_BYTES, be16};

/// A reader of bits, most significant first; `None` past the end.
struct Bits<'a> {
    b: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn read(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = *self.b.get(self.at / 8)?;
            v = (v << 1) | ((byte >> (7 - self.at % 8)) & 1) as u32;
            self.at += 1;
        }
        Some(v)
    }
    fn skip(&mut self, n: usize) -> Option<()> {
        let end = self.at.checked_add(n)?;
        if end > self.b.len() * 8 {
            return None;
        }
        self.at = end;
        Some(())
    }
}

/// The ratebits of a major sync unit (its byte 8, high nibble).
fn ratebits(u: &[u8]) -> Option<u8> {
    (u.get(4..8)? == MAJOR_SIG).then(|| u.get(8).map(|b| b >> 4)).flatten()
}

/// The sample rate a major sync unit declares.
pub fn rate(u: &[u8]) -> Option<u32> {
    ratebits(u).map(|r| (if r & 8 != 0 { 44100 } else { 48000 }) << (r & 7))
}

/// Samples per unit a major sync unit declares (40 at 48 and 44.1 kHz).
pub fn samples_per_unit(u: &[u8]) -> Option<u16> {
    ratebits(u).map(|r| 40 << (r & 7))
}

/// Kodi's frame buffer bytes per sample of a major sync unit's stream (2560 per unit at every
/// rate).
pub fn tick(u: &[u8]) -> Option<i64> {
    ratebits(u).map(|r| 64 >> (r & 7))
}

/// A unit's input timing (bytes 2..3), if it has the bytes.
pub fn input_timing(u: &[u8]) -> Option<u16> {
    (u.len() >= 4).then(|| be16(u, 2))
}

/// A major sync unit's output timing and samples per unit, read from the restart header of
/// its first substream; none when the unit is no major sync, has no block or restart header
/// there, or is too short for them.
pub fn output_timing(u: &[u8]) -> Option<(u16, u16)> {
    if u.len() < 32 || u[4..8] != MAJOR_SIG {
        return None;
    }
    let h = if u[29] & 1 != 0 { 30 + 2 * (u[30] >> 4) as usize } else { 28 };
    let mut b = Bits { b: &u[4..], at: 0 };
    b.skip(32)?;
    let rb = b.read(4)?;
    b.skip(92)?;
    let substreams = b.read(4)?;
    b.skip(4 + (h - 17) * 8)?;
    for _ in 0..substreams {
        let extra = b.read(1)?;
        b.skip(15)?;
        if extra != 0 {
            b.skip(16)?;
        }
    }
    if b.read(1)? == 0 || b.read(1)? == 0 {
        return None;
    }
    b.skip(14)?;
    let o = b.read(16)? as u16;
    Some((o, 40 << (rb & 7)))
}

/// `ceil(a / b)`.
fn ceil_div(a: u64, b: u64) -> u64 {
    a.div_ceil(b)
}

/// TrueHD's samples in 75 ms at `fs`.
pub fn samples75(fs: u32) -> u64 {
    ceil_div(3 * fs as u64, 40)
}

/// The FIFO delay of a unit, samples: output timing `o` less a unit of `n` samples less input
/// timing `t`, modulo 2^16.
pub fn fifo_delay(o: u16, n: u16, t: u16) -> u16 {
    o.wrapping_sub(n).wrapping_sub(t)
}

/// The FIFO delay at rate `fs`, bounded by what TrueHD allows, in 48 kHz frames rounded up.
pub fn delay_frames(o: u16, n: u16, t: u16, fs: u32) -> u64 {
    if fs == 0 {
        return 0;
    }
    let d = (fifo_delay(o, n, t) as u64).min(samples75(fs).saturating_sub(n as u64));
    ceil_div(d * 48000, fs as u64)
}

/// Where body position `p` lies among Kodi's frame buffers (61440 bytes each, codes and
/// header counted).
pub fn to_buffer(p: u64) -> u64 {
    let (k, r) = (p / BODY as u64, p % BODY as u64);
    let skip = if r < HALF as u64 { BUF_HEAD } else { BUF_HEAD + 12 } as u64;
    k * PERIOD_BYTES as u64 + r + skip
}

/// The body position of buffer position `x`, which must lie in a body byte.
pub fn from_buffer(x: u64) -> u64 {
    let (k, r) = (x / PERIOD_BYTES as u64, x % PERIOD_BYTES as u64);
    let skip = if r < BUF_MID as u64 { BUF_HEAD } else { BUF_HEAD + 12 } as u64;
    k * BODY as u64 + r - skip
}

/// The buffer bytes a unit at body position `p` of `len` bytes took: from its first to its
/// last byte, codes between them counted, and the end block when its last byte reaches the
/// limit.
pub fn footprint(p: u64, len: usize) -> u64 {
    let e = to_buffer(p + len.max(1) as u64 - 1) + 1;
    let s = e - to_buffer(p);
    if e % PERIOD_BYTES as u64 == BUF_LIMIT as u64 { s + 24 } else { s }
}

/// Unit `u` with input timing `t`, its check nibble kept right.
pub fn set_input_timing(u: &mut [u8], t: u16) {
    if u.len() < 4 {
        return;
    }
    let d = be16(u, 2) ^ t;
    let x = ((d >> 12) ^ (d >> 8) ^ (d >> 4) ^ d) & 0xf;
    u[0] ^= (x as u8) << 4;
    u[2..4].copy_from_slice(&t.to_be_bytes());
}

/// Units with a FIFO delay of 0: each one's input timing set from the output timing the last
/// major sync gave, counted on by a unit each. Units before the first output timing stay.
pub fn zero_fifo<U: AsMut<[u8]>>(units: &mut [U]) {
    let (mut current, mut n): (Option<u16>, u16) = (None, 40);
    for u in units {
        let u = u.as_mut();
        if let Some((o, m)) = output_timing(u) {
            current = Some(o);
            n = m;
        } else if let Some(c) = current.as_mut() {
            *c = c.wrapping_add(n);
        }
        if let Some(c) = current {
            set_input_timing(u, c.wrapping_sub(n));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mat::testing;

    #[test]
    fn a_major_sync_tells_its_output_timing() {
        let u = testing::units(&testing::fixture("fba_2ch.mlp"));
        assert_eq!(output_timing(&u[0]), Some((15360, 40)));
        assert_eq!(output_timing(&u[128]), Some((20480, 40)));
        assert_eq!(output_timing(&u[1]), None);
        let u = testing::units(&testing::fixture("fba_176k.mlp"));
        assert_eq!(output_timing(&u[0]), Some((20480, 160)));
        assert_eq!(rate(&u[0]), Some(176400));
        assert_eq!(tick(&u[0]), Some(16));
    }

    #[test]
    fn a_truncated_major_sync_has_no_output_timing() {
        let u = testing::units(&testing::fixture("fba_atmos_obj.mlp"));
        let full = output_timing(&u[0]).unwrap();
        for n in 0..u[0].len() {
            let r = output_timing(&u[0][..n]);
            assert!(r.is_none() || r == Some(full), "{n} bytes");
        }
    }

    #[test]
    fn samples75_is_truehds_buffer_model() {
        for (fs, s) in [(48000, 3600), (44100, 3308), (176400, 13230), (192000, 14400)] {
            assert_eq!(samples75(fs), s);
            assert_eq!(samples75(fs), crate::thd::samples_per_75ms(fs) as u64);
        }
        assert_eq!(delay_frames(1000, 40, 0, 48000), 960);
        assert_eq!(delay_frames(0, 40, 0, 48000), 3560, "bounded by 75 ms less a unit");
        assert_eq!(delay_frames(200, 40, 0, 44100), 175);
    }

    #[test]
    fn buffer_positions_skip_the_codes() {
        assert_eq!(to_buffer(0), 28);
        assert_eq!(to_buffer(30687), 30715);
        assert_eq!(to_buffer(30688), 30728);
        assert_eq!(to_buffer(61375), 61415);
        assert_eq!(to_buffer(61376), 61440 + 28);
        for p in [0, 5, 30687, 30688, 61375, 61376, 1_000_000] {
            assert_eq!(from_buffer(to_buffer(p)), p);
        }
        assert_eq!(footprint(0, 0), 1);
        assert_eq!(footprint(30680, 16), 16 + 12);
        assert_eq!(footprint(61370, 6), 6 + 24, "reaches the limit: the end block too");
    }

    #[test]
    fn a_new_input_timing_keeps_the_check_nibble() {
        let units = testing::units(&testing::fixture("fba_2ch.mlp"));
        let nibbles = |u: &[u8]| u[..4].iter().fold(0u8, |a, b| a ^ (b >> 4) ^ (b & 15));
        for (k, u) in units.iter().enumerate().take(20) {
            let mut v = u.clone();
            let before = nibbles(&v);
            set_input_timing(&mut v, 0xbeef ^ k as u16);
            assert_eq!(input_timing(&v), Some(0xbeef ^ k as u16));
            assert_eq!(nibbles(&v), before);
        }
    }

    #[test]
    fn zero_fifo_gives_every_unit_a_delay_of_0() {
        let mut units = testing::units(&testing::fixture("fba_2ch.mlp"));
        zero_fifo(&mut units);
        let mut cur = None;
        for u in &units {
            let (o, n) = output_timing(u).unwrap_or_else(|| (cur.unwrap_or(0u16).wrapping_add(40), 40));
            cur = Some(o);
            assert_eq!(fifo_delay(o, n, input_timing(u).unwrap()), 0);
        }
    }
}
