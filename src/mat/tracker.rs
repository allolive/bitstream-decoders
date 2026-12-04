// SPDX-License-Identifier: LGPL-3.0-or-later
//! The timeline of a TrueHD stream Kodi passes through in MAT frames, as a player must keep
//! it: before each unit is decoded, what the player does to its timeline.
//!
//! The tracker unwraps the carrier (`carrier`) and, unit by unit, tells the player (`Host`)
//! what happened before the unit, in the order the player must act on it:
//!
//! - units lost in a gap of the capture or a dropped frame: silence of their time, from the
//!   placement of the units on either side, or the next major sync's output timing when it
//!   agrees with the placement to within 75 ms;
//! - units lost before Kodi's packer, whose time Kodi kept (input timing stretched over
//!   them): silence of the time the next major sync's output timing says;
//! - a seamless branch: no silence, the lateness Kodi's packer built up let go, and silence of
//!   any FIFO delay rise beyond what TrueHD allows;
//! - a seek after a pause, units removed with their time (a burst the engine dropped): the
//!   decoder restarts at the next major sync;
//! - after a pause or stop, a branch within 25 units: the burst was Kodi's carried-over frame,
//!   whose old units are cut back to the place marked at the pause;
//! - the FIFO delay the stream declares, and where each unit's sound starts relative to its
//!   burst, corrected for how late Kodi's packer put it.

use super::carrier::{Counts, Unwrapper};
use super::timing::{delay_frames, footprint, output_timing, rate, to_buffer};
use super::{CARRY_UNITS, FIFO_UNITS_MAX, FILL_MAX, LEAD_MAX, MAJOR_SIG, PERIOD_BYTES, SEEK_AFTER_PAUSE, SLOT_BODY, SLOT_BUF, WORDS_PER_UNIT};

/// What a player does when the tracker says so. The calls come in the order the player must
/// make them.
pub trait Host {
    /// A place in the player's engine input (`mark`).
    type Place: Copy;
    /// `units` access units lost: counted as lost, played as silence of that many units (the
    /// last decoded unit's length, 40 frames at 48 kHz before any).
    fn silence(&mut self, units: u64);
    /// `frames` (48 kHz) of silence, not counted as lost.
    fn quiet(&mut self, frames: f64);
    /// The decoder drops its state and resumes at the next major sync.
    fn restart(&mut self);
    /// A seek: the engine's sound cut (with its fade), the resampler and renderer reset, the
    /// presentation looked for again, the object metadata wait cleared. (The tracker has set
    /// its reference pending.)
    fn seek(&mut self);
    /// Units removed with their time: the engine cut, then `restart`, then the resampler reset.
    fn cut_only(&mut self);
    /// The units since `since` were a carried-over frame: the engine's input cut back to
    /// `since` (with its fade), the resampler and renderer reset, the presentation looked for
    /// again, the object metadata wait cleared. (The tracker re-references at `since`.)
    fn drop_carried(&mut self, since: Self::Place);
    /// The engine's input place now.
    fn mark(&mut self) -> Self::Place;
    /// Decode `unit` (and, when nothing comes out, `restart` and try a major sync again, then
    /// `silence(1)`). `offset`: where a unit decoded here starts sounding, carrier words before
    /// its burst (0 or negative). When `first` is none, the host sets it to its place and
    /// `offset` for a unit the decoder produced and the host plays (as sound, or as silence
    /// while an object presentation awaits its metadata or for a channel count it cannot
    /// play); never for a unit the decoder marks as a duplicate, a unit that failed, or a
    /// decode that ends in `silence(1)`. Nothing else sets it: the tracker's own `silence` and
    /// `quiet` calls never do.
    fn decode(&mut self, unit: &[u8], offset: f64, first: &mut Option<(Self::Place, f64)>);
    /// After a gap in the capture (`Tracker::reset`), after `restart`, in this order: the
    /// presentation looked for again, the renderer reset, the presentation history cleared,
    /// the resampler reset, the object metadata wait cleared. No engine call and no `mark`.
    fn reset(&mut self);
}

pub struct Tracker<P: Copy> {
    unwrap: Unwrapper,
    /// The unit being worked on, its room kept.
    unit: Vec<u8>,
    a_last: Option<u64>,
    /// The last unit's input timing and position.
    head: Option<(u16, u64)>,
    tick_bytes: f64,
    onext: Option<u16>,
    n_cur: u16,
    /// How late Kodi's packer put the units, buffer bytes.
    late: f64,
    stretched: f64,
    removed: f64,
    paused: bool,
    stopped: bool,
    carry: Option<(P, u32)>,
    reference_pending: bool,
    reference: Option<P>,
    fifo_frames: Option<u64>,
    fifo_rate: u32,
    cur: (u64, usize),
    first: Option<(P, f64)>,
    /// The carrier was cut where a unit was begun and the frame that ended it left out
    /// (`cut`): the next unit, a major sync, comes after units skipped.
    cut_part: bool,
}

