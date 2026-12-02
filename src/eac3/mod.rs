// SPDX-License-Identifier: LGPL-3.0-or-later
//! Dolby Digital Plus Atmos: E-AC-3 with Joint Object Coding, decoded to
//! objects from the public specifications only (ETSI TS 102 366 Annex E and
//! H, TS 103 420); no other decoder's source was read. The core comes from
//! libavcodec (feature `eac3-ffmpeg`) or any other `Core`.
//!
//! What comes out is what TrueHD's objects give (`thd`): per program frame,
//! one PCM channel per OAMD element in element order, and the frame's OAMD
//! payloads (TrueHD's syntax, parsed by `truehd`; `meta` reads them), timed
//! from the frame's first sample. A stream without JOC gives its core
//! channels, named. See README.md for what the specification leaves open and how it
//! was read.

pub mod bits;
#[cfg(feature = "tools")]
pub mod cli;
pub mod decoder;
pub mod emdf;
#[cfg(feature = "eac3-ffmpeg")]
pub mod ffmpeg;
pub mod frame;
pub mod joc;
pub mod oamd;
pub mod qmf;
pub mod spdif;
pub mod tables;
#[cfg(any(test, feature = "test-support"))]
pub mod testing;
pub mod validate;

use std::collections::VecDeque;

/// Our name for a libavcodec channel (`enum AVChannel`), "?" for one we place nowhere.
pub fn av_channel_name(ch: i32) -> &'static str {
    match ch {
        0 => "L",
        1 => "R",
        2 => "C",
        3 => "LFE",
        4 => "Lb",
        5 => "Rb",
        6 => "Lc",
        7 => "Rc",
        8 => "Cb",
        9 => "Ls",
        10 => "Rs",
        11 => "Tc",
        12 => "Tfl",
        13 => "Tfc",
        14 => "Tfr",
        15 => "Tbl",
        16 => "Trc",
        17 => "Tbr",
        // a downmix's pair
        29 => "L",
        30 => "R",
        31 => "Lw",
        32 => "Rw",
        // surround direct: the side pair
        33 => "Ls",
        34 => "Rs",
        35 => "LFE2",
        36 => "Tml",
        37 => "Tmr",
        _ => "?",
    }
}
use truehd::structs::oamd::ObjectAudioMetadataPayload;

/// Decoded core channels of one program frame, named as `names.rs` does.
#[derive(Default)]
pub struct CorePcm {
    pub channels: Vec<&'static str>,
    /// `pcm[channel][sample]`, full scale 1.0.
    pub pcm: Vec<Vec<f32>>,
}

/// An E-AC-3 core decoder: one program frame (independent substream and its
/// dependents) in, its PCM out, or `None` when it cannot be decoded.
pub trait Core {
    fn decode(&mut self, frame: &frame::ProgramFrame) -> Option<CorePcm>;

    /// The same into `out`, whose buffers a core can reuse (the audio path's
    /// way: nothing allocated per frame); false when it cannot be decoded.
    fn decode_into(&mut self, frame: &frame::ProgramFrame, out: &mut CorePcm) -> bool {
        match self.decode(frame) {
            Some(c) => {
                *out = c;
                true
            }
            None => false,
        }
    }

    fn reset(&mut self);
}

/// One program frame's output, `qmf::DELAY` samples behind its input.
#[derive(Default)]
pub struct Unit {
    pub samples: usize,
    /// The frame's sample rate: JOC streams are 48 kHz, plain AC-3 and E-AC-3 may not be.
    pub rate: u32,
    /// `pcm[element][sample]`, full scale 1.0 (objects may go past it).
    pub pcm: Vec<Vec<f32>>,
    /// "LFE", "Obj", or core channel names when `objects` is false.
    pub labels: Vec<&'static str>,
    /// Metadata updates, offsets from this unit's first sample (every update block
    /// of a payload is the renderer's to read).
    pub oamd: Vec<ObjectAudioMetadataPayload>,
    /// The elements are OAMD's (JOC decoded), not channels.
    pub objects: bool,
    /// The independent substream's `dialnorm` (1 to 31, -dBFS; 0 when reserved).
    pub dialnorm: u8,
    /// Silence in place of a frame lost or not decoded; its first `tail`
    /// samples are still the sound before it (what the banks held).
    pub lost: bool,
    pub tail: usize,
    /// Objects whose metadata has no LFE bed: the element the core's LFE is in.
    pub core_lfe: Option<usize>,
    /// Objects whose JOC frame sequence did not follow the last one's (a
    /// splice, TS 103 420 clause 6.3.3.3).
    pub splice: bool,
}

/// Samples a burst of AC-3 or E-AC-3 stands for, at the stream's rate.
pub const BURST_SAMPLES: usize = 1536;

