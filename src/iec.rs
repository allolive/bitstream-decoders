// SPDX-License-Identifier: LGPL-3.0-or-later
//! What a 16-bit stream from Kodi is: PCM, or IEC 61937 bursts (sync F872
//! 4E1F, then Pc, the data type, and Pd, the payload's length) of a format.
//!
//! Kodi writes a passthrough as bursts padded with zeros to their repetition
//! period: TrueHD in MAT frames (type 22, 8 channels at 192 kHz), E-AC-3
//! (type 21, 2 channels at four times the rate), AC-3 (type 1, 2 channels at
//! the rate), DTS. A bitstream must never be played as PCM, and PCM can hold a
//! sync word by chance (about once in a few hours), so:
//! - one MAT frame (its length is exact) or two bursts of one format in a row
//!   make a bitstream;
//! - PCM is sound for `SNIFF` without a single burst: longer than any burst's
//!   period (DTS 2048 at 44.1 kHz: 46 ms), a few times over. Silence never
//!   counts: Kodi starts a passthrough with it.
//!
//! Kodi stops a bitstream two ways (ActiveAE, ActiveAESink): pause bursts
//! while it streams (a sync fill between two packets that go on from each
//! other, at most a packet's length each; its SYNC_MUTE, packets replaced),
//! zeros once it does not (a user's pause, its buffers flushed). `Mark` says
//! where either begins and where data comes back.
//!
//! The words are only scanned, never kept: a decoder takes the bytes itself.

use std::time::Duration;

pub const SYNC_A: u16 = 0xF872;
pub const SYNC_B: u16 = 0x4E1F;
pub const TYPE_AC3: u16 = 1;
pub const TYPE_EAC3: u16 = 21;
pub const TYPE_MAT: u16 = 22;
/// DTS in its core framing (IEC 61937-5: 512, 1024 or 2048 samples a burst,
/// Pd in bits), and DTS-HD in the type-17 framing (Pd in bytes).
pub const TYPE_DTS_512: u16 = 11;
pub const TYPE_DTS_1024: u16 = 12;
pub const TYPE_DTS_2048: u16 = 13;
pub const TYPE_DTSHD: u16 = 17;
/// A MAT frame's payload, exactly.
pub const MAT_BYTES: usize = 61424;

/// Sound without a burst that makes a stream PCM.
pub const SNIFF: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Pcm,
    TrueHd,
    Eac3,
    Ac3,
    /// DTS, DTS-HD Master Audio and High Resolution (types 11, 12, 13 and
    /// 17): one kind, a stream may go from lossless to its core and back.
    Dts,
    /// A bitstream nothing here decodes (MPEG, DTS-UHD...): muted.
    Other,
}

impl Kind {
    pub fn bitstream(self) -> bool {
        self != Kind::Pcm
    }
}

/// The payload's length in bytes: Pd counts bytes for E-AC-3, MAT and DTS-HD,
/// bits for the others (AC-3, DTS, pauses).
pub fn payload_bytes(pc: u16, pd: u16) -> usize {
    match pc & 0x7f {
        TYPE_EAC3 | TYPE_MAT | TYPE_DTSHD => pd as usize,
        _ => (pd as usize).div_ceil(8),
    }
}

/// Null data and pauses (types 0 and 3): a bitstream holding its place.
/// The type is Pc's seven low bits, as everywhere here.
pub fn is_pause(pc: u16) -> bool {
    matches!(pc & 0x7f, 0 | 3)
}

/// Pc's error flag (IEC 61937-1): the burst's payload may hold errors, and
/// is not decoded; its time is silence.
pub fn flagged(pc: u16) -> bool {
    pc & 0x80 != 0
}

/// A burst's header in a run of 16-bit words.
#[derive(Clone, Copy, Debug)]
pub struct Burst {
    /// Where its sync starts.
    pub at: usize,
    pub pc: u16,
    /// Its payload's length in bytes, and one past its last word.
    pub bytes: usize,
    pub end: usize,
}

impl Burst {
    /// The payload's words, once they are all in `words`.
    pub fn payload<'a>(&self, words: &'a [u16]) -> Option<&'a [u16]> {
        words.get(self.at + 4..self.end)
    }
}