impl<P: Copy> Default for Tracker<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P: Copy> Tracker<P> {
    pub fn new() -> Self {
        Self {
            unwrap: Unwrapper::new(),
            unit: Vec::with_capacity(8192),
            a_last: None,
            head: None,
            tick_bytes: 64.0,
            onext: None,
            n_cur: 40,
            late: 0.0,
            stretched: 0.0,
            removed: 0.0,
            paused: false,
            stopped: false,
            carry: None,
            reference_pending: true,
            reference: None,
            fifo_frames: None,
            fifo_rate: 48000,
            cur: (0, 0),
            first: None,
            cut_part: false,
        }
    }

    /// The unwrapper's counts.
    pub fn counts(&self) -> Counts {
        self.unwrap.counts()
    }

    /// The player paused (or the carrier went quiet).
    pub fn pause(&mut self) {
        self.paused = true;
    }

    /// The player stopped: what the unwrapper holds goes.
    pub fn stop(&mut self) {
        self.unwrap.reset();
        self.paused = true;
        self.stopped = true;
    }

    /// The carrier cut between whole bursts by the player's source (a sync engine's re-land at
    /// its mark: pause bursts put in, or whole bursts left out), every burst before it pushed.
    /// Whether a unit was begun before the cut and not ended (`Unwrapper::cut`). `continues`:
    /// nothing was left out, the next frame ends that unit (the player may decode it and not
    /// play it: its sound is before the cut). Else the part goes, units are looked for again
    /// from the next major sync, and before that one the player is told, in order: silence of
    /// the units whose places were skipped (that unit's and the others' up to the major sync:
    /// their time is the stream's), then `restart`. The units the cut left out are no loss:
    /// their input timing tells them, as any removal (`cut_only` is the player's at a unit not
    /// a major sync; at a major sync a branch, no silence).
    pub fn cut(&mut self, continues: bool) -> bool {
        let part = self.unwrap.cut(continues);
        self.cut_part = part && !continues;
        part
    }

    /// A gap in the capture. In order: the unwrapper reset, the decoder restarted
    /// (`Host::restart`), the presentation looked for again, the renderer reset and the
    /// presentation history cleared (`Host::reset`, which goes on with the resampler reset and
    /// the object metadata wait cleared: none of it is seen by the tracker), then the
    /// tracker's own state. Pause, stop, carry, the stream's unit length and rate, the FIFO
    /// delay, the reference and the first sound are kept.
    pub fn reset<H: Host<Place = P>>(&mut self, host: &mut H) {
        self.unwrap.reset();
        host.restart();
        host.reset();
        self.a_last = None;
        self.head = None;
        self.onext = None;
        self.late = 0.0;
        self.reference_pending = true;
        self.stretched = 0.0;
        self.removed = 0.0;
        self.cut_part = false;
    }

    /// The place the timeline was last referenced at, taken.
    pub fn take_reference(&mut self) -> Option<P> {
        self.reference.take()
    }

    /// The first unit's sound place and offset, taken.
    pub fn take_first(&mut self) -> Option<(P, f64)> {
        self.first.take()
    }

    /// The FIFO delay the stream declares, 48 kHz frames.
    pub fn fifo_frames(&self) -> Option<u64> {
        self.fifo_frames
    }

    /// The rate the FIFO delay was read at.
    pub fn fifo_rate(&self) -> u32 {
        self.fifo_rate
    }

    /// How late Kodi's packer put the units so far, buffer bytes.
    pub fn lateness(&self) -> f64 {
        self.late
    }

    /// Captured bytes: every unit they complete, through `host`.
    pub fn push<H: Host<Place = P>>(&mut self, bytes: &[u8], host: &mut H) {
        self.unwrap.push(bytes);
        let mut unit = std::mem::take(&mut self.unit);
        while let Some(u) = self.unwrap.next_unit() {
            let (a, rs) = (u.position, u.resynced);
            unit.clear();
            unit.extend_from_slice(u.bytes);
            self.step(&unit, a, rs, host);
        }
        self.unit = unit;
    }

    /// Where the current unit's sound starts, carrier words before its frame's burst.
    pub fn sound_offset(&self) -> f64 {
        let (p, len) = self.cur;
        let pb = PERIOD_BYTES as u64;
        let end_frame = (to_buffer(p + len.max(1) as u64 - 1) / pb * pb) as f64;
        let time = to_buffer(p) as f64 - self.late;
        if time < end_frame { ((time - end_frame) / SLOT_BUF as f64).min(-1.0) * WORDS_PER_UNIT } else { 0.0 }
    }

    fn seek<H: Host<Place = P>>(&mut self, host: &mut H) {
        self.reference_pending = true;
        host.seek();
    }

