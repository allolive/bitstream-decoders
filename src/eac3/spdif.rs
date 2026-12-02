// SPDX-License-Identifier: LGPL-3.0-or-later
//! E-AC-3 and AC-3 out of what Kodi's passthrough writes: IEC 61937 bursts
//! (sync F872 4E1F) of data type 21 (E-AC-3: Pd counts bytes) or 1 (AC-3: Pd
//! counts bits), whose payload is one or more whole syncframes in big-endian
//! 16-bit words. Kodi sends E-AC-3 as two channels at four times the rate, one
//! burst per 6144 frames, and AC-3 as two channels at the rate, one per 1536;
//! the bursts run through the words in order whatever the channel count, so
//! eight channels (as for MAT) unwrap the same way.

use crate::iec::{self, TYPE_AC3};
#[cfg(any(test, feature = "test-support"))]
use crate::iec::{SYNC_A, SYNC_B};

pub const TYPE_EAC3: u16 = iec::TYPE_EAC3;
/// No burst holds more than its repetition period.
const MAX_PAYLOAD: usize = 4 * 6144;

#[derive(Default)]
pub struct Unwrapper {
    words: Vec<u16>,
    /// The last payload handed out.
    payload: Vec<u8>,
    pub bursts: u64,
    /// Bursts of type 21 or 1.
    pub eac3_bursts: u64,
    /// Bursts of another format, pauses (types 0 and 3) left out.
    pub other: u64,
}

impl Unwrapper {
    pub fn reset(&mut self) {
        self.words.clear();
    }

    /// Takes interleaved S16_LE frames as they arrive.
    pub fn push_s16le(&mut self, bytes: &[u8]) {
        self.words.extend(bytes.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes([b[0], b[1]])));
    }

    /// The payload of the next whole E-AC-3 or AC-3 burst, if one has arrived
    /// (empty for one flagged in error).
    /// Other bursts are counted, their payloads not waited for.
    pub fn next_burst(&mut self) -> Option<&[u8]> {
        let mut at = 0;
        let mut found = None;
        loop {
            let b = match iec::next_burst(&self.words, at) {
                Ok(b) => b,
                Err(keep) => {
                    at = keep;
                    break;
                }
            };
            let ours = matches!(b.pc & 0x7f, TYPE_EAC3 | TYPE_AC3);
            if ours && b.bytes > MAX_PAYLOAD {
                // not a burst header after all
                at = b.at + 1;
                continue;
            }
            if ours && b.end > self.words.len() {
                at = b.at;
                break;
            }
            self.bursts += 1;
            if ours {
                self.eac3_bursts += 1;
                self.payload.clear();
                // flagged in error: no frame in it, its time silence
                if !iec::flagged(b.pc) {
                    self.payload.extend(self.words[b.at + 4..b.end].iter().flat_map(|w| w.to_be_bytes()));
                    self.payload.truncate(b.bytes);
                }
                at = b.end;
                found = Some(());
                break;
            }
            at = b.at + 4;
            if !iec::is_pause(b.pc) {
                self.other += 1;
            }
        }
        self.words.drain(..at);
        found.map(|_| &self.payload[..])
    }
}

#[cfg(any(test, feature = "test-support"))]
#[allow(dead_code, unused_imports)]
pub mod tests {
    use super::*;

    /// Wraps each payload in a burst padded to `period` words, little-endian samples.
    pub fn bursts(payloads: &[Vec<u8>], period: usize) -> Vec<u8> {
        typed(payloads, period, TYPE_EAC3)
    }

    /// The same for data type `pc`, its length counted as Kodi counts it.
    pub fn typed(payloads: &[Vec<u8>], period: usize, pc: u16) -> Vec<u8> {
        let mut words = Vec::new();
        for p in payloads {
            let pd = if pc & 0x7f == TYPE_AC3 { p.len() << 3 } else { p.len() };
            let mut w = vec![SYNC_A, SYNC_B, pc, pd as u16];
            let mut b = p.clone();
            b.resize(b.len().div_ceil(2) * 2, 0);
            w.extend(b.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes([c[0], c[1]])));
            w.resize(period, 0);
            words.extend(w);
        }
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn payloads_come_out_whole_in_either_framing_and_any_read_size() {
        let payloads: Vec<Vec<u8>> = (0..12).map(|i| (0..1792 + i).map(|k| (k * 7 + i) as u8).collect()).collect();
        // 2 channels at 4x rate: 6144 frames x 2 words; 8 channels: x 8
        for period in [6144 * 2, 6144 * 8] {
            let stream = bursts(&payloads, period);
            for read in [6usize, 4096, 49152] {
                let mut u = Unwrapper::default();
                let mut got = Vec::new();
                for piece in stream.chunks(read) {
                    u.push_s16le(piece);
                    while let Some(p) = u.next_burst() {
                        got.push(p.to_vec());
                    }
                }
                assert_eq!(got, payloads, "period {period} read {read}");
            }
        }
    }

    #[test]
    fn ac3_bursts_count_their_length_in_bits() {
        let payloads: Vec<Vec<u8>> = (0..5).map(|i| (0..1792).map(|k| (k * 3 + i) as u8).collect()).collect();
        let stream = typed(&payloads, 1536 * 2, TYPE_AC3 | 1 << 8);
        let mut u = Unwrapper::default();
        let mut got = Vec::new();
        for piece in stream.chunks(1920) {
            u.push_s16le(piece);
            while let Some(p) = u.next_burst() {
                got.push(p.to_vec());
            }
        }
        assert_eq!(got, payloads);
    }

    #[test]
    fn other_bursts_are_counted_and_skipped() {
        let words = [SYNC_A, SYNC_B, 22, 0, SYNC_A, SYNC_B, 3, 0];
        let mut u = Unwrapper::default();
        u.push_s16le(&words.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>());
        assert!(u.next_burst().is_none());
        assert_eq!((u.bursts, u.other), (2, 1));
    }
}