/// The next burst header in `words` from `from`, or where to keep the words
/// from to find one when more arrive (a sync may straddle the end).
pub fn next_burst(words: &[u16], from: usize) -> Result<Burst, usize> {
    let Some(at) = (from..words.len().saturating_sub(1)).find(|&i| words[i] == SYNC_A && words[i + 1] == SYNC_B) else {
        return Err(words.len().saturating_sub(1).max(from.min(words.len())));
    };
    if at + 4 > words.len() {
        return Err(at);
    }
    let (pc, pd) = (words[at + 2], words[at + 3]);
    let bytes = payload_bytes(pc, pd);
    Ok(Burst { at, pc, bytes, end: at + 4 + bytes.div_ceil(2) })
}

fn kind_of(pc: u16, pd: u16) -> Option<Kind> {
    Some(match pc & 0x7f {
        TYPE_MAT if pd as usize == MAT_BYTES => Kind::TrueHd,
        TYPE_EAC3 => Kind::Eac3,
        TYPE_AC3 => Kind::Ac3,
        TYPE_DTS_512 | TYPE_DTS_1024 | TYPE_DTS_2048 | TYPE_DTSHD => Kind::Dts,
        t if is_pause(t) => return None,
        _ => Kind::Other,
    })
}

/// Where a bitstream stops or starts again (`Sniffer::push_marked`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    /// A pause burst after data: the stream holds its place from here.
    Pause,
    /// Data again after a pause or a silence.
    Data,
    /// AC-3 or E-AC-3: no burst where its period ended, nor a pause: its
    /// sound ends here, and its time goes on as zeros (`take_pause_frames`).
    Late,
    /// No data for two of its periods, and no pause either: it stopped.
    Overdue,
}

/// Plain data, nothing on the heap: the C ABI keeps one in a caller's memory (`bd_sniffer_init`).
#[derive(Clone)]
pub struct Sniffer {
    width: usize,
    /// Words of the frame being read, and whether one was not zero.
    at: usize,
    loud: bool,
    /// Burst header words seen so far (0 to 3), and Pc.
    head: u8,
    pc: u16,
    /// Payload words still to pass over.
    skip: usize,
    /// Frames of sound since the last burst, and how many make PCM.
    sounding: usize,
    sniff: usize,
    /// The format of the last bursts, and how many came in a row.
    last: Option<Kind>,
    streak: u32,
    pub bursts: u64,
    /// Pause and null bursts among them: a bitstream holding its place.
    pub pauses: u64,
    /// The last decoded format's payload (AC-3, E-AC-3, a MAT frame), bytes.
    payload: usize,
    rate: u32,
    /// Words taken so far; where the last data burst's sync was, and the
    /// shortest time (words) between two.
    pos: u64,
    data_at: Option<u64>,
    period: Option<u64>,
    /// In a run of pause bursts after data; the words of time held (a
    /// pause's, or AC-3's and E-AC-3's past where a burst was due) not yet
    /// taken; past the last data's period without a pause, and past two.
    pausing: bool,
    pause_words: u64,
    late: bool,
    overdue: bool,
    mark: Option<Mark>,
    /// Where the last data bursts start (their sync, Pa: IEC 61937-1 counts a
    /// burst's place in time from it) and where their payloads end (words
    /// taken): what decodes once it is all in.
    ends: [(u64, u64); 4],
}

impl Sniffer {
    pub fn new(channels: u32, rate: u32) -> Self {
        Self {
            width: channels.max(1) as usize,
            at: 0,
            loud: false,
            head: 0,
            pc: 0,
            skip: 0,
            sounding: 0,
            sniff: (rate as f64 * SNIFF.as_secs_f64()) as usize,
            last: None,
            streak: 0,
            bursts: 0,
            pauses: 0,
            payload: 0,
            rate: rate.max(1),
            pos: 0,
            data_at: None,
            period: None,
            pausing: false,
            pause_words: 0,
            late: false,
            overdue: false,
            mark: None,
            ends: [(0, 0); 4],
        }
    }

    /// Takes interleaved S16_LE frames as they arrive.
    pub fn push(&mut self, bytes: &[u8]) {
        let mut rest = bytes;
        while !rest.is_empty() {
            let (k, mark) = self.push_marked(rest);
            // nothing taken and no mark: less than a sample left (an odd byte)
            if k == 0 && mark.is_none() {
                break;
            }
            rest = &rest[k..];
        }
    }