    fn step<H: Host<Place = P>>(&mut self, u: &[u8], a: u64, rs: bool, host: &mut H) {
        if std::mem::take(&mut self.cut_part) {
            // the places skipped up to this major sync: their units' time, silent
            if let Some(al) = self.a_last {
                let skipped = (a.saturating_sub(al) as f64 / SLOT_BODY - 1.0).round();
                if skipped >= 1.0 {
                    host.silence(skipped as u64);
                }
            }
            host.restart();
        }
        let ot = output_timing(u);
        let stop_seen = rs && self.stopped;
        if rs {
            self.stopped = false;
        }
        let mut gap = 0i64;
        if let Some(al) = self.a_last
            && rs
            && !stop_seen
        {
            gap = self.lost(al, a, ot);
        }
        let mut skipped = 0i64;
        if !rs && let Some((o, m)) = ot {
            skipped = self.skipped(o, m);
        }
        if let Some((o, _)) = ot {
            if !rs && skipped == 0 && self.onext.is_some_and(|x| x != o) {
                self.late = 0.0;
                if let Some((pl, _)) = self.carry.take() {
                    host.drop_carried(pl);
                    self.reference_pending = false;
                    self.reference = Some(pl);
                } else {
                    let x = self.rise(u);
                    if x > 0.0 {
                        host.quiet(x);
                    }
                }
            }
            self.stretched = 0.0;
            self.removed = 0.0;
        }
        self.a_last = Some(a);
        let this_out = ot.map(|o| o.0).or(self.onext);
        if let Some((_, m)) = ot {
            self.n_cur = m;
        }
        self.onext = this_out.map(|o| o.wrapping_add(self.n_cur));
        let filled = (1..=FILL_MAX).contains(&gap);
        if filled {
            host.silence(gap as u64);
        }
        if skipped > 0 {
            host.silence(skipped as u64);
        }
        if rs {
            host.restart();
            self.head = None;
            if !filled {
                self.late = 0.0;
                self.seek(host);
            }
        }
        let head: Option<[u8; 9]> = u.get(..9).map(|h| h.try_into().unwrap());
        let paused_now = self.paused;
        self.paused = false;
        if paused_now {
            self.carry = Some((host.mark(), 1));
        } else if let Some((pl, k)) = self.carry
            && k < CARRY_UNITS
        {
            self.carry = Some((pl, k + 1));
        } else {
            self.carry = None;
        }
        if let Some(h) = head {
            let t = u16::from_be_bytes([h[2], h[3]]);
            let major = h[4..8] == MAJOR_SIG;
            if major {
                self.tick_bytes = (64u32 >> ((h[8] >> 4) & 7)) as f64;
            }
            let prev = self.head;
            self.head = Some((t, a));
            let ahead = match prev {
                None => 0.0,
                Some((tp, ap)) => (t.wrapping_sub(tp) as f64 * self.tick_bytes - a.saturating_sub(ap) as f64) / SLOT_BODY,
            };
            let follows = major || ahead < LEAD_MAX;
            if paused_now && ahead > SEEK_AFTER_PAUSE {
                self.late = 0.0;
                if ot.is_none() {
                    self.onext = None;
                }
                self.stretched = 0.0;
                self.removed = 0.0;
                host.restart();
                self.seek(host);
            } else if follows && let Some((tp, _)) = prev {
                let dt = t.wrapping_sub(tp) as f64;
                let space = dt * self.tick_bytes;
                let took = (footprint(self.cur.0, self.cur.1) as f64 / self.tick_bytes).ceil() * self.tick_bytes;
                self.late += (took - space).max(0.0);
                let units = dt / self.n_cur as f64;
                if units >= 1.5 && !major {
                    self.stretched += units - 1.0;
                }
            } else if !follows {
                self.removed += ahead;
                host.cut_only();
            }
        }
        if self.reference_pending
            && let Some((o, m)) = ot
        {
            self.reference_pending = false;
            let fs = rate(u).unwrap_or(48000);
            let t = u16::from_be_bytes([u[2], u[3]]);
            self.fifo_frames = Some(delay_frames(o, m, t, fs));
            self.fifo_rate = fs;
            self.reference = Some(host.mark());
        } else if self.reference.is_some()
            && let Some(to) = this_out
            && let Some(h) = head
        {
            let t = u16::from_be_bytes([h[2], h[3]]);
            self.fifo_frames = Some(delay_frames(to, self.n_cur, t, self.fifo_rate));
        }
        self.cur = (a, u.len());
        let offset = self.sound_offset();
        host.decode(u, offset, &mut self.first);
    }

    /// Units lost between the unit at `a_prev` and this one at `a`.
    fn lost(&self, a_prev: u64, a: u64, ot: Option<(u16, u16)>) -> i64 {
        let placed = a.saturating_sub(a_prev) as f64 / SLOT_BODY - 1.0;
        if let (Some(on), Some((o, m))) = (self.onext, ot) {
            let nr = m as f64;
            let wrap = 65536.0 / nr;
            let mut timed = o.wrapping_sub(on) as f64 / nr - self.removed;
            timed = timed + ((placed - timed) / wrap).round() * wrap;
            if timed >= 0.0 && (timed - placed).abs() <= FIFO_UNITS_MAX {
                return timed.round() as i64;
            }
        }
        placed.round() as i64
    }