/// Kodi's E-AC-3 passthrough end to end: captured S16_LE in, units out.
pub struct Source<C: Core> {
    pub unwrap: spdif::Unwrapper,
    framer: frame::Framer,
    pub decoder: decoder::Decoder<C>,
    ready: VecDeque<Unit>,
}

impl<C: Core> Source<C> {
    pub fn new(core: C) -> Self {
        Self {
            unwrap: Default::default(),
            framer: Default::default(),
            decoder: decoder::Decoder::new(core),
            ready: VecDeque::with_capacity(8),
        }
    }

    /// After a gap in the capture.
    pub fn reset(&mut self) {
        self.unwrap.reset();
        self.framer.reset();
        self.decoder.reset();
        self.ready.clear();
    }

    /// Takes captured interleaved S16_LE samples (2 or 8 channels). A burst
    /// stands for `BURST_SAMPLES` (IEC 61937-3: six blocks, Kodi gathers
    /// frames of fewer to make them): what it lacks, frames that could not
    /// be read, is silence.
    pub fn push_s16le(&mut self, bytes: &[u8]) {
        self.unwrap.push_s16le(bytes);
        while let Some(p) = self.unwrap.next_burst() {
            let mut got = 0;
            for s in frame::syncframes(p) {
                if let Some(f) = self.framer.push(s) {
                    got += f.samples();
                    self.ready.push_back(self.decoder.decode(&f));
                    self.framer.recycle(f);
                }
            }
            // a burst holds whole program frames
            if let Some(f) = self.framer.flush() {
                got += f.samples();
                self.ready.push_back(self.decoder.decode(&f));
                self.framer.recycle(f);
            }
            if got < BURST_SAMPLES
                && let Some(u) = self.decoder.lost(BURST_SAMPLES - got)
            {
                self.ready.push_back(u);
            }
        }
    }

    /// Takes raw syncframes (an elementary stream); call `finish` at its end.
    pub fn push_syncframes(&mut self, bytes: &[u8]) {
        for s in frame::syncframes(bytes) {
            if let Some(f) = self.framer.push(s) {
                self.ready.push_back(self.decoder.decode(&f));
                self.framer.recycle(f);
            }
        }
    }

    /// Decodes the last program frame of an elementary stream.
    pub fn finish(&mut self) {
        if let Some(f) = self.framer.flush() {
            self.ready.push_back(self.decoder.decode(&f));
        }
    }

    pub fn next_unit(&mut self) -> Option<Unit> {
        self.ready.pop_front()
    }