    /// Takes frames up to the end of the frame where the stream pauses, starts
    /// again or stops (`Mark`), if it does in `bytes`: the bytes taken and the mark.
    pub fn push_marked(&mut self, bytes: &[u8]) -> (usize, Option<Mark>) {
        let words = bytes.len() / 2;
        let mut i = 0;
        while i < words {
            if self.mark.is_some() && self.at == 0 {
                break;
            }
            if self.skip > 0 {
                // a payload's words count only as frames passing, never as sound
                let mut n = self.skip.min(words - i);
                if self.mark.is_some() {
                    // only as far as the frame's end
                    n = n.min(self.width - self.at);
                }
                self.skip -= n;
                i += n;
                self.taken(n as u64);
                let at = self.at + n;
                if at >= self.width && self.loud {
                    self.sounding += 1;
                    self.loud = false;
                }
                self.at = at % self.width;
                continue;
            }
            let w = u16::from_le_bytes([bytes[2 * i], bytes[2 * i + 1]]);
            i += 1;
            self.taken(1);
            if !self.pausing
                && !self.overdue
                && let (Some(d), Some(p)) = (self.data_at, self.period)
                && self.pos > d + 2 * p
            {
                self.overdue = true;
                self.mark.get_or_insert(Mark::Overdue);
            }
            match self.head {
                0 if w == SYNC_A => self.head = 1,
                0 => self.loud |= w != 0,
                1 if w == SYNC_B => self.head = 2,
                1 if w == SYNC_A => {}
                1 => {
                    // a lone F872 was sound after all
                    self.head = 0;
                    self.loud = true;
                }
                2 => {
                    self.pc = w;
                    self.head = 3;
                }
                _ => {
                    self.head = 0;
                    self.burst(self.pc, w);
                }
            }
            // no burst began where one was due: zeros from there on (Kodi's sink not streaming,
            // or its writes late) are the stream's time, a receiver's silence
            if !self.pausing && !self.late && self.head == 0 && self.due().is_some_and(|d| self.pos > d) {
                self.late = true;
                self.mark.get_or_insert(Mark::Late);
            }
            self.at += 1;
            if self.at == self.width {
                self.at = 0;
                if self.loud {
                    self.sounding += 1;
                    self.loud = false;
                }
            }
        }
        let mark = if self.at == 0 { self.mark.take() } else { None };
        (2 * i, mark)
    }

    fn taken(&mut self, n: u64) {
        let from = self.pos;
        self.pos += n;
        if self.pausing {
            self.pause_words += n;
        } else if let Some(due) = self.due()
            && self.pos > due
        {
            self.pause_words += self.pos - from.max(due);
        }
    }

    /// AC-3, E-AC-3 and DTS: where the next data burst is due (words), its
    /// repetition period after the last one's sync. AC-3's and E-AC-3's is
    /// fixed (IEC 61937-3: 1536 frames, 6144 on E-AC-3's carrier at four
    /// times the rate), each burst 1536 samples of sound. DTS's is the
    /// shortest time seen between two of its bursts (a frame of 512, 1024
    /// or 2048 samples fixes it, and the carrier's rate: IEC 61937-5), as
    /// Kodi's packer pads every burst to it. Kodi puts every burst there.
    fn due(&self) -> Option<u64> {
        let words = match self.last? {
            Kind::Ac3 => 1536 * self.width as u64,
            Kind::Eac3 => 6144 * self.width as u64,
            Kind::Dts => self.period?,
            _ => return None,
        };
        Some(self.data_at? + words)
    }

    /// Frames of time held taken since the last call: a pause's, from its
    /// first burst's sync to the next data's; and on AC-3 and E-AC-3, from
    /// where a burst was due to the next burst's sync (zeros: a stop, a
    /// seek, writes late). A header still coming is not taken yet: its
    /// words are data's if it is.
    pub fn take_pause_frames(&mut self) -> usize {
        let f = self.pause_words.saturating_sub(self.head as u64) / self.width as u64;
        self.pause_words -= f * self.width as u64;
        f as usize
    }

    /// In a run of pause bursts.
    pub fn pausing(&self) -> bool {
        self.pausing
    }

