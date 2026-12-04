// SPDX-License-Identifier: LGPL-3.0-or-later
//! The carrier (interleaved S16_LE words), its IEC 61937 bursts, the MAT frames among them,
//! and the TrueHD access units in the frames' bodies.
//!
//! Every MAT frame seen, kept or dropped, takes `BODY` bytes of a timeline that starts at 0
//! when the unwrapper is made; a unit's position is where its first byte lies on it. A frame
//! with its error flag set or a code out of place is dropped: what the body held goes with it
//! (a loss), and units are looked for again from the next major sync.
//!
//! All bursts of a push are taken before any unit is handed out, so a good frame followed by
//! a bad one in the same push gives none of its units.

use super::{BODY, BODY_HOLD_MAX, END_POS, HALF, MAJOR_SIG, MAT_LEN, MID_POS, START_LEN, TYPE_MAT, be16};

/// Counts kept since the unwrapper was made.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// MAT frames seen (kept or dropped).
    pub frames: u64,
    /// MAT frames dropped (error flag, or a code out of place).
    pub bad_frames: u64,
    /// Bursts of another type, or of type 22 with another length: skipped by their length.
    pub undecodable: u64,
    /// Times the unit stream was lost (each a search for the next major sync).
    pub losses: u64,
}

/// A unit handed out, borrowed from the unwrapper until the next call.
#[derive(Clone, Copy, Debug)]
pub struct Unit<'a> {
    pub bytes: &'a [u8],
    /// Where its first byte lies on the body timeline.
    pub position: u64,
    /// Units were lost since the last unit handed out.
    pub resynced: bool,
}

/// A burst header: where its sync is, Pc, Pd, and one past its last word.
struct Burst {
    at: usize,
    pc: u16,
    pd: u16,
    end: usize,
}

/// The payload's length in bytes: Pd counts bytes for types 21, 22 and 17, bits otherwise.
fn payload_bytes(pc: u16, pd: u16) -> usize {
    match pc & 0x7f {
        21 | 22 | 17 => pd as usize,
        _ => (pd as usize).div_ceil(8),
    }
}

/// The next burst header in `words` from `from`, or where to keep the words from (a sync may
/// straddle the end).
fn next_burst(words: &[u16], from: usize) -> Result<Burst, usize> {
    let Some(at) = (from..words.len().saturating_sub(1)).find(|&i| words[i] == SYNC1 && words[i + 1] == SYNC2) else {
        return Err(words.len().saturating_sub(1).max(from.min(words.len())));
    };
    if at + 4 > words.len() {
        return Err(at);
    }
    let (pc, pd) = (words[at + 2], words[at + 3]);
    Ok(Burst { at, pc, pd, end: at + 4 + payload_bytes(pc, pd).div_ceil(2) })
}

const SYNC1: u16 = 0xf872;
const SYNC2: u16 = 0x4e1f;

pub struct Unwrapper {
    /// Carrier words not consumed yet.
    words: Vec<u16>,
    /// Body bytes held, from timeline position `held_pos`, read from `read`.
    held: Vec<u8>,
    held_pos: u64,
    read: usize,
    seeking: bool,
    /// The timeline position of the next MAT frame.
    timeline: u64,
    counts: Counts,
    /// `counts.losses` when the last unit was handed out.
    reported: u64,
}

impl Default for Unwrapper {
    fn default() -> Self {
        Self::new()
    }
}

impl Unwrapper {
    pub fn new() -> Self {
        Self {
            words: Vec::new(),
            held: Vec::new(),
            held_pos: 0,
            read: 0,
            seeking: true,
            timeline: 0,
            counts: Counts::default(),
            reported: 0,
        }
    }

    pub fn counts(&self) -> Counts {
        self.counts
    }

