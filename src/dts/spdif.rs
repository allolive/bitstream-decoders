// SPDX-License-Identifier: LGPL-3.0-or-later
//! DTS out of what Kodi's passthrough writes: IEC 61937 bursts (sync F872
//! 4E1F) of the core's data types 11, 12 and 13 (512, 1024 or 2048 samples
//! a burst, Pd counts bits, two channels at the stream's rate, the frame in
//! the payload) or of DTS-HD's type 17 (Pd counts bytes). Read from Kodi's
//! `AEBitstreamPacker.cpp` and `AEPackIEC61937.cpp`:
//!
//! - type 17 carries a 10-byte start code (`01 00 00 00 00 00 00 00 fe fe`),
//!   the frame's length N as a big-endian 16-bit word, and then the frame:
//!   the core and the extension substream (EXSS) after it, N bytes. Pd is
//!   `((12 + N + 0x17) & !0xf) - 8`, so up to 15 zero bytes follow the frame
//!   inside it. Pc's high byte says the repetition period, `512 << subtype`
//!   frames of the carrier, subtype 0 to 5; the burst is padded with zeros
//!   to `2 * period` words. Master Audio and DTS:X on it go as eight
//!   channels at 192 kHz (period 8192: 2048 frames, 10.67 ms), High
//!   Resolution as two (period 2048);
//! - the words are the frame's bytes swapped in pairs, as for every type
//!   Kodi packs on a little-endian host: read as S16_LE and written out
//!   big-endian they give the bytes back, whatever the channel count (the
//!   bursts run through the words in order);
//! - a core frame exactly the size of its burst is written by Kodi raw, with
//!   no IEC header: not a burst, not found here (none is known to exist).
//!
//! Only the 16-bit big-endian core (sync 7FFE8001) is decoded further on
//! (`frame::split`); Kodi hands the other framings over unchanged and they
//! are refused there, never played.

use crate::iec::{self, TYPE_DTS_512, TYPE_DTS_1024, TYPE_DTS_2048, TYPE_DTSHD};
#[cfg(any(test, feature = "test-support"))]
use crate::iec::{SYNC_A, SYNC_B};
use std::ops::Range;

/// Where a type-17 payload starts: Kodi's start code and the frame's length.
pub const HD_PREFIX: usize = 12;
const HD_START: [u8; 10] = [0x01, 0, 0, 0, 0, 0, 0, 0, 0xfe, 0xfe];
/// The largest period Kodi packs (`CAEPackIEC61937::PackDTSHD`, subtype 5).
const MOST_PERIOD: usize = 16_384;
/// The longest burst, in words: its header and the most a period holds.
/// Pd is 16 bits, but no burst is longer than its period (`2 * period`
/// words), so this bounds what is ever waited for.
const MOST_WORDS: usize = 2 * MOST_PERIOD;
/// Room made once for the words gathered (the longest burst and a read
/// besides) and the payload handed out; nothing is allocated per burst, and
/// the pages are only touched as far as the bursts really go (a Master
/// Audio burst is a few kilobytes).
const WORDS_ROOM: usize = MOST_WORDS + MOST_WORDS / 2;
const PAYLOAD_ROOM: usize = 2 * MOST_WORDS;

/// The repetition period of a DTS burst of data type `pc`, in frames of
/// Kodi's carrier (its burst is `2 * period` words): 512, 1024 or 2048 for
/// the core types; `512 << subtype` for type 17. None for another type or a
/// subtype Kodi never writes.
pub fn period_frames(pc: u16) -> Option<usize> {
    match pc & 0x7f {
        t @ TYPE_DTS_512..=TYPE_DTS_2048 => Some(512usize << (t - TYPE_DTS_512)),
        TYPE_DTSHD => {
            let subtype = (pc >> 8) as usize & 0x1f;
            (subtype <= 5).then(|| 512 << subtype)
        }
        _ => None,
    }
}

/// Whether `pc` is a type this unwraps.
pub fn is_dts(pc: u16) -> bool {
    matches!(pc & 0x7f, TYPE_DTS_512 | TYPE_DTS_1024 | TYPE_DTS_2048 | TYPE_DTSHD)
}

/// The most payload bytes a burst of `pc` can hold: its period less its
/// 8-byte header (IEC 61937 two 16-bit words and Pc, Pd), in the carrier's
/// 4 bytes a frame of two channels.
fn most_bytes(pc: u16) -> usize {
    period_frames(pc).map_or(0, |p| p * 4 - 8)
}