    fn burst(&mut self, pc: u16, pd: u16) {
        self.bursts += 1;
        self.sounding = 0;
        self.skip = payload_bytes(pc, pd).div_ceil(2);
        // its sync was three words back
        let sync = self.pos - 4;
        // its header's words counted as time held already (past where a burst was due)
        let counted = if self.pausing { self.pos - sync } else { self.due().map_or(0, |d| self.pos.saturating_sub(sync.max(d))) };
        let Some(k) = kind_of(pc, pd) else {
            self.pauses += is_pause(pc) as u64;
            if is_pause(pc) && !self.pausing && self.data_at.is_some() {
                self.pausing = true;
                self.pause_words += self.pos - sync - counted;
                self.mark.get_or_insert(Mark::Pause);
            }
            return;
        };
        if let Some(d) = self.data_at {
            let p = sync - d;
            self.period = Some(self.period.map_or(p, |q| q.min(p)));
        }
        self.data_at = Some(sync);
        self.ends.rotate_right(1);
        self.ends[0] = (sync, sync + 4 + payload_bytes(pc, pd).div_ceil(2) as u64);
        // the data's own words were not the time held
        self.pause_words = self.pause_words.saturating_sub(counted);
        if self.pausing || self.overdue || self.late {
            (self.pausing, self.overdue, self.late) = (false, false, false);
            self.mark.get_or_insert(Mark::Data);
        }
        if matches!(k, Kind::Eac3 | Kind::Ac3 | Kind::TrueHd | Kind::Dts) {
            self.payload = payload_bytes(pc, pd);
        }
        if self.last == Some(k) {
            self.streak = self.streak.saturating_add(1);
        } else {
            (self.last, self.streak) = (Some(k), 1);
        }
    }

    /// How long the last AC-3, E-AC-3 or MAT payload took to arrive, ms: Kodi
    /// writes it at the start of its period, and it decodes once it is all
    /// in. A MAT frame fills its period: 20 ms on the 192 kHz carrier, 21.8
    /// on the 176.4 kHz one of the 44.1 kHz family.
    pub fn burst_ms(&self) -> Option<f32> {
        (self.payload > 0).then(|| (self.payload as f64 / (2 * self.width) as f64 / self.rate as f64 * 1000.0) as f32)
    }

    /// Words taken so far.
    pub fn pos(&self) -> u64 {
        self.pos
    }

    /// The first data burst whose payload was all in after word `from` and
    /// by now: where it started (its sync) and where its payload ended (words
    /// taken).
    pub fn completed_since(&self, from: u64) -> Option<(u64, u64)> {
        self.ends.iter().copied().filter(|&(_, e)| e > from && e <= self.pos).min_by_key(|&(_, e)| e)
    }

    /// Words taken since the newest data burst's payload was all in (what
    /// decodes then); None before one.
    pub fn since_payload(&self) -> Option<u64> {
        self.ends.iter().filter(|&&(_, e)| e > 0 && e <= self.pos).map(|&(_, e)| self.pos - e).min()
    }

