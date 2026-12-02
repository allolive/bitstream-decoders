// SPDX-License-Identifier: LGPL-3.0-or-later
//! Where Kodi's MAT packer places each access unit, as a model of the bytes it emits: a test
//! builds a capture exactly as Kodi lays it out from it.
//!
//! Kodi fills frame buffers of 61440 bytes (header, start code, body, middle code, body, a
//! 24-byte end block) and treats every buffer byte as time: 2560 bytes per unit's time. A
//! unit is placed after the previous one by its input timing (or one unit's time across a
//! seamless branch, later by any fall of the FIFO delay), never earlier than the previous
//! unit's footprint allows; codes written in padding take its room.
//!
//! The model holds for streams that start on a major sync, whose units are all at least 10
//! bytes and whose input timing never jumps by more than five frames; Kodi's behaviour
//! outside that is not modelled.

use super::timing::output_timing;
use super::{BUF_HEAD, BUF_LIMIT, BUF_MID, PERIOD_BYTES, is_major};

const PERIOD: i64 = PERIOD_BYTES as i64;
const MID: i64 = 12;
const END_BLOCK: i64 = 24;

/// The packer's state, unit after unit (`place`).
#[derive(Clone, Copy, Debug)]
pub struct Placement {
    /// The buffer being filled, and bytes written in it.
    f: i64,
    c: i64,
    /// The footprint of the unit being written, and of the one before.
    fp: i64,
    prev_fp: i64,
    pad: i64,
    out_count: Option<u16>,
    /// The previous unit's FIFO offset.
    d: i64,
    tick: i64,
    n: u16,
    prev_t: Option<u16>,
    first: bool,
    /// Where the unit's first data byte went in the buffers.
    first_byte: Option<i64>,
}

impl Default for Placement {
    fn default() -> Self {
        Self::new()
    }
}

/// `(o - n) - t` taken up past `t`: the packer's output time offset.
fn offset(o: u16, n: u16, t: u16) -> i64 {
    let mut q = o.wrapping_sub(n) as i64;
    if q < t as i64 {
        q += 65536;
    }
    q - t as i64
}

impl Placement {
    pub fn new() -> Self {
        Self { f: 0, c: 0, fp: 0, prev_fp: 0, pad: 0, out_count: None, d: 0, tick: 64, n: 40, prev_t: None, first: true, first_byte: None }
    }

    fn append(&mut self, s: i64, data: bool) {
        if data && s > 0 && self.first_byte.is_none() {
            self.first_byte = Some(self.f * PERIOD + self.c);
        }
        self.c += s;
        self.fp += s;
    }

    /// Writes `size` bytes (data, or padding), the codes they run into with them; what did
    /// not fit in this buffer (negative: padding a code took more than).
    fn write(&mut self, size: i64, data: bool) -> i64 {
        if self.c >= BUF_LIMIT {
            return size;
        }
        if self.c <= BUF_MID && self.c + size > BUF_MID {
            let b = BUF_MID - self.c;
            self.append(b, data);
            self.append(MID, false);
            let mut rem = size - b;
            if !data {
                rem -= MID;
            }
            if rem > 0 {
                rem = self.write(rem, data);
            }
            rem
        } else if self.c + size >= BUF_LIMIT {
            let b = BUF_LIMIT - self.c;
            self.append(b, data);
            self.append(END_BLOCK, false);
            let mut rem = size - b;
            if !data {
                rem -= END_BLOCK;
            }
            rem
        } else {
            self.append(size, data);
            0
        }
    }

    fn header(&mut self) {
        self.c = BUF_HEAD;
        self.fp += BUF_HEAD;
        if self.pad > 0 {
            if self.pad > BUF_HEAD {
                self.pad -= BUF_HEAD;
                self.fp = 0;
            } else {
                self.fp = BUF_HEAD - self.pad;
                self.pad = 0;
            }
        }
    }

    fn padding(&mut self) {
        let r = self.write(self.pad, false);
        if r >= 0 {
            self.pad = r;
            self.fp = 0;
        } else {
            self.pad = 0;
            self.fp = -r;
        }
    }

    fn emit(&mut self) {
        self.f += 1;
        self.c = 0;
    }