    /// Units lost before Kodi's packer whose time Kodi kept.
    fn skipped(&self, o: u16, m: u16) -> i64 {
        let Some(on) = self.onext else { return 0 };
        let v = (o.wrapping_sub(on) as i16 as f64 / m.max(1) as f64 - self.removed).round() as i64;
        if (1..=90).contains(&v) && self.stretched >= 0.5 && self.stretched >= (v - 1) as f64 { v } else { 0 }
    }

    /// Silence (48 kHz frames) before a branch whose FIFO delay rose beyond what TrueHD allows.
    fn rise(&self, u: &[u8]) -> f64 {
        let (Some(on), Some((t_last, _)), Some((o, m))) = (self.onext, self.head, output_timing(u)) else { return 0.0 };
        let n = self.n_cur;
        let taken = (self.removed.round() as i64).wrapping_mul(n as i64) as u16;
        let last_out = on.wrapping_sub(n).wrapping_add(taken);
        let last_delay = last_out.wrapping_sub(n).wrapping_sub(t_last);
        let t_u = u16::from_be_bytes([u[2], u[3]]);
        let this_delay = o.wrapping_sub(m).wrapping_sub(t_u);
        let rise = this_delay.wrapping_sub(last_delay) as i16 as i32;
        if rise > 3 * (m >> 2) as i32 { rise as f64 * 48000.0 / rate(u).unwrap_or(48000) as f64 } else { 0.0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mat::testing::{self, Frame};
    #[allow(unused_imports)]
    use crate::mat::timing::output_timing;
    use crate::mat::timing::zero_fifo;
    use crate::mat::{BODY, packer::place_all};

    #[derive(Debug, Clone, PartialEq)]
    enum Call {
        Silence(u64),
        Quiet(f64),
        Restart,
        Seek,
        CutOnly,
        DropCarried(u64),
        Mark(u64),
        Decode(usize, f64),
        Reset,
    }

    /// A player that records what it is told; its place counts 40 frames a unit decoded.
    #[derive(Default)]
    struct Rec {
        calls: Vec<Call>,
        place: u64,
        /// Decodes that produce nothing (each ends in `silence(1)`), from the start.
        empty: usize,
        /// Every unit given to decode.
        units: Vec<Vec<u8>>,
    }

    impl Host for Rec {
        type Place = u64;
        fn silence(&mut self, units: u64) {
            self.calls.push(Call::Silence(units));
            self.place += 40 * units;
        }
        fn quiet(&mut self, frames: f64) {
            self.calls.push(Call::Quiet(frames));
        }
        fn restart(&mut self) {
            self.calls.push(Call::Restart);
        }
        fn seek(&mut self) {
            self.calls.push(Call::Seek);
        }
        fn cut_only(&mut self) {
            self.calls.push(Call::CutOnly);
            self.calls.push(Call::Restart);
        }
        fn drop_carried(&mut self, since: u64) {
            self.calls.push(Call::DropCarried(since));
            self.place = since;
        }
        fn mark(&mut self) -> u64 {
            self.calls.push(Call::Mark(self.place));
            self.place
        }
        fn decode(&mut self, unit: &[u8], offset: f64, first: &mut Option<(u64, f64)>) {
            self.calls.push(Call::Decode(unit.len(), offset));
            self.units.push(unit.to_vec());
            if self.empty > 0 {
                self.empty -= 1;
                self.silence(1);
                return;
            }
            if first.is_none() {
                *first = Some((self.place, offset));
            }
            self.place += 40;
        }
        fn reset(&mut self) {
            self.calls.push(Call::Reset);
        }
    }

    impl Rec {
        fn silences(&self) -> Vec<u64> {
            self.calls.iter().filter_map(|c| if let Call::Silence(k) = c { Some(*k) } else { None }).collect()
        }
        fn decodes(&self) -> usize {
            self.calls.iter().filter(|c| matches!(c, Call::Decode(..))).count()
        }
        fn count(&self, c: &Call) -> usize {
            self.calls.iter().filter(|x| *x == c).count()
        }
    }

    fn stream(name: &str, loops: usize) -> Vec<Vec<u8>> {
        let one = testing::units(&testing::fixture(name));
        let mut all: Vec<Vec<u8>> = one.iter().cycle().take(one.len() * loops).cloned().collect();
        zero_fifo(&mut all);
        all
    }

    /// A frame's period at a time (a player reads no more between units).
    fn push(t: &mut Tracker<u64>, cap: &[u8], h: &mut Rec) {
        for c in cap.chunks(61440) {
            t.push(c, h);
        }
    }

    fn run(cap: &[u8], size: usize) -> (Tracker<u64>, Rec) {
        let mut t = Tracker::new();
        let mut h = Rec::default();
        for c in cap.chunks(size) {
            t.push(c, &mut h);
        }
        (t, h)
    }

    #[test]
    fn a_stream_kodi_packs_plays_every_unit_and_loses_none() {
        for (name, loops) in [("fba_2ch.mlp", 3), ("fba_176k.mlp", 3), ("fba_atmos_obj.mlp", 2), ("ffmpeg_96k.thd", 2), ("ffmpeg_192k.thd", 2)] {
            let u = stream(name, loops);
            let cap = testing::placed(&u, &place_all(&u), true);
            let (t, h) = run(&cap, 30720);
            assert_eq!(h.decodes(), u.len(), "{name}");
            assert!(h.silences().is_empty(), "{name}: {:?}", h.silences());
            assert_eq!(h.count(&Call::CutOnly), 0, "{name}");
            assert_eq!(h.count(&Call::Seek), 0, "{name}");
            assert!(t.fifo_frames().is_some());
            assert_eq!(t.counts().losses, 0);
        }
    }

    #[test]
    fn the_golden_captures_play_whole() {
        for (name, loops) in [("fba_atmos_obj.mlp", 6), ("fba_2ch.mlp", 3), ("fba_176k.mlp", 3), ("ffmpeg_96k.thd", 2), ("ffmpeg_192k.thd", 2)] {
            let units = testing::units(&testing::fixture(name)).len() * loops;
            let (t, h) = run(&testing::golden_capture(&testing::fixture(name), loops), 30720);
            assert_eq!(h.decodes(), units, "{name}");
            assert!(h.silences().is_empty(), "{name}");
            assert_eq!(t.fifo_frames(), Some(0), "{name}");
            let (_, offset) = t.first.unwrap();
            assert!(offset <= 0.0);
        }
    }

    #[test]
    fn a_176k_stream_plays_at_its_own_speed() {
        let u = stream("fba_176k.mlp", 3);
        let cap = testing::placed(&u, &place_all(&u), true);
        let (t, h) = run(&cap, 61440);
        assert_eq!(h.decodes(), u.len());
        assert_eq!(t.fifo_rate(), 176400);
        assert_eq!(t.fifo_frames(), Some(0));
    }

    #[test]
    fn a_dropped_mat_frame_is_silence_of_its_output_time() {
        let u = stream("fba_2ch.mlp", 3);
        let pos = place_all(&u);
        let mut frames = testing::frames(&u, &pos, true);
        frames[4].mid_ok = false;
        let (t, h) = run(&testing::wrap(&frames), 61440);
        assert_eq!(t.counts().bad_frames, 1);
        let s = h.silences();
        assert_eq!(s.len(), 1, "{:?}", h.calls);
        // the units not decoded, exactly: those whose bytes lay in the dropped frame or ran
        // on into the frames after it until the next major sync
        assert_eq!(s[0] as usize + h.decodes(), u.len(), "the stream keeps its length");
    }

    #[test]
    fn a_dropped_mat_frame_without_a_major_sync_after_it_is_its_placement() {
        // in a stream whose only major sync is far: the placement estimate is the silence
        let u = stream("fba_2ch.mlp", 2);
        let pos = testing::equal_spacing(u.len());
        let mut frames = testing::frames(&u, &pos, true);
        frames[1].flag = true;
        let (_, h) = run(&testing::wrap(&frames), 61440);
        let s = h.silences();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0] as usize + h.decodes(), u.len());
    }