    /// Captured bytes (S16_LE words, any number of channels): every burst they complete is
    /// taken. A capture is whole words: an odd byte at the end is let go, never joined to the
    /// next push.
    pub fn push(&mut self, bytes: &[u8]) {
        let (pairs, _odd) = bytes.as_chunks::<2>();
        self.words.extend(pairs.iter().map(|&p| u16::from_le_bytes(p)));
        self.scan();
    }

    /// Every burst the words complete, taken; the words from where one may still start kept.
    fn scan(&mut self) {
        let words = std::mem::take(&mut self.words);
        let mut from = 0;
        let keep = loop {
            match next_burst(&words, from) {
                Err(k) => break k,
                Ok(b) if b.end > words.len() => break b.at,
                Ok(b) => {
                    self.burst(&words, &b);
                    from = b.end;
                }
            }
        };
        self.words = words;
        self.words.drain(..keep.min(self.words.len()));
    }

    fn burst(&mut self, words: &[u16], b: &Burst) {
        let kind = b.pc & 0x7f;
        if kind == TYPE_MAT && b.pd as usize == MAT_LEN {
            self.frame(&words[b.at + 4..b.end], b.pc & 0x80 != 0);
        } else if kind != 0 && kind != 3 {
            self.counts.undecodable += 1;
        }
    }

    /// A MAT frame's payload words.
    fn frame(&mut self, w: &[u16], flagged: bool) {
        self.counts.frames += 1;
        let at = self.timeline;
        self.timeline += BODY as u64;
        let word = |byte: usize| w[byte / 2];
        let good = !flagged
            && (word(0), word(2)) == (0x079e, 0x0003)
            && (word(MID_POS), word(MID_POS + 2)) == (0xc3c1, 0x4249)
            && (word(END_POS), word(END_POS + 2)) == (0xc3c2, 0xc0c4);
        if !good {
            self.counts.bad_frames += 1;
            self.lose();
            return;
        }
        if self.read > 0 {
            self.held.drain(..self.read);
            self.held_pos += self.read as u64;
            self.read = 0;
        }
        if self.held.is_empty() {
            self.held_pos = at;
        }
        debug_assert_eq!(self.held_pos + self.held.len() as u64, at);
        let first = START_LEN / 2..(START_LEN + HALF) / 2;
        let second = (MID_POS + super::MID_LEN) / 2..END_POS / 2;
        self.held.extend(w[first].iter().chain(&w[second]).flat_map(|x| x.to_be_bytes()));
    }

    fn seek(&mut self) {
        if !self.seeking {
            self.seeking = true;
            self.counts.losses += 1;
        }
    }

    /// What the body holds goes, and units are looked for from the next major sync.
    fn lose(&mut self) {
        self.held.clear();
        self.read = 0;
        self.seek();
    }

    /// A gap in the capture: the carrier words held go, and the body with them (a loss). The
    /// timeline goes on from where it was.
    pub fn reset(&mut self) {
        self.words.clear();
        self.lose();
    }

    /// The carrier cut between whole bursts (a sync engine's re-land: pause bursts put in
    /// there, or whole bursts left out), every burst before the cut pushed and its units taken.
    /// Whether a unit was begun and not ended before it (Kodi's packer runs a frame's last
    /// unit on into the next frame). `continues`: the next MAT frame is the one after the last
    /// (nothing left out): the unit is kept, to be ended by it. Else that frame is another one,
    /// whose first bytes end a unit never seen: the part held goes, nothing of it is joined to
    /// what follows, and units are looked for again from the next major sync, not as a loss
    /// (no `resynced`: the cut is the caller's).
    pub fn cut(&mut self, continues: bool) -> bool {
        let len = self.held.len();
        let mut at = self.read;
        while at + 2 <= len && self.held[at] == 0 && self.held[at + 1] == 0 {
            at += 2;
        }
        let part = match len - at {
            0 => false,
            1 => self.held[at] != 0,
            _ => {
                let n = (be16(&self.held, at) & 0x0fff) as usize * 2;
                n >= 4 && at + n > len
            }
        };
        if part && !continues {
            self.read = len;
            self.seeking = true;
        }
        part
    }

