// SPDX-License-Identifier: LGPL-3.0-or-later
//! DTS out of the 16-bit carrier a player writes for passthrough (IEC 61937-5).
//!
//! The carrier is S16_LE PCM: each word, read little-endian and written back big-endian, is two
//! payload bytes in order, on any channel count. A burst is the preamble Pa Pb (`SYNC1`,
//! `SYNC2`), Pc (the data type in its 7 low bits, bit 7 the error flag, bits 8-12 the Type IV
//! repetition code) and Pd (the payload length: bytes for types 17, 21 and 22, bits for every
//! other type), then the payload.
//!
//! DTS is data types 11, 12 and 13 (the core, 512, 1024 and 2048 samples a burst) and 17 (Type
//! IV: a 12-byte start code and length, then the core and its extension substream). Each DTS
//! burst comes out as one [`Burst`]: its Pc, its frame (or none when the burst is flagged or a
//! Type IV burst does not carry the start code) and its repetition period, the time it stands
//! for in IEC 60958 frames (two carrier words each).
//!
//! What is not DTS is counted and its words are searched like any others: a pause, a null burst
//! or another format costs its four header words and nothing else. A sync pair whose DTS length
//! cannot fit its period is not a burst at all; the search goes on one word later, so a bogus
//! length never holds a stream back.
//!
//! Memory: the words held and one payload, both reserved when the unwrapper is made. Between
//! pushes at most one DTS burst (32768 words) is held, so pushes of a usual size allocate
//! nothing.

/// Burst preamble words Pa and Pb.
pub const SYNC1: u16 = 0xF872;
pub const SYNC2: u16 = 0x4E1F;
/// DTS core bursts: 512, 1024 and 2048 samples a frame.
pub const TYPE_CORE_512: u16 = 11;
pub const TYPE_CORE_1024: u16 = 12;
pub const TYPE_CORE_2048: u16 = 13;
/// DTS Type IV (DTS-HD).
pub const TYPE_HD: u16 = 17;
/// Null data and pause bursts.
pub const TYPE_NULL: u16 = 0;
pub const TYPE_PAUSE: u16 = 3;
/// Pc bit 7: the payload may contain errors.
pub const ERROR_FLAG: u16 = 0x0080;
/// The data type: Pc's 7 low bits.
pub const TYPE_MASK: u16 = 0x007F;
/// What every Type IV payload starts with, before the frame's BE16 length.
pub const HD_START: [u8; 10] = [0x01, 0, 0, 0, 0, 0, 0, 0, 0xFE, 0xFE];
/// `HD_START` and the length.
pub const HD_PREFIX: usize = 12;
/// The longest repetition period (Type IV code 5), in IEC 60958 frames.
pub const PERIOD_MAX: usize = 16_384;
/// The longest burst, in carrier words.
pub const BURST_WORDS_MAX: usize = 2 * PERIOD_MAX;
/// Words reserved for what is held.
pub const HOLD_RESERVE: usize = BURST_WORDS_MAX * 3 / 2;
/// Bytes reserved for one payload.
pub const PAYLOAD_RESERVE: usize = 2 * BURST_WORDS_MAX;

const HEADER_WORDS: usize = 4;

/// The data type of a Pc.
pub fn data_type(pc: u16) -> u16 {
    pc & TYPE_MASK
}

/// Whether a Pc's type is one of DTS's.
pub fn is_dts(pc: u16) -> bool {
    matches!(data_type(pc), TYPE_CORE_512 | TYPE_CORE_1024 | TYPE_CORE_2048 | TYPE_HD)
}

/// The repetition period of a DTS burst in IEC 60958 frames (2 carrier words each), or `None`
/// for a type that is not DTS or a Type IV code past 5. The error flag does not change it.
pub fn period(pc: u16) -> Option<usize> {
    match data_type(pc) {
        TYPE_CORE_512 => Some(512),
        TYPE_CORE_1024 => Some(1024),
        TYPE_CORE_2048 => Some(2048),
        TYPE_HD => {
            let code = (pc >> 8) & 0x1F;
            (code <= 5).then(|| 512 << code)
        }
        _ => None,
    }
}

/// The most payload bytes a burst of this Pc can carry: its period less the header, 0 when it
/// has no period.
pub fn capacity(pc: u16) -> usize {
    period(pc).map_or(0, |p| 4 * p - 2 * HEADER_WORDS)
}