    #[test]
    fn units_lost_before_kodis_packer_are_silence_of_their_time() {
        // units 1..=12 after unit 40 never reach the packer; Kodi keeps their time in the
        // next unit's input timing
        let all = stream("fba_2ch.mlp", 2);
        let kept: Vec<Vec<u8>> = all.iter().enumerate().filter(|(k, _)| !(41..=52).contains(k)).map(|(_, u)| u.clone()).collect();
        let cap = testing::placed(&kept, &place_all(&kept), true);
        let (_, h) = run(&cap, 61440);
        assert_eq!(h.silences(), vec![12], "{:?}", h.calls.iter().filter(|c| !matches!(c, Call::Decode(..))).collect::<Vec<_>>());
        assert_eq!(h.decodes() + 12, all.len());
    }

    #[test]
    fn units_lost_up_to_a_major_sync_leave_no_time() {
        let all = stream("fba_2ch.mlp", 2);
        let kept: Vec<Vec<u8>> = all.iter().enumerate().filter(|(k, _)| !(100..128).contains(k)).map(|(_, u)| u.clone()).collect();
        // what Kodi's parser does: it waits for the major sync, whose output timing jumps
        let cap = testing::placed(&kept, &place_all(&kept), true);
        let (_, h) = run(&cap, 61440);
        assert!(h.silences().is_empty(), "{:?}", h.silences());
        assert_eq!(h.decodes(), kept.len());
    }