/// One DTS burst.
pub struct Burst<'a> {
    /// Its Pc, error flag and subtype included.
    pub pc: u16,
    /// The DTS frame in it: the core, and for type 17 the extension substream
    /// after it. None when there is no frame to decode: the burst was flagged
    /// in error, or its type-17 prefix or length is not Kodi's.
    pub frame: Option<&'a [u8]>,
    /// Its repetition period in frames of the carrier (`period_frames`), the
    /// time it stands for, 0 for a subtype Kodi never writes.
    pub period: usize,
}

pub struct Unwrapper {
    words: Vec<u16>,
    /// The last payload handed out.
    payload: Vec<u8>,
    pub bursts: u64,
    /// Bursts of types 11, 12, 13 and 17.
    pub dts_bursts: u64,
    /// Bursts of another format, pauses (types 0 and 3) left out.
    pub other: u64,
    /// DTS bursts flagged in error (IEC 61937-1): not decoded.
    pub flagged: u64,
    /// Type-17 bursts without Kodi's start code or with a length that does
    /// not fit: not decoded.
    pub bad_prefix: u64,
    /// Sync words in front of a DTS type whose length no burst of it can
    /// have: not burst headers after all.
    pub oversize: u64,
}

impl Default for Unwrapper {
    fn default() -> Self {
        Self {
            words: Vec::with_capacity(WORDS_ROOM),
            payload: Vec::with_capacity(PAYLOAD_ROOM),
            bursts: 0,
            dts_bursts: 0,
            other: 0,
            flagged: 0,
            bad_prefix: 0,
            oversize: 0,
        }
    }
}

/// The frame in a type-17 payload: after Kodi's start code and its length.
fn hd_frame(payload: &[u8]) -> Option<Range<usize>> {
    let head = payload.get(..HD_PREFIX)?;
    if head[..10] != HD_START {
        return None;
    }
    let n = u16::from_be_bytes([head[10], head[11]]) as usize;
    (n > 0 && HD_PREFIX + n <= payload.len()).then_some(HD_PREFIX..HD_PREFIX + n)
}

impl Unwrapper {
    pub fn reset(&mut self) {
        self.words.clear();
    }

    /// Takes interleaved S16_LE frames as they arrive. Whatever the caller
    /// takes out after each push (`next_burst` until it gives none) is all
    /// that stays: the words held never go past a burst and the push.
    pub fn push_s16le(&mut self, bytes: &[u8]) {
        self.words.extend(bytes.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes([b[0], b[1]])));
    }

    /// The next whole DTS burst, if one has arrived. Other bursts are
    /// counted, their payloads not waited for.
    pub fn next_burst(&mut self) -> Option<Burst<'_>> {
        let mut at = 0;
        let mut found: Option<(u16, Option<Range<usize>>)> = None;
        loop {
            let b = match iec::next_burst(&self.words, at) {
                Ok(b) => b,
                Err(keep) => {
                    at = keep;
                    break;
                }
            };
            let ours = is_dts(b.pc);
            if ours && b.bytes > most_bytes(b.pc) {
                // not a burst header after all (a sync word in the sound, or
                // in a payload): never waited for
                self.oversize += 1;
                at = b.at + 1;
                continue;
            }
            if ours && b.end > self.words.len() {
                at = b.at;
                break;
            }
            self.bursts += 1;
            if ours {
                self.dts_bursts += 1;
                self.payload.clear();
                let mut frame = None;
                if iec::flagged(b.pc) {
                    // flagged in error: no frame in it, its time silence
                    self.flagged += 1;
                } else {
                    self.payload.extend(self.words[b.at + 4..b.end].iter().flat_map(|w| w.to_be_bytes()));
                    self.payload.truncate(b.bytes);
                    frame = if b.pc & 0x7f == TYPE_DTSHD { hd_frame(&self.payload) } else { Some(0..self.payload.len()) };
                    self.bad_prefix += frame.is_none() as u64;
                }
                at = b.end;
                found = Some((b.pc, frame));
                break;
            }
            at = b.at + 4;
            if !iec::is_pause(b.pc) {
                self.other += 1;
            }
        }
        self.words.drain(..at);
        found.map(|(pc, frame)| Burst { pc, frame: frame.map(|r| &self.payload[r]), period: period_frames(pc).unwrap_or(0) })
    }
}

#[cfg(any(test, feature = "test-support"))]
#[allow(dead_code, unused_imports)]
pub mod tests {
    use super::*;
    use crate::iec::{TYPE_EAC3, TYPE_MAT};