/// The payload length in bytes Pd states for a type (bytes for 17, 21 and 22, bits otherwise).
pub fn payload_len(pc: u16, pd: u16) -> usize {
    match data_type(pc) {
        17 | 21 | 22 => pd as usize,
        _ => (pd as usize).div_ceil(8),
    }
}

/// One DTS burst.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Burst<'a> {
    /// The burst's Pc, all 16 bits.
    pub pc: u16,
    /// The DTS frame it carries, or `None` when none can be taken from it. Valid until the next
    /// push or request.
    pub frame: Option<&'a [u8]>,
    /// Its repetition period in IEC 60958 frames (`period`), 0 when it has none.
    pub period: usize,
}

/// Takes the DTS bursts out of a captured carrier. Push the capture, then ask for bursts until
/// there are none.
#[derive(Debug)]
pub struct Unwrapper {
    words: Vec<u16>,
    payload: Vec<u8>,
    /// Burst headers taken: DTS bursts, other formats, pauses and nulls.
    pub bursts: u64,
    /// DTS bursts handed out, with or without a frame.
    pub dts_bursts: u64,
    /// Headers of a type that is not DTS, a pause or null.
    pub other: u64,
    /// DTS bursts with the error flag (no frame).
    pub flagged: u64,
    /// Type IV bursts without the start code or with an impossible length (no frame).
    pub bad_prefix: u64,
    /// Sync pairs of a DTS type whose length cannot fit their period: not bursts.
    pub oversize: u64,
}

impl Default for Unwrapper {
    fn default() -> Self {
        Self::new()
    }
}

/// Where a request stops: the words before `keep` are done with.
enum Stop {
    Wait(usize),
    Record { keep: usize, pc: u16, frame: Option<(usize, usize)> },
}

impl Unwrapper {
    pub fn new() -> Self {
        Self {
            words: Vec::with_capacity(HOLD_RESERVE),
            payload: Vec::with_capacity(PAYLOAD_RESERVE),
            bursts: 0,
            dts_bursts: 0,
            other: 0,
            flagged: 0,
            bad_prefix: 0,
            oversize: 0,
        }
    }

    /// Takes captured interleaved S16_LE samples. An odd last byte is dropped.
    pub fn push_s16le(&mut self, bytes: &[u8]) {
        let add = bytes.len() / 2;
        let need = self.words.len() + add;
        if need > self.words.capacity() {
            self.words.reserve_exact(need - self.words.len());
        }
        self.words.extend(bytes.as_chunks::<2>().0.iter().map(|&b| u16::from_le_bytes(b)));
    }

    /// Drops every word held. The counters stay.
    pub fn reset(&mut self) {
        self.words.clear();
    }

    /// The words held now.
    pub fn held(&self) -> usize {
        self.words.len()
    }

    /// The words and payload bytes reserved now.
    pub fn storage(&self) -> (usize, usize) {
        (self.words.capacity(), self.payload.capacity())
    }