    #[test]
    fn a_branch_whose_output_timing_runs_on_fills_nothing() {
        let u = stream("fba_atmos_obj.mlp", 3);
        let cap = testing::placed(&u, &place_all(&u), true);
        let (_, h) = run(&cap, 4096);
        assert!(h.silences().is_empty());
        assert!(!h.calls.iter().any(|c| matches!(c, Call::Quiet(_))));
    }

    #[test]
    fn a_pause_between_mat_frames_loses_no_unit() {
        let u = stream("fba_2ch.mlp", 2);
        let frames = testing::frames(&u, &place_all(&u), true);
        let mut cap = testing::wrap(&frames[..3]);
        for _ in 0..5 {
            cap.extend(testing::pause_period());
        }
        cap.extend(testing::wrap(&frames[3..]));
        let (t, h) = run(&cap, 30720);
        assert_eq!(h.decodes(), u.len());
        assert!(h.silences().is_empty());
        assert_eq!(t.counts().undecodable, 0);
    }

    #[test]
    fn after_a_stop_the_next_major_sync_is_not_after_lost_units() {
        let u = stream("fba_2ch.mlp", 3);
        let frames = testing::frames(&u, &place_all(&u), true);
        let mut t = Tracker::new();
        let mut h = Rec::default();
        push(&mut t, &testing::wrap(&frames[..5]), &mut h);
        t.stop();
        push(&mut t, &testing::wrap(&frames[9..]), &mut h);
        assert!(h.silences().is_empty(), "{:?}", h.silences());
        assert_eq!(h.count(&Call::Seek), 1, "{:?}", h.calls.iter().filter(|c| !matches!(c, Call::Decode(..))).collect::<Vec<_>>());
    }

    #[test]
    fn units_after_a_frame_kodi_dropped_wait_for_a_major_sync() {
        // the audio engine drops one whole burst: its units and time are missing
        let u = stream("fba_2ch.mlp", 3);
        let frames: Vec<Frame> = testing::frames(&u, &place_all(&u), true);
        let mut cap = testing::wrap(&frames[..3]);
        cap.extend(testing::wrap(&frames[4..]));
        let (_, h) = run(&cap, 61440);
        assert!(h.silences().is_empty(), "time not filled");
        assert!(h.count(&Call::CutOnly) >= 1);
    }

    #[test]
    fn a_unit_kodi_places_late_is_not_taken_for_lost() {
        // the atmos stream's units overrun their slots; the late ones are no gap
        let u = stream("fba_atmos_obj.mlp", 2);
        let cap = testing::placed(&u, &place_all(&u), true);
        let (t, h) = run(&cap, 61440);
        assert!(h.silences().is_empty());
        assert_eq!(h.decodes(), u.len());
        assert!(t.lateness() >= 0.0);
    }

    #[test]
    fn a_unit_run_on_into_the_next_frame_starts_before_its_burst() {
        let u = stream("fba_2ch.mlp", 1);
        let pos = place_all(&u);
        let cap = testing::placed(&u, &pos, true);
        let (_, h) = run(&cap, 61440);
        let offsets: Vec<f64> = h.calls.iter().filter_map(|c| if let Call::Decode(_, o) = c { Some(*o) } else { None }).collect();
        for (k, (&p, o)) in pos.iter().zip(&offsets).enumerate() {
            let len = u[k].len() as u64;
            let start = to_buffer(p) / 61440;
            let end = to_buffer(p + len - 1) / 61440;
            if start == end {
                assert_eq!(*o, 0.0, "unit {k}");
            } else {
                // without lateness: where it starts, before the frame it ends in
                let exp = (((to_buffer(p) as f64 - (end * 61440) as f64) / 2560.0).min(-1.0)) * 1280.0;
                assert!((o - exp).abs() < 1e-6 || *o <= exp, "unit {k}: {o} vs {exp}");
            }
        }
    }

    #[test]
    fn a_seek_kodis_packer_carries_over_drops_the_old_units() {
        // the old place: units 0..100; the new place: from the major sync at 128, packed as a
        // seamless branch after them in the frame being filled when the player paused
        let one = testing::units(&testing::fixture("fba_2ch.mlp"));
        let mut seq: Vec<Vec<u8>> = one[..100].to_vec();
        seq.extend(one[128..].iter().chain(&one).cloned());
        zero_fifo(&mut seq);
        let pos = place_all(&seq);
        let frames = testing::frames(&seq, &pos, true);
        let k = (pos[100] / BODY as u64) as usize;
        assert!(pos[100] - k as u64 * BODY as u64 > 2 * 2557, "old units ahead of the branch");
        let mut t = Tracker::new();
        let mut h = Rec::default();
        push(&mut t, &testing::wrap(&frames[..k]), &mut h);
        let _ = t.take_reference();
        t.pause();
        let n = h.calls.len();
        push(&mut t, &testing::wrap(&frames[k..]), &mut h);
        let mark = h.calls[n..].iter().find_map(|c| if let Call::Mark(m) = c { Some(*m) } else { None }).unwrap();
        let dropped: Vec<u64> = h.calls.iter().filter_map(|c| if let Call::DropCarried(m) = c { Some(*m) } else { None }).collect();
        assert_eq!(dropped, vec![mark]);
        assert_eq!(t.take_reference(), Some(mark), "re-referenced at the mark");
        assert!(h.silences().is_empty());
    }