    /// What Kodi writes for one DTS-HD frame of `period` (`m_dtsPeriod`:
    /// 512 to 16384) as S16_LE words, `2 * period` of them
    /// (`CAEBitstreamPacker::PackDTSHD` and `CAEPackIEC61937::PackDTSHD`):
    /// the start code and the big-endian length, then the frame, Pd as
    /// Kodi's formula has it, the data swapped to words that read back
    /// big-endian, the rest of the period zeros.
    pub fn kodi_dtshd(frame: &[u8], period: usize) -> Vec<u8> {
        let subtype = (0u32..=5).find(|s| 512usize << s == period).expect("a period Kodi packs") as u16;
        let mut data = HD_START.to_vec();
        data.extend((frame.len() as u16).to_be_bytes());
        data.extend_from_slice(frame);
        let size = data.len();
        let pd = ((size + 0x17) & !0x0f) - 0x08;
        let mut words = vec![SYNC_A, SYNC_B, TYPE_DTSHD | subtype << 8, pd as u16];
        data.resize(size.div_ceil(2) * 2, 0);
        words.extend(data.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)));
        assert!(words.len() <= 2 * period, "{} bytes in a period of {period}", size);
        words.resize(2 * period, 0);
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// The same for a core frame of type `pc` (11, 12 or 13: 512, 1024 or
    /// 2048 samples, two channels at the core's rate): Pd in bits
    /// (`CAEPackIEC61937::PackDTS`).
    pub fn kodi_dts_core(frame: &[u8], pc: u16) -> Vec<u8> {
        let period = 512 << (pc - TYPE_DTS_512);
        assert!(frame.len() <= period * 4 - 8, "a frame Kodi would write raw");
        let mut words = vec![SYNC_A, SYNC_B, pc, (frame.len() << 3) as u16];
        let mut data = frame.to_vec();
        data.resize(data.len().div_ceil(2) * 2, 0);
        words.extend(data.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)));
        words.resize(2 * period, 0);
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    fn frames(n: usize) -> Vec<Vec<u8>> {
        // odd and even lengths, as a variable bitrate gives
        (0..n).map(|i| (0..1000 + 37 * i + i % 2).map(|k| (k * 7 + i * 13) as u8).collect()).collect()
    }

    fn run(stream: &[u8], read: usize) -> (Unwrapper, Vec<Option<Vec<u8>>>) {
        let mut u = Unwrapper::default();
        let mut got = Vec::new();
        for piece in stream.chunks(read) {
            u.push_s16le(piece);
            while let Some(b) = u.next_burst() {
                got.push(b.frame.map(<[u8]>::to_vec));
            }
        }
        (u, got)
    }

    #[test]
    fn dts_hd_frames_come_out_whole_on_either_carrier_and_any_read_size() {
        let frames = frames(12);
        // Master Audio: 8 channels at 192 kHz, period 8192; High Resolution: 2 channels, 2048
        for period in [8192, 2048, 512, 16_384] {
            let stream: Vec<u8> = frames.iter().flat_map(|f| kodi_dtshd(f, period)).collect();
            for read in [6usize, 4096, 49_152] {
                let (u, got) = run(&stream, read);
                let want: Vec<Option<Vec<u8>>> = frames.iter().map(|f| Some(f.clone())).collect();
                assert_eq!(got, want, "period {period} read {read}");
                assert_eq!((u.bursts, u.dts_bursts, u.other, u.bad_prefix, u.flagged), (12, 12, 0, 0, 0));
            }
        }
    }

    #[test]
    fn core_frames_count_their_length_in_bits() {
        let frames = frames(6);
        for pc in [TYPE_DTS_512, TYPE_DTS_1024, TYPE_DTS_2048] {
            let stream: Vec<u8> = frames.iter().flat_map(|f| kodi_dts_core(f, pc)).collect();
            for read in [6usize, 1920, 49_152] {
                let (_, got) = run(&stream, read);
                let want: Vec<Option<Vec<u8>>> = frames.iter().map(|f| Some(f.clone())).collect();
                assert_eq!(got, want, "type {pc} read {read}");
            }
        }
    }

    #[test]
    fn the_period_comes_from_the_type_and_the_subtype() {
        assert_eq!([TYPE_DTS_512, TYPE_DTS_1024, TYPE_DTS_2048].map(period_frames), [Some(512), Some(1024), Some(2048)]);
        assert_eq!((0..8).map(|s| period_frames(TYPE_DTSHD | s << 8)).collect::<Vec<_>>(), [Some(512), Some(1024), Some(2048), Some(4096), Some(8192), Some(16_384), None, None]);
        assert_eq!((period_frames(1), period_frames(TYPE_MAT), period_frames(3)), (None, None, None));
        let mut u = Unwrapper::default();
        u.push_s16le(&kodi_dtshd(&frames(1)[0], 8192));
        assert_eq!(u.next_burst().map(|b| (b.period, b.pc)), Some((8192, 0x0411)));
    }

    /// A burst flagged in error holds no frame (its time is silence), and
    /// the ones around it are not touched.
    #[test]
    fn a_flagged_burst_has_no_frame() {
        let frames = frames(3);
        let mut stream: Vec<u8> = frames.iter().flat_map(|f| kodi_dtshd(f, 8192)).collect();
        stream[2 * 16_384 + 4] |= 0x80; // the second burst's Pc, low byte
        let (u, got) = run(&stream, 4096);
        assert_eq!(got, [Some(frames[0].clone()), None, Some(frames[2].clone())]);
        assert_eq!((u.flagged, u.bad_prefix), (1, 0));
    }

    /// Without Kodi's start code, or with a length past the payload, a
    /// type-17 burst is counted and gives no frame; never searched for a
    /// core's sync.
    #[test]
    fn a_type_17_burst_that_is_not_kodis_has_no_frame() {
        let frame = frames(1).remove(0);
        let good = kodi_dtshd(&frame, 8192);
        // the start code's first byte (word 4 of the burst, as little-endian bytes: [low, high])
        let mut spoiled = good.clone();
        spoiled[8 + 1] ^= 0xff;
        // a length of more than the payload: payload byte 10 is the high byte of N (word 5 of the
        // burst, bytes 18 and 19, the high byte of the word second)
        let mut long = good.clone();
        long[2 * 9 + 1] = 0xff;
        let (u, got) = run(&[good.clone(), spoiled, long, good].concat(), 4096);
        assert_eq!(got, [Some(frame.clone()), None, None, Some(frame)]);
        assert_eq!(u.bad_prefix, 2);
    }

    /// Bursts of other formats and pauses go by; the DTS ones around them
    /// come out.
    #[test]
    fn other_bursts_are_counted_and_skipped() {
        let frame = frames(1).remove(0);
        let words = [SYNC_A, SYNC_B, TYPE_EAC3, 0, SYNC_A, SYNC_B, 3, 32, 0, SYNC_A, SYNC_B, TYPE_MAT, 0, SYNC_A, SYNC_B, 35, 0];
        let stream = [kodi_dtshd(&frame, 2048), words.iter().flat_map(|w| w.to_le_bytes()).collect(), kodi_dtshd(&frame, 2048)].concat();
        let (u, got) = run(&stream, 1920);
        assert_eq!(got, [Some(frame.clone()), Some(frame)]);
        assert_eq!((u.bursts, u.dts_bursts, u.other), (6, 2, 3));
    }

    /// A burst is given once its payload is all in, not before; a stream
    /// that stops inside one gives nothing for it.
    #[test]
    fn a_burst_cut_short_waits_for_the_rest() {
        let frame = frames(1).remove(0);
        let burst = kodi_dtshd(&frame, 8192);
        let mut u = Unwrapper::default();
        u.push_s16le(&burst[..2 * 4 + 1000]);
        assert!(u.next_burst().is_none());
        u.push_s16le(&burst[2 * 4 + 1000..2 * 4 + 1010]);
        assert!(u.next_burst().is_none(), "the payload is not all in");
        u.push_s16le(&burst[2 * 4 + 1010..]);
        assert_eq!(u.next_burst().and_then(|b| b.frame.map(<[u8]>::to_vec)), Some(frame));
        assert!(u.next_burst().is_none());
    }

    /// Noise full of burst headers of DTS types with every length (Pd 16
    /// bits) is never waited for beyond a period, and what is held stays
    /// within the room made for it.
    #[test]
    fn what_is_held_stays_bounded_on_garbage() {
        let mut x = 0x2468_ace1u32;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        let mut u = Unwrapper::default();
        let mut most = 0;
        for k in 0..400 {
            let mut words: Vec<u16> = (0..2000).map(|_| next() as u16).collect();
            for at in (0..1990).step_by(97) {
                let pc = [TYPE_DTSHD | 5 << 8, TYPE_DTSHD, TYPE_DTS_2048, TYPE_DTS_512, 0x91][(k + at) % 5];
                words[at..at + 4].copy_from_slice(&[SYNC_A, SYNC_B, pc, 0xfff0 | (next() as u16 & 0xf)]);
            }
            u.push_s16le(&words.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>());
            while u.next_burst().is_some() {}
            most = most.max(u.words.len());
        }
        assert!(most < WORDS_ROOM, "{most} words held");
        assert!(u.oversize > 0);
        assert!(u.words.capacity() <= WORDS_ROOM + 2000 && u.payload.capacity() <= PAYLOAD_ROOM, "{} {}", u.words.capacity(), u.payload.capacity());
    }
}