    /// The next DTS burst whose last payload word has come, if any.
    pub fn next_burst(&mut self) -> Option<Burst<'_>> {
        match self.scan() {
            Stop::Wait(keep) => {
                self.words.drain(..keep);
                None
            }
            Stop::Record { keep, pc, frame } => {
                self.words.drain(..keep);
                let period = period(pc).unwrap_or(0);
                Some(Burst { pc, frame: frame.map(|(a, b)| &self.payload[a..b]), period })
            }
        }
    }

    fn scan(&mut self) -> Stop {
        let n = self.words.len();
        let mut p = 0;
        loop {
            let found = (p..n.saturating_sub(1)).find(|&i| self.words[i] == SYNC1 && self.words[i + 1] == SYNC2);
            let Some(i) = found else {
                return Stop::Wait(n.saturating_sub(1).max(p.min(n)));
            };
            if i + HEADER_WORDS > n {
                return Stop::Wait(i);
            }
            let (pc, pd) = (self.words[i + 2], self.words[i + 3]);
            let len = payload_len(pc, pd);
            let end = i + HEADER_WORDS + len.div_ceil(2);
            let dts = is_dts(pc);
            if dts && len > capacity(pc) {
                self.oversize += 1;
                p = i + 1;
                continue;
            }
            if dts && end > n {
                return Stop::Wait(i);
            }
            self.bursts += 1;
            if !dts {
                if !matches!(data_type(pc), TYPE_NULL | TYPE_PAUSE) {
                    self.other += 1;
                }
                p = i + HEADER_WORDS;
                continue;
            }
            self.dts_bursts += 1;
            let frame = self.frame(pc, i + HEADER_WORDS, len);
            return Stop::Record { keep: end, pc, frame };
        }
    }

    /// The frame of the DTS burst whose `len` payload bytes start at word `at`, copied to the
    /// payload store: its place there.
    fn frame(&mut self, pc: u16, at: usize, len: usize) -> Option<(usize, usize)> {
        if pc & ERROR_FLAG != 0 {
            self.flagged += 1;
            return None;
        }
        if data_type(pc) != TYPE_HD {
            self.copy(at, len);
            return Some((0, len));
        }
        // Type IV: the start code, the BE16 length, then that many bytes of frame
        let n = if len >= HD_PREFIX {
            self.copy(at, HD_PREFIX);
            let n = u16::from_be_bytes([self.payload[10], self.payload[11]]) as usize;
            (self.payload[..10] == HD_START && n > 0 && HD_PREFIX + n <= len).then_some(n)
        } else {
            None
        };
        let Some(n) = n else {
            self.bad_prefix += 1;
            return None;
        };
        self.copy(at + HD_PREFIX / 2, n);
        Some((0, n))
    }

    /// Puts the `len` payload bytes from word `at` in the payload store.
    fn copy(&mut self, at: usize, len: usize) {
        self.payload.clear();
        let words = &self.words[at..at + len.div_ceil(2)];
        self.payload.extend(words.iter().flat_map(|w| w.to_be_bytes()));
        self.payload.truncate(len);
    }
}

/// The reference model of Kodi's DTS packing: one burst padded to its period, as the carrier's
/// S16_LE bytes (test support).
#[cfg(any(test, feature = "test-support"))]
pub mod tests {
    use super::*;

    /// A burst's words, padded with zeros to `period` IEC 60958 frames, as S16_LE bytes. Each
    /// pair of payload bytes is one word, high byte first; an odd last byte pairs with a 0.
    fn burst(pc: u16, pd: u16, payload: &[u8], period: usize) -> Vec<u8> {
        let mut words = vec![SYNC1, SYNC2, pc, pd];
        words.extend(payload.chunks(2).map(|c| u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)])));
        assert!(words.len() <= 2 * period, "{} words do not fit a period of {period}", words.len());
        words.resize(2 * period, 0);
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// A frame as Kodi sends DTS-HD: type 17 of `period` (512 * 2^s, s up to 5), the start code
    /// and the frame's length before it, Pd in bytes rounded up to 8 past a multiple of 16.
    pub fn kodi_dtshd(frame: &[u8], period: usize) -> Vec<u8> {
        let code = (0..=5u16).find(|&s| 512usize << s == period).unwrap_or_else(|| panic!("no Type IV code for a period of {period}"));
        let mut data = HD_START.to_vec();
        data.extend((frame.len() as u16).to_be_bytes());
        data.extend(frame);
        let s = data.len();
        let pd = (((s + 23) & !15) - 8) as u16;
        burst(TYPE_HD | code << 8, pd, &data, period)
    }

    /// A frame as Kodi sends a DTS core: type `t` (11, 12 or 13), Pd in bits.
    pub fn kodi_dts_core(frame: &[u8], t: u16) -> Vec<u8> {
        let period = 512usize << (t - TYPE_CORE_512);
        assert!(matches!(t, 11..=13), "not a core type: {t}");
        assert!(frame.len() <= 4 * period - 8, "a frame of {} bytes does not fit type {t}", frame.len());
        burst(t, (8 * frame.len()) as u16, frame, period)
    }
}

#[cfg(test)]
mod unit {
    use super::tests::{kodi_dts_core, kodi_dtshd};
    use super::*;

    /// Synthetic frame `i`: 1000 + 37 i bytes, one more when `i` is odd.
    fn synthetic(i: usize) -> Vec<u8> {
        (0..1000 + 37 * i + i % 2).map(|k| ((7 * k + 13 * i) % 256) as u8).collect()
    }