    #[test]
    fn a_branch_long_after_a_pause_is_no_carried_frame() {
        let one = testing::units(&testing::fixture("fba_2ch.mlp"));
        let mut seq: Vec<Vec<u8>> = one[..100].to_vec();
        seq.extend(one[128..].iter().chain(&one).cloned());
        zero_fifo(&mut seq);
        let pos = place_all(&seq);
        let frames = testing::frames(&seq, &pos, true);
        let mut t = Tracker::new();
        let mut h = Rec::default();
        push(&mut t, &testing::wrap(&frames[..2]), &mut h);
        t.pause();
        push(&mut t, &testing::wrap(&frames[2..]), &mut h);
        assert!(!h.calls.iter().any(|c| matches!(c, Call::DropCarried(_))));
    }

    #[test]
    fn a_reset_restarts_and_resets_the_host_in_order() {
        let u = stream("fba_2ch.mlp", 1);
        let cap = testing::placed(&u, &place_all(&u), true);
        let mut t = Tracker::new();
        let mut h = Rec::default();
        t.push(&cap[..3 * 61440], &mut h);
        let n = h.calls.len();
        t.reset(&mut h);
        assert_eq!(&h.calls[n..], &[Call::Restart, Call::Reset]);
        let fifo = t.fifo_frames();
        assert!(fifo.is_some(), "the FIFO delay is kept");
        push(&mut t, &cap[3 * 61440..], &mut h);
        assert!(h.silences().is_empty(), "after a reset nothing is counted lost");
        // the next unit resyncs: restart and seek, then the timeline is referenced again at
        // the next output timing (a major sync is the first unit found)
        let after: Vec<&Call> = h.calls[n..].iter().filter(|c| !matches!(c, Call::Decode(..))).collect();
        assert_eq!(after[..5], [&Call::Restart, &Call::Reset, &Call::Restart, &Call::Seek, &Call::Mark(h_place_at(&h, n))]);
    }

    /// The place `mark` gave first after call `n`.
    fn h_place_at(h: &Rec, n: usize) -> u64 {
        h.calls[n..].iter().find_map(|c| if let Call::Mark(m) = c { Some(*m) } else { None }).unwrap()
    }

    #[test]
    fn a_reset_clears_the_tracker_but_keeps_pause_and_first() {
        let u = stream("fba_2ch.mlp", 2);
        let cap = testing::placed(&u, &place_all(&u), true);
        let mut t = Tracker::new();
        let mut h = Rec::default();
        push(&mut t, &cap[..2 * 61440], &mut h);
        let first = t.first;
        assert!(first.is_some());
        t.pause();
        t.reset(&mut h);
        assert_eq!(t.first, first, "kept");
        assert!(t.paused, "kept");
        assert!(t.a_last.is_none() && t.head.is_none() && t.onext.is_none());
        assert_eq!((t.late, t.stretched, t.removed), (0.0, 0.0, 0.0));
        assert!(t.reference_pending);
        let n = h.calls.len();
        push(&mut t, &cap[2 * 61440..], &mut h);
        // the pause is still seen: the first unit after it marks the carry place
        assert!(matches!(h.calls[n..].iter().find(|c| matches!(c, Call::Mark(_) | Call::Decode(..))), Some(Call::Mark(_))));
    }

    #[test]
    fn the_first_sound_is_the_first_unit_that_plays() {
        let u = stream("fba_2ch.mlp", 1);
        let cap = testing::placed(&u, &place_all(&u), true);
        let mut t = Tracker::new();
        let mut h = Rec { empty: 3, ..Rec::default() };
        for c in cap.chunks(61440) {
            t.push(c, &mut h);
        }
        // three decodes gave nothing (silence(1) each); the fourth unit is the first sound,
        // with its own offset
        let decodes: Vec<f64> = h.calls.iter().filter_map(|c| if let Call::Decode(_, o) = c { Some(*o) } else { None }).collect();
        let (place, offset) = t.take_first().unwrap();
        assert_eq!(place, 3 * 40, "after the three silent units");
        assert_eq!(offset, decodes[3]);
        assert_eq!(h.silences(), vec![1, 1, 1]);
        assert!(t.take_first().is_none(), "taken");
    }

    #[test]
    fn silences_the_tracker_calls_set_no_first_sound() {
        let u = stream("fba_2ch.mlp", 3);
        let mut frames = testing::frames(&u, &place_all(&u), true);
        frames[2].flag = true;
        let mut t = Tracker::new();
        let mut h = Rec { empty: usize::MAX, ..Rec::default() };
        push(&mut t, &testing::wrap(&frames), &mut h);
        assert!(h.silences().iter().any(|&k| k > 1), "the dropped frame's silence");
        assert!(t.take_first().is_none());
    }