    /// Hands a unit's buffers back once it has played.
    pub fn recycle(&mut self, u: Unit) {
        self.decoder.recycle(u);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 5.1 core whose PCM is as long as each frame, every sample `0.25`.
    struct Flat;
    impl Core for Flat {
        fn decode(&mut self, f: &frame::ProgramFrame) -> Option<CorePcm> {
            Some(CorePcm { channels: vec!["L", "R", "C", "Ls", "Rs", "LFE"], pcm: vec![vec![0.25; f.samples()]; 6] })
        }
        fn reset(&mut self) {}
    }

    /// A plain E-AC-3 5.1 syncframe at 48 kHz of `blocks` (1 or 6), 512 bytes.
    fn syncframe(blocks: usize) -> Vec<u8> {
        syncframe_at(0, if blocks == 6 { 3 } else { 0 })
    }

    /// The same of `fscod` and `code` (numblkscod, or fscod2 when fscod is 3).
    fn syncframe_at(fscod: u64, code: u64) -> Vec<u8> {
        let mut w = emdf::tests::Writer::default();
        let rest = if fscod == 3 || code == 3 { 4 } else { 5 };
        for (n, v) in [(16, 0x0b77), (2, 0), (3, 0), (11, 255), (2, fscod), (2, code), (3, 7), (1, 1), (5, 16), (5, 27), (rest, 0)] {
            w.put(n, v);
        }
        let mut f = w.bytes;
        f.resize(512, 0);
        f
    }

    /// One IEC 61937 E-AC-3 burst of `frames` as Kodi writes it: S16_LE, one per 6144 stereo frames.
    fn burst(frames: &[Vec<u8>]) -> Vec<u8> {
        let payload: Vec<u8> = frames.concat();
        let mut words = vec![0xF872u16, 0x4E1F, spdif::TYPE_EAC3, payload.len() as u16];
        words.extend(payload.chunks(2).map(|c| u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)])));
        words.resize(2 * 6144, 0);
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// A burst stands for 1536 samples: what its frames lack is a unit lost.
    #[test]
    fn a_burst_short_of_its_samples_is_topped_up_with_silence() {
        let mut src = Source::new(Flat);
        let capture = [burst(&[syncframe(6)]), burst(&[syncframe(1)]), burst(&[syncframe(1), syncframe(1)])].concat();
        for piece in capture.chunks(1000) {
            src.push_s16le(piece);
        }
        let units: Vec<Unit> = std::iter::from_fn(|| src.next_unit()).collect();
        let got: Vec<(usize, bool)> = units.iter().map(|u| (u.samples, u.lost)).collect();
        assert_eq!(got, [(1536, false), (256, false), (1280, true), (256, false), (256, false), (1024, true)]);
        assert!(units.iter().all(|u| u.rate == 48_000 && u.dialnorm == 27 && !u.objects));
        assert_eq!(units[0].labels, ["L", "R", "C", "Ls", "Rs", "LFE"], "the core's channels");
        assert_eq!(src.unwrap.eac3_bursts, 3);
        for u in units {
            src.recycle(u);
        }
    }

    /// A frame the core refuses (a CRC that fails, a header libavcodec
    /// could not use) is silence of the stream's time: its header's rate is
    /// not trusted either, the last good frame's is (a corrupt fscod here
    /// says 44.1 kHz in a 48 kHz stream, which would play it 8.8 % long
    /// through a resampler made for it and dropped at the next frame).
    #[test]
    fn a_frame_the_core_refuses_is_silence_at_the_streams_rate() {
        struct FailsAt(usize, usize);
        impl Core for FailsAt {
            fn decode(&mut self, f: &frame::ProgramFrame) -> Option<CorePcm> {
                self.0 += 1;
                (self.0 - 1 != self.1).then(|| Flat.decode(f).unwrap())
            }
            fn reset(&mut self) {}
        }
        let mut src = Source::new(FailsAt(0, 2));
        let frames = [syncframe(6), syncframe(6), syncframe_at(1, 3), syncframe(6)];
        src.push_s16le(&frames.iter().map(|f| burst(std::slice::from_ref(f))).collect::<Vec<_>>().concat());
        let got: Vec<(usize, bool, u32)> = std::iter::from_fn(|| src.next_unit()).map(|u| (u.samples, u.lost, u.rate)).collect();
        assert_eq!(got, [(1536, false, 48_000), (1536, false, 48_000), (1536, true, 48_000), (1536, false, 48_000)]);
        assert_eq!(src.decoder.core_errors, 1);
    }

    /// An E-AC-3 header with no sample rate (fscod 3 and fscod2 3:
    /// reserved) is not a frame: its burst's time is silence at the
    /// stream's rate, not a unit of rate 0 that nothing can play
    /// (`chain::tests::a_frame_without_a_sample_rate_keeps_its_time`).
    #[test]
    fn a_frame_without_a_sample_rate_is_silence_of_its_time() {
        let mut src = Source::new(Flat);
        let frames = [syncframe(6), syncframe_at(3, 3), syncframe(6)];
        src.push_s16le(&frames.iter().map(|f| burst(std::slice::from_ref(f))).collect::<Vec<_>>().concat());
        let got: Vec<(usize, bool, u32)> = std::iter::from_fn(|| src.next_unit()).map(|u| (u.samples, u.lost, u.rate)).collect();
        assert_eq!(got, [(1536, false, 48_000), (1536, true, 48_000), (1536, false, 48_000)]);
    }

    /// Elementary stream frames, the last decoded at `finish`; a reset drops
    /// what is gathered and ready.
    #[test]
    fn syncframes_decode_and_a_reset_forgets_them() {
        let mut src = Source::new(Flat);
        src.push_syncframes(&[syncframe(6), syncframe(6)].concat());
        assert_eq!(src.next_unit().map(|u| u.samples), Some(1536));
        assert!(src.next_unit().is_none(), "the second is still gathered");
        src.finish();
        assert_eq!(src.next_unit().map(|u| u.samples), Some(1536));
        src.push_syncframes(&[syncframe(6), syncframe(6), syncframe(6)].concat());
        src.push_s16le(&burst(&[syncframe(6)])[..100]);
        src.reset();
        src.finish();
        assert!(src.next_unit().is_none());
        // a capture after a reset starts afresh: the half burst before it is gone
        src.push_s16le(&burst(&[syncframe(6)]));
        assert_eq!(src.next_unit().map(|u| (u.samples, u.lost)), Some((1536, false)));
    }

    #[test]
    fn libavcodec_channels_have_our_names() {
        let names: Vec<&str> = (0..38).map(av_channel_name).collect();
        assert_eq!(&names[..18], ["L", "R", "C", "LFE", "Lb", "Rb", "Lc", "Rc", "Cb", "Ls", "Rs", "Tc", "Tfl", "Tfc", "Tfr", "Tbl", "Trc", "Tbr"]);
        assert!(names[18..29].iter().all(|n| *n == "?"), "{names:?}");
        assert_eq!(&names[29..], ["L", "R", "Lw", "Rw", "Ls", "Rs", "LFE2", "Tml", "Tmr"]);
        assert_eq!((av_channel_name(-1), av_channel_name(64)), ("?", "?"));
    }
}