    /// Pushes `stream` in pieces of `r` bytes, taking every burst after each push.
    fn run(u: &mut Unwrapper, stream: &[u8], r: usize) -> Vec<Option<Vec<u8>>> {
        let mut got = Vec::new();
        for piece in stream.chunks(r) {
            u.push_s16le(piece);
            while let Some(b) = u.next_burst() {
                got.push(b.frame.map(<[u8]>::to_vec));
            }
        }
        got
    }

    fn le(words: &[u16]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    fn counts(u: &Unwrapper) -> [u64; 6] {
        [u.bursts, u.dts_bursts, u.other, u.flagged, u.bad_prefix, u.oversize]
    }

    #[test]
    fn type_17_frames_come_out_whole_on_any_carrier_and_any_read_size() {
        let frames: Vec<Vec<u8>> = (0..12).map(synthetic).collect();
        for period in [8192, 2048, 512, 16_384] {
            let stream: Vec<u8> = frames.iter().flat_map(|f| kodi_dtshd(f, period)).collect();
            for r in [6, 4096, 49_152] {
                let mut u = Unwrapper::new();
                let got = run(&mut u, &stream, r);
                let want: Vec<_> = frames.iter().cloned().map(Some).collect();
                assert_eq!(got, want, "period {period}, reads of {r}");
                assert_eq!((u.bursts, u.dts_bursts, u.other, u.bad_prefix, u.flagged), (12, 12, 0, 0, 0));
            }
        }
    }

    #[test]
    fn core_frames_count_their_length_in_bits() {
        let frames: Vec<Vec<u8>> = (0..6).map(synthetic).collect();
        for t in [11, 12, 13] {
            let stream: Vec<u8> = frames.iter().flat_map(|f| kodi_dts_core(f, t)).collect();
            for r in [6, 1920, 49_152] {
                let mut u = Unwrapper::new();
                assert_eq!(run(&mut u, &stream, r), frames.iter().cloned().map(Some).collect::<Vec<_>>(), "type {t}, reads of {r}");
            }
        }
    }

    #[test]
    fn the_period_comes_from_the_type_and_the_subtype() {
        assert_eq!([11, 12, 13].map(period), [Some(512), Some(1024), Some(2048)]);
        let hd: Vec<_> = (0..8u16).map(|s| period(17 | s << 8)).collect();
        assert_eq!(hd, [Some(512), Some(1024), Some(2048), Some(4096), Some(8192), Some(16_384), None, None]);
        assert_eq!([1, 22, 3].map(period), [None, None, None]);
        assert_eq!(period(11 | ERROR_FLAG), Some(512));
        assert_eq!(period(17 | 4 << 8 | ERROR_FLAG | 0xE000), Some(8192));
        assert_eq!([11, 12, 13, 17, 17 | 5 << 8, 17 | 6 << 8, 21].map(capacity), [2040, 4088, 8184, 2040, 65_528, 0, 0]);
        let mut u = Unwrapper::new();
        u.push_s16le(&kodi_dtshd(&synthetic(0), 8192));
        let b = u.next_burst().unwrap();
        assert_eq!((b.period, b.pc), (8192, 0x0411));
    }

    #[test]
    fn the_packers_lay_bursts_out_as_kodi_does() {
        let one = kodi_dtshd(&vec![0x5A; 1000], 8192);
        assert_eq!(one.len(), 32_768);
        let w = |k: usize| u16::from_le_bytes([one[2 * k], one[2 * k + 1]]);
        assert_eq!((w(0), w(1), w(2), w(3)), (SYNC1, SYNC2, 0x0411, 1016));
        assert_eq!((one[9], one[8]), (0x01, 0x00), "payload byte 0 is word 4's high byte");
        assert_eq!((one[19], one[18]), (0x03, 0xE8), "the length is BE16 in word 9");
        let core = kodi_dts_core(&[1, 2, 3], 11);
        assert_eq!(core.len(), 2048);
        assert_eq!(core[..14], [0x72, 0xF8, 0x1F, 0x4E, 11, 0, 24, 0, 2, 1, 0, 3, 0, 0]);
    }

    #[test]
    fn a_flagged_burst_has_no_frame() {
        let mut stream: Vec<u8> = (0..3).flat_map(|i| kodi_dtshd(&synthetic(i), 8192)).collect();
        stream[2 * 16_384 + 4] |= 0x80;
        let mut u = Unwrapper::new();
        let got = run(&mut u, &stream, 4096);
        assert_eq!(got, [Some(synthetic(0)), None, Some(synthetic(2))]);
        assert_eq!((u.flagged, u.bad_prefix, u.dts_bursts), (1, 0, 3));
    }

    #[test]
    fn a_type_17_burst_that_is_not_kodis_has_no_frame() {
        let good = kodi_dtshd(&synthetic(0), 8192);
        let mut spoiled = good.clone();
        spoiled[9] ^= 0xFF;
        let mut long = good.clone();
        long[19] = 0xFF;
        let stream = [good.clone(), spoiled, long, good].concat();
        let mut u = Unwrapper::new();
        assert_eq!(run(&mut u, &stream, 4096), [Some(synthetic(0)), None, None, Some(synthetic(0))]);
        assert_eq!((u.bad_prefix, u.flagged), (2, 0));
    }

    #[test]
    fn a_type_17_frame_of_no_bytes_or_a_short_payload_is_not_kodis() {
        // N = 0
        let mut zero = kodi_dtshd(&[], 512);
        let mut u = Unwrapper::new();
        assert_eq!(run(&mut u, &zero, 4096), [None]);
        // Pd under the prefix
        zero[6] = 11;
        assert_eq!(run(&mut u, &zero, 4096), [None]);
        assert_eq!(u.bad_prefix, 2);
        // a length shorter than the frame gives the shorter frame
        let mut short = kodi_dtshd(&synthetic(0), 512);
        short[18] = 0xE0; // N = 0x03E0 = 992 of 1000
        assert_eq!(run(&mut u, &short, 4096), [Some(synthetic(0)[..992].to_vec())]);
    }

    #[test]
    fn other_bursts_are_counted_and_skipped() {
        let hd = kodi_dtshd(&synthetic(0), 2048);
        let others = le(&[SYNC1, SYNC2, 21, 0, SYNC1, SYNC2, 3, 32, 0, SYNC1, SYNC2, 22, 0, SYNC1, SYNC2, 35, 0]);
        let stream = [hd.clone(), others, hd].concat();
        let mut u = Unwrapper::new();
        assert_eq!(run(&mut u, &stream, 1920), [Some(synthetic(0)), Some(synthetic(0))]);
        assert_eq!((u.bursts, u.dts_bursts, u.other), (6, 2, 3));
    }

    #[test]
    fn the_payload_of_another_format_is_searched() {
        // an E-AC-3 header claiming 4000 bytes, a DTS core burst inside its "payload"
        let core = kodi_dts_core(&[9, 8, 7, 6], 11);
        let stream = [le(&[SYNC1, SYNC2, 21, 4000]), core].concat();
        let mut u = Unwrapper::new();
        assert_eq!(run(&mut u, &stream, 2), [Some(vec![9, 8, 7, 6])]);
        assert_eq!(counts(&u), [2, 1, 1, 0, 0, 0]);
    }

    #[test]
    fn a_burst_cut_short_waits_for_the_rest() {
        let one = kodi_dtshd(&synthetic(0), 8192);
        let mut u = Unwrapper::new();
        u.push_s16le(&one[..1008]);
        assert!(u.next_burst().is_none());
        u.push_s16le(&one[1008..1018]);
        assert!(u.next_burst().is_none());
        u.push_s16le(&one[1018..]);
        assert_eq!(u.next_burst().unwrap().frame, Some(&synthetic(0)[..]));
        assert!(u.next_burst().is_none());
        assert_eq!(u.bursts, 1, "counted once, when it completed");
    }

    #[test]
    fn a_burst_comes_out_with_its_last_payload_word() {
        let f = synthetic(1); // 1038 bytes: S = 1050, Pd = 1064, 532 payload words
        let one = kodi_dtshd(&f, 8192);
        let end = 2 * (4 + 532);
        let mut u = Unwrapper::new();
        u.push_s16le(&one[..end - 2]);
        assert!(u.next_burst().is_none());
        u.push_s16le(&one[end - 2..end]);
        assert_eq!(u.next_burst().unwrap().frame, Some(&f[..]));
        assert_eq!(u.held(), 0);
    }

    #[test]
    fn an_impossible_length_is_not_a_burst_and_never_waits() {
        // type 11 claiming 2041 bytes, then a real burst starting at the claimed SYNC2's word
        let core = kodi_dts_core(&[1, 2], 11);
        let stream = [le(&[SYNC1, SYNC2, 11, 8 * 2041]), core.clone()].concat();
        let mut u = Unwrapper::new();
        assert_eq!(run(&mut u, &stream, 10), [Some(vec![1, 2])]);
        assert_eq!(counts(&u), [1, 1, 0, 0, 0, 1]);
        // a sync pair overlapping: F872 F872 4E1F ... the search resumes one word later
        let stream = [le(&[SYNC1, SYNC2, 17 | 6 << 8, 1]), le(&[SYNC1]), core].concat();
        let mut u = Unwrapper::new();
        assert_eq!(run(&mut u, &stream, 4096), [Some(vec![1, 2])]);
        assert_eq!(u.oversize, 1);
        // type 17 code 6 with Pd 0 fits: no frame, period 0
        let mut u = Unwrapper::new();
        u.push_s16le(&le(&[SYNC1, SYNC2, 17 | 6 << 8, 0]));
        let b = u.next_burst().unwrap();
        assert_eq!((b.frame, b.period, b.pc), (None, 0, 17 | 6 << 8));
        assert_eq!(u.bad_prefix, 1);
    }

    #[test]
    fn a_header_split_across_pushes_waits_for_its_words() {
        let core = kodi_dts_core(&[5, 6, 7], 12);
        let mut u = Unwrapper::new();
        for k in [1, 2, 3] {
            u.push_s16le(&core[2 * (k - 1)..2 * k]);
            assert!(u.next_burst().is_none());
            assert_eq!(u.held(), k, "the partial header is kept");
        }
        u.push_s16le(&core[6..]);
        assert_eq!(u.next_burst().unwrap().frame, Some(&[5u8, 6, 7][..]));
    }

    #[test]
    fn zeros_and_pauses_cost_nothing_and_a_lone_word_is_kept() {
        let mut u = Unwrapper::new();
        u.push_s16le(&vec![0; 960]);
        assert!(u.next_burst().is_none());
        assert_eq!(u.held(), 1);
        let pause = le(&[SYNC1, SYNC2, 3, 32, 480, 0]);
        u.push_s16le(&pause.repeat(160));
        assert!(u.next_burst().is_none());
        assert_eq!(counts(&u), [160, 0, 0, 0, 0, 0]);
        assert!(u.held() <= 1);
        u.push_s16le(&le(&[SYNC1]));
        assert!(u.next_burst().is_none());
        assert_eq!(u.held(), 1, "a SYNC1 at the end waits for its SYNC2");
    }

    #[test]
    fn a_core_burst_may_be_empty_or_odd_and_is_not_checked() {
        let mut u = Unwrapper::new();
        let stream = [kodi_dts_core(&[], 11), kodi_dts_core(&[1, 2, 3], 13)].concat();
        assert_eq!(run(&mut u, &stream, 4096), [Some(vec![]), Some(vec![1, 2, 3])]);
        // Pd in bits rounds up to whole bytes
        u.push_s16le(&le(&[SYNC1, SYNC2, 11, 9, 0xABCD]));
        assert_eq!(u.next_burst().unwrap().frame, Some(&[0xAB, 0xCD][..]));
    }

    #[test]
    fn an_odd_byte_is_dropped_not_carried() {
        let core = kodi_dts_core(&[1, 2, 3, 4], 11);
        let mut u = Unwrapper::new();
        u.push_s16le(&[0x55]); // dropped
        u.push_s16le(&core);
        assert_eq!(u.next_burst().unwrap().frame, Some(&[1u8, 2, 3, 4][..]));
        let mut u = Unwrapper::new();
        u.push_s16le(&core[..7]); // three words; the seventh byte is dropped
        assert!(u.next_burst().is_none());
        assert_eq!(u.held(), 3);
    }

    #[test]
    fn a_reset_drops_the_words_and_keeps_the_counters() {
        let one = kodi_dtshd(&synthetic(0), 8192);
        let mut u = Unwrapper::new();
        run(&mut u, &[one.clone(), one[..2000].to_vec()].concat(), 4096);
        assert!(u.held() > 0);
        let before = counts(&u);
        u.reset();
        assert_eq!((u.held(), counts(&u)), (0, before));
        u.push_s16le(&one[2000..]);
        assert!(u.next_burst().is_none(), "the cut burst is lost whole");
        assert_eq!(run(&mut u, &one, 4096), [Some(synthetic(0))]);
    }

    #[test]
    fn a_long_but_possible_length_takes_the_padding_with_it() {
        let mut core = kodi_dts_core(&[1, 2, 3, 4], 11);
        core[6..8].copy_from_slice(&(8u16 * 10).to_le_bytes());
        let mut u = Unwrapper::new();
        u.push_s16le(&core);
        assert_eq!(u.next_burst().unwrap().frame, Some(&[1u8, 2, 3, 4, 0, 0, 0, 0, 0, 0][..]));
    }

    fn xorshift32(x: &mut u32) -> u32 {
        *x ^= *x << 13;
        *x ^= *x >> 17;
        *x ^= *x << 5;
        *x
    }

    #[test]
    fn what_is_held_stays_bounded_on_garbage() {
        let mut x = 0x2468_ACE1u32;
        let mut u = Unwrapper::new();
        let mut most = 0;
        for k in 0..400usize {
            let mut w: Vec<u16> = (0..2000).map(|_| xorshift32(&mut x) as u16).collect();
            for a in (0..=1940).step_by(97) {
                let pc = [17 | 5 << 8, 17, 13, 11, 0x91][(k + a) % 5];
                let pd = 0xFFF0 | (xorshift32(&mut x) as u16 & 0xF);
                w[a..a + 4].copy_from_slice(&[SYNC1, SYNC2, pc, pd]);
            }
            u.push_s16le(&le(&w));
            while u.next_burst().is_some() {}
            most = most.max(u.held());
        }
        assert!(most < HOLD_RESERVE, "{most} words held");
        assert!(u.oversize > 0);
        let (words, bytes) = u.storage();
        assert!(words <= HOLD_RESERVE + 2000 && bytes <= PAYLOAD_RESERVE, "{words} words, {bytes} bytes");
    }

    fn xorshift64(x: &mut u64) -> u64 {
        *x ^= *x << 13;
        *x ^= *x >> 7;
        *x ^= *x << 17;
        *x
    }

    /// The integration fuzz's shape (`tests/dts_unwrapper.rs`), fewer rounds, odd reads too.
    #[test]
    fn noise_full_of_dts_headers_never_breaks_the_unwrapper() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let below = |n: u64, x: &mut u64| if n == 0 { 0 } else { xorshift64(x) % n };
        let mut u = Unwrapper::new();
        for _ in 0..300 {
            let n = 1 + below(5000, &mut x) as usize;
            let mut w: Vec<u16> = (0..n).map(|_| xorshift64(&mut x) as u16).collect();
            let mut a = 0;
            while a < n.saturating_sub(4) {
                let pc = [11, 12, 13, 17, 17 | 5 << 8, 17 | 4 << 8][below(6, &mut x) as usize];
                let pd = xorshift64(&mut x) as u16;
                w[a..a + 4].copy_from_slice(&[SYNC1, SYNC2, pc, pd]);
                a += 61;
            }
            let bytes = le(&w);
            let r = 1 + below(9000, &mut x) as usize;
            for piece in bytes.chunks(r) {
                u.push_s16le(piece);
                while let Some(b) = u.next_burst() {
                    assert!(b.frame.is_none_or(|f| f.len() <= capacity(b.pc)));
                }
                assert!(u.held() < BURST_WORDS_MAX + r);
            }
        }
        assert!(u.oversize > 0 && u.bursts > 0);
    }

    #[test]
    fn steady_state_pushes_allocate_nothing() {
        let frames: Vec<Vec<u8>> = (0..12).map(synthetic).collect();
        let hd: Vec<u8> = frames.iter().flat_map(|f| kodi_dtshd(f, 8192)).collect();
        let core: Vec<u8> = frames.iter().flat_map(|f| kodi_dts_core(f, 11)).collect();
        for (stream, r) in [(hd, 7680), (core, 1920)] {
            let mut u = Unwrapper::new();
            let mut n = 0;
            let allocs = crate::alloc_count::count(|| {
                for piece in stream.chunks(r) {
                    u.push_s16le(piece);
                    while let Some(b) = u.next_burst() {
                        n += b.frame.map_or(0, |_| 1);
                    }
                }
                u.reset();
            });
            assert_eq!((allocs, n), (0, 12));
        }
    }
}