    /// Places unit `u`: the body position (MAT timeline, the first buffer frame 0) of its
    /// first byte.
    pub fn place(&mut self, u: &[u8]) -> u64 {
        let t = super::timing::input_timing(u).unwrap_or(0);
        if is_major(u)
            && let Some(&b) = u.get(8)
        {
            let r = (b >> 4) & 7;
            self.tick = 64 >> r;
            self.n = 40 << r;
        }
        let mut space = 0i64;
        if let Some(oc) = self.out_count.as_mut() {
            *oc = oc.wrapping_add(self.n);
        }
        if let Some((o, _)) = output_timing(u) {
            if self.out_count.is_some_and(|oc| oc != o) {
                self.prev_t = None;
                space = self.n as i64 * self.tick;
                let off = offset(o, self.n, t);
                if self.d >= off {
                    self.pad += (self.d - off) * self.tick;
                }
            }
            self.out_count = Some(o);
        }
        if let Some(tp) = self.prev_t {
            space = t.wrapping_sub(tp) as i64 * self.tick;
        }
        if space < self.prev_fp {
            space = (self.prev_fp + self.tick - 1) / self.tick * self.tick;
        }
        self.pad += space - self.prev_fp;
        if let Some(oc) = self.out_count {
            self.d = offset(oc, self.n, t);
        }
        self.prev_t = Some(t);
        if self.c == 0 {
            self.header();
            if self.first {
                self.fp = 0;
            }
        }
        self.first = false;
        while self.pad > 0 {
            let before = (self.f, self.c, self.pad);
            self.padding();
            if self.c == PERIOD {
                self.emit();
                self.header();
            } else if (self.f, self.c, self.pad) == before {
                // not reached by Kodi's geometry; never spin on it
                break;
            }
        }
        self.first_byte = None;
        let rem = self.write(u.len() as i64, true);
        if rem > 0 || self.c == PERIOD {
            self.emit();
            if rem > 0 {
                self.header();
                let r = self.write(rem, true);
                debug_assert_eq!(r, 0);
            }
        }
        self.prev_fp = self.fp;
        self.fp = 0;
        let x = self.first_byte.unwrap_or(self.f * PERIOD + self.c).max(0) as u64;
        super::timing::from_buffer(x)
    }
}

/// Every unit's body position as Kodi's packer places them.
pub fn place_all<U: AsRef<[u8]>>(units: &[U]) -> Vec<u64> {
    let mut p = Placement::new();
    units.iter().map(|u| p.place(u.as_ref())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mat::testing;
    use crate::mat::timing::{set_input_timing, to_buffer};

    #[test]
    fn kodi_puts_24_units_in_a_mat_frame() {
        let mut units = testing::units(&testing::fixture("fba_2ch.mlp"));
        // input timings exactly 40 apart, no branch
        let t0 = crate::mat::timing::input_timing(&units[0]).unwrap();
        for (k, u) in units.iter_mut().enumerate() {
            set_input_timing(u, t0.wrapping_add(40 * k as u16));
        }
        // one loop: its second major sync's output timing runs on (no branch)
        assert_eq!(output_timing(&units[128]).unwrap().0, output_timing(&units[0]).unwrap().0.wrapping_add(128 * 40));
        let pos = place_all(&units);
        let b0 = to_buffer(pos[0]);
        for (k, &p) in pos.iter().enumerate() {
            let d = to_buffer(p) as i64 - (b0 + k as u64 * 2560) as i64;
            assert!((0..=52).contains(&d), "unit {k}: {d}");
        }
        assert_eq!(pos[0], 0, "the first unit right after the start code");
    }

    #[test]
    fn a_late_unit_is_placed_after_the_footprint() {
        let units = testing::units(&testing::fixture("fba_atmos_obj.mlp"));
        let pos = place_all(&units);
        for k in 1..pos.len() {
            assert!(pos[k] >= pos[k - 1] + units[k - 1].len() as u64, "unit {k} overlaps");
        }
    }

    #[test]
    fn placement_never_spins_on_wild_timings() {
        let mut units = testing::units(&testing::fixture("fba_2ch.mlp"));
        for (k, u) in units.iter_mut().enumerate() {
            set_input_timing(u, (k as u16).wrapping_mul(7919));
        }
        let pos = place_all(&units);
        assert_eq!(pos.len(), units.len());
    }
}