    /// What the stream is, once it is sure.
    pub fn kind(&self) -> Option<Kind> {
        if self.sounding >= self.sniff {
            return Some(Kind::Pcm);
        }
        match self.last? {
            Kind::TrueHd => Some(Kind::TrueHd),
            k if self.streak >= 2 => Some(k),
            _ => None,
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
#[allow(dead_code, unused_imports)]
pub mod tests {
    use super::*;

    /// Bursts of `pc` with payloads of `bytes` each, padded to `period` words.
    pub fn bursts(pc: u16, bytes: usize, period: usize, n: usize) -> Vec<u8> {
        let pd = if matches!(pc & 0x7f, TYPE_EAC3 | TYPE_MAT) { bytes } else { bytes * 8 } as u16;
        let mut words = Vec::new();
        for k in 0..n {
            let mut w = vec![SYNC_A, SYNC_B, pc, pd];
            w.extend((0..bytes.div_ceil(2)).map(|i| (i as u16).wrapping_mul(40503).wrapping_add(k as u16) | 1));
            w.resize(period, 0);
            words.extend(w);
        }
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// What Kodi writes for a pause of `ms` (`CAEPackIEC61937::PackPause`):
    /// pause bursts (Pc 3, Pd 32 bits) one per `rep` frames of `channels`
    /// words at `rate`, as many as fit `ms` (61440 bytes at most); the gap,
    /// in samples at `encoded` Hz, in the first burst only (it is written
    /// after the first period is copied).
    pub fn kodi_pause(ms: u32, channels: usize, rate: u32, rep: usize, encoded: u32) -> Vec<u8> {
        let period = rep * channels;
        let periods = ((ms as f64 / (rep as f64 / rate as f64 * 1000.0)) as usize).min(61440 / (2 * period));
        let mut words = Vec::with_capacity(periods * period);
        for k in 0..periods {
            let mut w = vec![SYNC_A, SYNC_B, 3, 32, if k == 0 { (encoded as u64 * ms as u64 / 1000) as u16 } else { 0 }];
            w.resize(period, 0);
            words.extend(w);
        }
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    fn noise(frames: usize, channels: usize) -> Vec<u8> {
        let mut x = 0x1234_5678u32;
        (0..frames * channels)
            .flat_map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                ((x >> 20) as i16 - 2048).to_le_bytes()
            })
            .collect()
    }

    fn sniff(stream: &[u8], channels: u32, rate: u32, read: usize) -> Option<Kind> {
        let mut s = Sniffer::new(channels, rate);
        for piece in stream.chunks(read) {
            s.push(piece);
            if let Some(k) = s.kind() {
                return Some(k);
            }
        }
        None
    }

    #[test]
    fn eac3_is_found_in_both_framings_after_two_bursts() {
        // Kodi: 2 channels at 192 kHz, one burst per 6144 frames; or 8 channels
        for (channels, period) in [(2u32, 6144 * 2), (8, 6144 * 8)] {
            let mut stream = vec![0u8; 4 * 9000]; // Kodi starts on silence
            stream.extend(bursts(TYPE_EAC3, 1792, period, 3));
            assert_eq!(sniff(&stream, channels, 192_000, 3840), Some(Kind::Eac3));
            let one = bursts(TYPE_EAC3, 1792, period, 1);
            assert_eq!(sniff(&one, channels, 192_000, 3840), None, "one burst is not enough");
        }
    }

    #[test]
    fn ac3_counts_its_length_in_bits_and_a_mat_frame_is_enough() {
        // AC-3 at 448 kb/s: 1792 bytes, Pd 14336 bits, one burst per 1536 frames
        let mut s = Sniffer::new(2, 48_000);
        s.push(&bursts(TYPE_AC3 | 7 << 8, 1792, 1536 * 2, 2));
        assert_eq!(s.kind(), Some(Kind::Ac3));
        assert_eq!(s.bursts, 2);
        assert!((s.burst_ms().unwrap() - 9.33).abs() < 0.01);
        let mat = bursts(TYPE_MAT, MAT_BYTES, 30720, 1);
        assert_eq!(sniff(&mat, 8, 192_000, 4096), Some(Kind::TrueHd));
        let dts = bursts(11, 1000, 512 * 2, 2);
        assert_eq!(sniff(&dts, 2, 48_000, 960), Some(Kind::Dts));
    }

    #[test]
    fn a_mat_frame_takes_its_carriers_period_to_arrive() {
        // 61424 bytes on 8 channels: 3839 frames, at 192 kHz and at the 44.1 kHz family's 176.4
        for (rate, ms) in [(192_000, 19.995), (176_400, 21.763)] {
            let mut s = Sniffer::new(8, rate);
            s.push(&bursts(TYPE_MAT, MAT_BYTES, 30720, 1));
            let got = s.burst_ms().unwrap();
            assert!((got - ms).abs() < 0.001, "{rate} Hz: {got}");
        }
    }

    #[test]
    fn pcm_is_sound_for_the_sniff_without_a_burst_and_silence_never_counts() {
        assert_eq!(sniff(&vec![0u8; 48_000 * 2 * 2 * 3], 2, 48_000, 960), None);
        let mut s = Sniffer::new(8, 48_000);
        s.push(&noise(11_000, 8));
        assert_eq!(s.kind(), None, "229 ms of sound");
        s.push(&noise(1100, 8));
        assert_eq!(s.kind(), Some(Kind::Pcm));
        // a sync word in the music by chance starts the count again, nothing more
        let mut s = Sniffer::new(2, 48_000);
        s.push(&noise(5000, 2));
        s.push(&bursts(TYPE_EAC3, 8, 4, 1));
        s.push(&noise(11_000, 2));
        assert_eq!(s.kind(), None);
        s.push(&noise(1100, 2));
        assert_eq!(s.kind(), Some(Kind::Pcm));
    }

    #[test]
    fn a_stream_that_changes_format_is_seen_to_change() {
        let mut s = Sniffer::new(2, 48_000);
        s.push(&bursts(TYPE_AC3, 1792, 3072, 3));
        assert_eq!(s.kind(), Some(Kind::Ac3));
        s.push(&bursts(11, 1000, 1024, 1));
        assert_eq!(s.kind(), None, "one burst of DTS");
        s.push(&bursts(11, 1000, 1024, 1));
        assert_eq!(s.kind(), Some(Kind::Dts));
        // pauses keep the format
        s.push(&bursts(3, 4, 1024, 5));
        assert_eq!(s.kind(), Some(Kind::Dts));
        s.push(&noise(12_100, 2));
        assert_eq!(s.kind(), Some(Kind::Pcm));
    }

    /// AC-3 and E-AC-3: the zeros where a burst was due are the stream's
    /// time, frame for frame up to the next burst's sync, a pause's after
    /// them counted on from where they end, read in any pieces; a burst on
    /// time holds none; the burst late is marked where its period ended.
    /// TrueHD's timeline is its caller's (MAT frames): none counted.
    #[test]
    fn zeros_where_a_burst_was_due_are_time() {
        for (pc, frames) in [(TYPE_AC3, 1536usize), (TYPE_EAC3, 6144)] {
            for read in [7usize, 480, 4096] {
                let mut stream = bursts(pc, 100, 2 * frames, 3);
                stream.extend(vec![0u8; 4 * 1000]);
                stream.extend(bursts(pc, 100, 2 * frames, 1));
                stream.extend(vec![0u8; 4 * 13_000]);
                stream.extend(kodi_pause(20, 2, 48_000, 3, 48_000));
                stream.extend(bursts(pc, 100, 2 * frames, 2));
                let pause = kodi_pause(20, 2, 48_000, 3, 48_000).len() / 4;
                let mut s = Sniffer::new(2, 48_000);
                let (mut held, mut marks) = (0, Vec::new());
                for piece in stream.chunks(4 * read) {
                    let mut rest = piece;
                    while !rest.is_empty() {
                        let (k, m) = s.push_marked(rest);
                        marks.extend(m);
                        held += s.take_pause_frames();
                        rest = &rest[k..];
                    }
                }
                assert_eq!(held, 1000 + 13_000 + pause, "{pc} read {read}");
                use Mark::*;
                assert_eq!(marks, [Late, Data, Late, Overdue, Pause, Data], "{pc} read {read}");
            }
        }
        let mut s = Sniffer::new(8, 192_000);
        s.push(&bursts(TYPE_MAT, MAT_BYTES, 30720, 2));
        s.push(&vec![0u8; 16 * 30720]);
        assert_eq!(s.take_pause_frames(), 0, "TrueHD");
    }

    /// The data type is Pc's seven low bits (as for every other type here):
    /// type 35 is not a pause, whatever its five low bits say.
    #[test]
    fn a_pause_is_type_0_or_3_in_all_seven_bits() {
        assert!(is_pause(3) && is_pause(0) && is_pause(3 | 0x80 | 7 << 8));
        assert!(!is_pause(35) && !is_pause(32));
        let mut s = Sniffer::new(2, 48_000);
        s.push(&bursts(35, 100, 1024, 2));
        assert_eq!(s.kind(), Some(Kind::Other), "muted, not taken for a pause");
    }

    /// DTS is one kind in every framing Kodi packs it in (`CAEPackIEC61937`):
    /// the core's types 11, 12 and 13 on two channels at the core's rate,
    /// DTS-HD's 17 on eight channels at 192 kHz (Master Audio: 8192 frames
    /// of Kodi's period count, 2048 frames of the carrier) or two (High
    /// Resolution); two bursts in a row, as for Dolby. Types the sniffer
    /// does not know stay muted as before.
    #[test]
    fn dts_is_found_in_every_framing_after_two_bursts() {
        use crate::dts::spdif::tests::{kodi_dts_core, kodi_dtshd};
        let frame = vec![0x5Au8; 1000];
        for pc in [TYPE_DTS_512, TYPE_DTS_1024, TYPE_DTS_2048] {
            let one = kodi_dts_core(&frame, pc);
            assert_eq!(sniff(&one, 2, 48_000, 960), None, "type {pc}: one burst is not enough");
            assert_eq!(sniff(&[one.clone(), one].concat(), 2, 48_000, 960), Some(Kind::Dts), "type {pc}");
        }
        for (channels, rate, period) in [(8u32, 192_000u32, 8192usize), (8, 176_400, 8192), (2, 192_000, 2048), (8, 192_000, 16_384)] {
            let one = kodi_dtshd(&frame, period);
            assert_eq!(sniff(&one, channels, rate, 3840), None, "{channels} ch {period}: one burst is not enough");
            let mut stream = vec![0u8; 2 * channels as usize * 9000];
            stream.extend([one.clone(), one].concat());
            assert_eq!(sniff(&stream, channels, rate, 3840), Some(Kind::Dts), "{channels} ch at {rate}, period {period}");
        }
        for pc in [35, 8, 0x1f] {
            assert_eq!(sniff(&bursts(pc, 1000, 1024, 2), 2, 48_000, 960), Some(Kind::Other), "type {pc}");
        }
    }

    /// DTS-HD's length is in bytes, the 12-byte prefix in it and up to 15 pad
    /// bytes after: a payload of 1000 bytes is 1016, 0.33 ms of the carrier.
    #[test]
    fn a_dts_hd_burst_takes_its_length_in_bytes() {
        use crate::dts::spdif::tests::kodi_dtshd;
        let mut s = Sniffer::new(8, 192_000);
        s.push(&kodi_dtshd(&vec![0x5Au8; 1000], 8192));
        assert_eq!(s.bursts, 1);
        let got = s.burst_ms().unwrap();
        assert!((got - 1016.0 / 16.0 / 192.0).abs() < 0.0005, "{got}");
        // the core's, in bits: 1000 bytes
        let mut s = Sniffer::new(2, 48_000);
        s.push(&bursts(TYPE_DTS_512, 1000, 1024, 1));
        assert!((s.burst_ms().unwrap() - 1000.0 / 4.0 / 48.0).abs() < 0.0005);
    }

    /// Kodi's pause in a DTS-HD stream (type 3 bursts of three frames) and
    /// the stream stopping without one are marked as AC-3's are: a pause,
    /// data again, no burst where its period ended (`Late`) and none for
    /// two periods. The zeros past where a burst was due are the stream's
    /// time, as for AC-3 (`take_pause_frames`): a seek or a stall leaves the
    /// latency told as it was.
    #[test]
    fn a_dts_hd_stream_pauses_and_stops_with_its_time_counted() {
        use crate::dts::spdif::tests::kodi_dtshd;
        let frame = vec![0x5Au8; 1000];
        let one = kodi_dtshd(&frame, 8192);
        let period = one.len() / 2; // words
        let zeros = 2 * 16_384 * 3 / 2; // words
        let mut stream = one.repeat(3);
        let pause = kodi_pause(20, 8, 192_000, 3, 48_000).len() / 16;
        stream.extend(kodi_pause(20, 8, 192_000, 3, 48_000));
        stream.extend(one.repeat(2));
        stream.extend(vec![0u8; 2 * 16_384 * 3]);
        let mut s = Sniffer::new(8, 192_000);
        let (mut marks, mut held) = (Vec::new(), 0);
        for piece in stream.chunks(16 * 480) {
            let mut rest = piece;
            while !rest.is_empty() {
                let (k, m) = s.push_marked(rest);
                marks.extend(m);
                held += s.take_pause_frames();
                rest = &rest[k..];
            }
        }
        assert_eq!(marks, [Mark::Pause, Mark::Data, Mark::Late, Mark::Overdue]);
        assert_eq!(held, pause + (zeros + period - period) / 8, "frames of time held");
        assert_eq!(s.kind(), Some(Kind::Dts));
    }
}