    /// Every unit begun all but 60 bytes of a slot late: each frame's last one runs on into
    /// the next frame (Kodi's packer writes what does not fit there into the next).
    fn straddled(n: usize) -> Vec<u64> {
        (0..n).map(|k| 2 * (((k + 1) as f64 * SLOT_BODY - 60.0) / 2.0).round() as u64).collect()
    }

    /// The carrier cut after frame `c` (every burst before it pushed, `cut` told), the next
    /// frame the one after it: the unit begun in frame `c - 1` is held and ended by frame `c`
    /// after the pause bursts; every unit decoded, nothing silent, nothing lost or removed.
    #[test]
    fn a_cut_with_the_next_frame_after_it_keeps_the_unit_it_ends() {
        let u = stream("fba_176k.mlp", 3);
        let pos = straddled(u.len());
        let frames = testing::frames(&u, &pos, true);
        for c in [3, 5, 6] {
            let mut t = Tracker::new();
            let mut h = Rec::default();
            push(&mut t, &testing::wrap(&frames[..c]), &mut h);
            let begun = (0..u.len()).find(|&k| pos[k] as usize + u[k].len() > c * BODY).unwrap();
            assert!((pos[begun] as usize) < c * BODY, "frame {c}: a unit runs on into it");
            assert!(t.cut(true), "frame {c}: the unit begun before the cut held");
            for _ in 0..4 {
                t.push(&testing::pause_period(), &mut h);
            }
            push(&mut t, &testing::wrap(&frames[c..]), &mut h);
            assert_eq!(h.decodes(), u.len(), "frame {c}");
            assert!(h.silences().is_empty(), "frame {c}: {:?}", h.silences());
            assert_eq!(h.count(&Call::CutOnly), 0, "frame {c}");
            assert_eq!(t.counts().losses, 0);
        }
    }

    /// The carrier cut after frame `c`, frames `c..c + d` left out: the part of the unit begun
    /// in frame `c - 1` goes (before, the unwrapper joined it to frame `c + d`'s bytes: a unit
    /// of garbage, failed, one unit's silence too many: what followed a unit late). Every unit
    /// begun in a frame seen is either decoded or silent, in order, the silence told before the
    /// major sync the decoding starts again at; those begun in the frames left out are removed
    /// (no time); nothing decoded that is not a unit; no loss counted.
    #[test]
    fn a_cut_with_frames_left_out_lets_the_unit_it_split_go() {
        // (a major sync every 64 units: one after each cut's frames left out)
        let u = stream("fba_176k.mlp", 5);
        let pos = straddled(u.len());
        let frames = testing::frames(&u, &pos, true);
        for (c, d) in [(3, 2), (5, 1), (6, 3)] {
            let mut t = Tracker::new();
            let mut h = Rec::default();
            push(&mut t, &testing::wrap(&frames[..c]), &mut h);
            assert!(t.cut(false), "frame {c}");
            push(&mut t, &testing::wrap(&frames[c + d..]), &mut h);
            let (lo, hi) = ((c * BODY) as u64, ((c + d) * BODY) as u64);
            let removed = pos.iter().filter(|&&p| p >= lo && p < hi).count();
            let silent: u64 = h.silences().iter().sum();
            assert_eq!(silent as usize + h.decodes(), u.len() - removed, "({c}, {d}): {:?}", h.silences());
            assert!(h.units.iter().all(|x| u.contains(x)), "({c}, {d}): a unit of garbage decoded");
            // the silence, then the decoding started again, then the major sync decoded
            let at = h.calls.iter().position(|x| matches!(x, Call::Silence(_))).expect("silence");
            assert_eq!(h.calls[at + 1], Call::Restart, "({c}, {d}): {:?}", &h.calls[at..at + 3]);
            assert_eq!(t.counts().losses, 0);
        }
    }

    /// The same without the cut told: what the unwrapper held was joined to the next frame
    /// kept (the case the cut is for): a unit of garbage given to decode.
    #[test]
    fn without_the_cut_told_a_split_unit_is_read_on_into_the_next_frame_kept() {
        let u = stream("fba_176k.mlp", 5);
        let pos = straddled(u.len());
        let frames = testing::frames(&u, &pos, true);
        let (c, d) = (3, 2);
        let mut t = Tracker::new();
        let mut h = Rec::default();
        push(&mut t, &testing::wrap(&frames[..c]), &mut h);
        push(&mut t, &testing::wrap(&frames[c + d..]), &mut h);
        let (lo, hi) = ((c * BODY) as u64, ((c + d) * BODY) as u64);
        let removed = pos.iter().filter(|&&p| p >= lo && p < hi).count();
        let _ = removed;
        assert!(h.units.iter().any(|x| !u.contains(x)), "a unit of garbage decoded");
    }
}