    /// The next whole unit in what was pushed, or none until more is.
    pub fn next_unit(&mut self) -> Option<Unit<'_>> {
        if self.held.len() - self.read > BODY_HOLD_MAX {
            self.lose();
        }
        loop {
            let len = self.held.len();
            if self.seeking {
                let from = self.read + 4;
                let found = (from..len.saturating_sub(3)).find(|&s| self.held[s..s + 4] == MAJOR_SIG);
                match found {
                    Some(s) => {
                        self.read = s - 4;
                        self.seeking = false;
                    }
                    None => {
                        self.read = self.read.max(len.saturating_sub(7));
                        return None;
                    }
                }
            }
            while self.read + 2 <= len && self.held[self.read] == 0 && self.held[self.read + 1] == 0 {
                self.read += 2;
            }
            if len - self.read < 2 {
                return None;
            }
            let n = (be16(&self.held, self.read) & 0x0fff) as usize * 2;
            if n < 4 {
                self.read += 2;
                self.seek();
                continue;
            }
            if self.read + n > len {
                return None;
            }
            let resynced = self.counts.losses != self.reported;
            self.reported = self.counts.losses;
            let at = self.read;
            self.read += n;
            return Some(Unit { bytes: &self.held[at..at + n], position: self.held_pos + at as u64, resynced });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mat::testing::{self, Frame};

    fn units_of(name: &str) -> Vec<Vec<u8>> {
        testing::units(&testing::fixture(name))
    }

    fn all(u: &mut Unwrapper) -> Vec<(Vec<u8>, u64, bool)> {
        let mut out = Vec::new();
        while let Some(x) = u.next_unit() {
            out.push((x.bytes.to_vec(), x.position, x.resynced));
        }
        out
    }

    fn read_in(capture: &[u8], size: usize) -> (Unwrapper, Vec<(Vec<u8>, u64, bool)>) {
        let mut u = Unwrapper::new();
        let mut out = Vec::new();
        for c in capture.chunks(size.max(1)) {
            u.push(c);
            out.extend(all(&mut u));
        }
        (u, out)
    }

    #[test]
    fn units_straddling_frames_come_out_whole_for_any_read_size() {
        // three frames and an empty one: all of it at once is no more than the body may hold
        let units = units_of("fba_atmos_obj.mlp")[..72].to_vec();
        let pos = testing::equal_spacing(units.len());
        let cap = testing::placed(&units, &pos, true);
        for size in [6, 4096, 61440, cap.len()] {
            let (u, out) = read_in(&cap, size);
            assert_eq!(out.len(), units.len(), "read size {size}");
            for (k, (b, p, rs)) in out.iter().enumerate() {
                assert_eq!(b, &units[k], "unit {k}, read size {size}");
                assert_eq!(*p, pos[k], "unit {k}");
                assert!(!rs);
            }
            assert_eq!(u.counts().bad_frames, 0);
            assert_eq!(u.counts().losses, 0);
        }
    }

    #[test]
    fn more_than_four_payloads_held_is_a_loss() {
        let units = units_of("fba_atmos_obj.mlp");
        let pos = testing::equal_spacing(units.len());
        let cap = testing::placed(&units, &pos, true);
        assert!(cap.len() > 5 * 61440);
        let mut u = Unwrapper::new();
        u.push(&cap[..61440]);
        assert!(!all(&mut u).is_empty());
        u.push(&cap[61440..]);
        assert!(all(&mut u).is_empty());
        assert_eq!(u.counts().losses, 1);
        // a loss while looking for a major sync is no second one
        let mut fresh = Unwrapper::new();
        fresh.push(&cap);
        assert!(all(&mut fresh).is_empty());
        assert_eq!(fresh.counts().losses, 0);
    }

    #[test]
    fn an_odd_byte_at_the_end_of_a_push_is_let_go() {
        let units = units_of("fba_2ch.mlp");
        let pos = testing::equal_spacing(units.len());
        let frames = testing::frames(&units, &pos, true);
        let mut u = Unwrapper::new();
        let mut out = Vec::new();
        for f in frames.chunks(1) {
            // each frame's bytes and one stray byte: the next push starts on its own words
            let mut c = testing::wrap(f);
            c.push(0xa5);
            u.push(&c);
            out.extend(all(&mut u));
        }
        assert_eq!(out.len(), units.len());
        assert!(out.iter().zip(&units).all(|(o, u)| &o.0 == u));
        assert_eq!(u.counts().losses, 0);
        // had the byte been kept, the next push's words would be shifted by one byte: a burst
        // split at an odd byte is lost
        let cap = testing::wrap(&frames[..2]);
        let mut v = Unwrapper::new();
        v.push(&cap[..61441]);
        v.push(&cap[61441..]);
        assert_eq!(v.counts().frames, 1, "the second burst's words lost their alignment");
    }

    #[test]
    fn other_bursts_are_counted_and_not_unwrapped() {
        let mut u = Unwrapper::new();
        u.push(&testing::burst(21, 4, &[1, 2, 3, 4], 64));
        assert!(u.next_unit().is_none());
        assert_eq!(u.counts(), Counts { undecodable: 1, ..Counts::default() });
        // a MAT type with another length is not a MAT frame
        u.push(&testing::burst(22, 100, &[0; 100], 64));
        assert_eq!(u.counts().undecodable, 2);
        assert_eq!(u.counts().frames, 0);
        // pauses and nulls are nothing
        u.push(&testing::pause_period());
        u.push(&testing::burst(0, 0, &[], 16));
        assert_eq!(u.counts().undecodable, 2);
    }

    #[test]
    fn a_bad_unit_header_loses_units_only_until_the_next_major_sync() {
        let units: Vec<Vec<u8>> = units_of("fba_2ch.mlp").into_iter().cycle().take(40 + 128).collect();
        let mut bad = units.clone();
        bad[3][0] &= 0xf0;
        bad[3][1] = 1; // length 2 bytes: under 4
        let pos = testing::equal_spacing(bad.len());
        let cap = testing::placed(&bad, &pos, true);
        let (u, out) = read_in(&cap, 61440);
        assert_eq!(u.counts().losses, 1);
        // the next major sync is unit 128 of the loop
        assert_eq!(out.iter().filter(|x| x.2).count(), 1);
        let resumed = out.iter().position(|x| x.2).unwrap();
        assert_eq!(out[resumed].1, pos[128]);
        assert!(out.len() >= 25 + 3, "{} units", out.len());
        assert_eq!(&out[..3].iter().map(|x| x.0.clone()).collect::<Vec<_>>(), &units[..3]);
    }

    #[test]
    fn a_frame_with_a_bad_middle_code_is_dropped_and_units_resume() {
        let units: Vec<Vec<u8>> = units_of("fba_2ch.mlp").into_iter().cycle().take(152 * 2).collect();
        let pos = testing::equal_spacing(units.len());
        let mut frames = testing::frames(&units, &pos, true);
        frames[1].mid_ok = false;
        let cap = testing::wrap(&frames);
        let (u, out) = read_in(&cap, 61440);
        assert_eq!(u.counts().bad_frames, 1);
        assert_eq!(u.counts().frames, frames.len() as u64);
        assert!(out.iter().any(|x| x.2), "a resync");
        assert!(out.last().unwrap().1 == *pos.last().unwrap(), "units resume to the end");
        // nothing from frame 1's span came out
        let span = BODY as u64..2 * BODY as u64;
        assert!(!out.iter().any(|x| span.contains(&x.1)));
    }

    #[test]
    fn an_ac3_burst_with_pd_in_bits_is_skipped_by_its_length() {
        let units = units_of("fba_2ch.mlp");
        let pos = testing::equal_spacing(units.len());
        let frames = testing::frames(&units, &pos, true);
        let mut cap = testing::wrap(&frames[..1]);
        // an AC-3 payload that holds what looks like a burst
        let mut payload = vec![0u8; 1792];
        payload[100..104].copy_from_slice(&[0xf8, 0x72, 0x4e, 0x1f]);
        cap.extend(testing::burst(1, 1792 * 8, &payload, 6144));
        cap.extend(testing::wrap(&frames[1..]));
        let (u, out) = read_in(&cap, 4096);
        assert_eq!(u.counts().frames, frames.len() as u64);
        assert_eq!(u.counts().undecodable, 1);
        assert_eq!(out.len(), units.len(), "the AC-3 burst neither drops nor adds time");
    }

    #[test]
    fn the_error_flag_drops_a_frame() {
        let units: Vec<Vec<u8>> = units_of("fba_2ch.mlp").into_iter().cycle().take(152 * 2).collect();
        let pos = testing::equal_spacing(units.len());
        let mut frames = testing::frames(&units, &pos, true);
        frames[2].flag = true;
        let (u, out) = read_in(&testing::wrap(&frames), 61440);
        assert_eq!(u.counts().bad_frames, 1);
        assert!(out.len() < units.len());
        assert_eq!(out.iter().filter(|x| x.2).count(), 1);
    }

    #[test]
    fn a_good_frame_before_a_bad_one_in_one_push_gives_nothing() {
        let units: Vec<Vec<u8>> = units_of("fba_2ch.mlp").into_iter().cycle().take(152 * 2).collect();
        let pos = testing::equal_spacing(units.len());
        let mut frames = testing::frames(&units, &pos, true);
        frames[1].start_ok = false;
        let cap = testing::wrap(&frames);
        let (_, whole) = read_in(&cap, 2 * 61440);
        // frames 0 and 1 in one push: frame 0's units go with frame 1's loss
        assert!(!whole.iter().any(|x| x.1 < BODY as u64));
        let (_, split) = read_in(&cap, 61440);
        assert!(split.iter().any(|x| x.1 < BODY as u64));
    }

    #[test]
    fn a_reset_keeps_the_timeline() {
        let units: Vec<Vec<u8>> = units_of("fba_2ch.mlp").into_iter().cycle().take(152 * 2).collect();
        let pos = testing::equal_spacing(units.len());
        let frames: Vec<Frame> = testing::frames(&units, &pos, true);
        let mut u = Unwrapper::new();
        u.push(&testing::wrap(&frames[..3]));
        let before = all(&mut u);
        u.push(&testing::wrap(&frames[3..4])[..1000]);
        u.reset();
        let mut after = Vec::new();
        for f in frames[4..].chunks(1) {
            u.push(&testing::wrap(f));
            after.extend(all(&mut u));
        }
        assert!(!before.is_empty() && !after.is_empty());
        assert!(after[0].2, "resynced");
        // frame 3 was cut by the reset (its words gone, no time): frame 4 is the 4th seen, and
        // takes the 4th frame's place on the timeline
        assert!(after[0].1 >= 3 * BODY as u64);
        assert_eq!(u.counts().frames, frames.len() as u64 - 1);
        let k = pos.iter().position(|&p| p == after[0].1 + BODY as u64).unwrap();
        assert_eq!(after[0].0, units[k]);
    }

    #[test]
    fn mutated_captures_never_panic_and_units_stay_in_bounds() {
        let units = units_of("fba_atmos_obj.mlp");
        let pos = testing::equal_spacing(units.len());
        let cap = testing::placed(&units, &pos, true);
        let mut seed = 0x9e3779b97f4a7c15u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..40 {
            let mut c = cap.clone();
            for _ in 0..(rnd() % 64) {
                let i = (rnd() as usize) % c.len();
                c[i] = rnd() as u8;
            }
            let size = 1 + (rnd() as usize) % 70000;
            let (_, out) = read_in(&c, size);
            for (b, _, _) in out {
                assert!((4..=8190).contains(&b.len()));
            }
        }
    }
}
