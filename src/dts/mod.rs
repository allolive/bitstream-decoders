// SPDX-License-Identifier: LGPL-3.0-or-later
//! DTS, DTS-HD Master Audio and High Resolution as an input: what Kodi's
//! passthrough writes (IEC 61937 bursts, `spdif`), split into the core and
//! its extension substream (`frame`), decoded by the `dca` crate (vendored,
//! LGPL-2.1-or-later: a port of ffmpeg's decoder). The channels come out
//! named (`names`), for a renderer to play from their speakers.
//!
//! What plays, and what never does:
//! - the lossless frame is always the choice. A frame the lossless decoder
//!   cannot give (it is buffering after a join, a damaged one) plays the
//!   core's own audio instead, flagged `Decoded::fallback` and counted, and
//!   never for quality's sake; a stream with no extension substream is a
//!   core stream and plays as one (`Class::Core`);
//! - a frame that cannot be decoded at all is silence of its burst's time
//!   (as E-AC-3's), at the last good frame's rate, so the caller's timeline does not
//!   run short and a film does not lose its sync; a stream is never played
//!   as PCM, whatever happens to it (the framings the core decoder does not
//!   take are refused, `Fail::Unsupported`);
//! - nothing mutes a stream that decodes. A decoder that panics is caught
//!   per frame (that frame silent) and muted only after `MOST_PANICS` in a
//!   row, until the next reset.
//!
//! DTS:X (`x`): the heights of the standard profile play from their own
//! elements, the folds the stream states removed from the bed exactly, as
//! 7.1.4; the objects of the alternate profiles play at the positions the
//! stream gives (`Decoded::objects`, after the named elements). A frame whose
//! extension metadata cannot be used plays its bed as authored with no heights
//! and no objects, counted (`Decoded::meta_error`); no fold is ever guessed.
//! The first lossless frame after a start or a seek is muted: it is decoded
//! without the history it predicts from (`DcaCore::decode_into`).
//!
//! The core header's dialogue normalisation gain (ETSI TS 102 114 table 5-20,
//! 0 to -31 dB, applied to the output as the spec says) is the stream's
//! programme level, as E-AC-3's dialnorm is (never a boost).
//!
//! Memory: the unwrapper holds at most one burst and a read (`spdif`); the
//! frames kept for reuse are `POOL` `Decoded`s of at most the channels and
//! samples of the longest frame, never more (a unit past the pool is
//! dropped when played), and the decoder's own buffers are `dca`'s
//! (one `HdFrame`, one `CorePcmFrame`, its PBR buffer at most 240 KiB).
//! Nothing grows with the length of the stream.
//!
//! Tests that need real streams read them from the directory in
//! `BD_DTS_DIR` (elementary `[core][EXSS]` streams, as `ffmpeg -i
//! film.mkv -map 0:a:0 -c:a copy -f dts x.dts` writes them: Master Audio,
//! High Resolution, DTS:X) and are skipped when it is not set; no sample
//! file is ever committed.

pub mod auro;
pub mod frame;
pub mod names;
pub mod iec61937;
/// The DTS burst unwrapper by the name its callers use.
pub use iec61937 as spdif;
pub mod x;

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// What a decoded frame is, for the route's name.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Class {
    /// A core stream, or the core standing in for a frame the lossless
    /// decoder could not give (`Decoded::fallback`).
    #[default]
    Core,
    /// DTS-HD High Resolution: the core and its extensions, lossy.
    Hd,
    /// DTS-HD Master Audio: lossless.
    Ma,
    /// DTS:X, standard profile.
    X,
    /// DTS:X in an alternate (IMAX) profile.
    XImax,
    /// Master Audio that carries Auro-3D, its heights unfolded (`auro`).
    Auro,
}

/// Why a frame could not be decoded. No text: a corrupt stream can fail
/// every frame, on the audio thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fail {
    /// The core's header is not one (`dca::parse_header`).
    Header,
    /// The core could not be decoded, or is shorter than its header says.
    Core,
    /// The extension substream is damaged.
    Exss,
    /// The lossless decoder refused the frame.
    Xll,
    /// The lossless decoder is buffering (peak-bitrate smoothing) and gave
    /// nothing for this frame.
    Pending,
    /// A framing the decoder does not take (14-bit or little-endian words).
    Unsupported,
    /// The decoder panicked.
    Panic,
}

/// One frame's output: the unit the chain plays, kept and filled again
/// (`Frames::recycle`) so a stream whose layout holds allocates nothing.
#[derive(Default)]
pub struct Decoded {
    pub samples: usize,
    /// The frame's sample rate: 48 kHz mostly, 96 or 192 kHz for a high
    /// rate Master Audio stream, a core's own (32, 44.1...) otherwise.
    pub rate: u32,
    /// `pcm[element][sample]`, full scale 1.0; only the first
    /// `channels()` are this frame's (the rest are buffers kept). The named
    /// elements come first (`labels`: the bed, then DTS:X's heights), then the
    /// objects (`objects`).
    pub pcm: Vec<Vec<f32>>,
    /// Our name of each named element (`names`).
    pub labels: Vec<&'static str>,
    /// One per object element, after the named ones: the object at the
    /// direction the stream gives it (`Polar`: azimuth and elevation as
    /// the stream gives them), `None`
    /// where it plays nowhere (a fold the stream does not state, a lost frame):
    /// its sound is zeros.
    pub objects: Vec<Option<crate::Polar>>,
    pub class: Class,
    /// Silence in place of a frame that was lost or could not be decoded.
    pub lost: bool,
    /// The core standing in for a lossless frame that was not available.
    pub fallback: bool,
    /// The frame's extension (the lossy carrier's extra channels, DTS:X's
    /// waveforms) failed to decode: the bed is what plays.
    pub meta_error: bool,
    /// The core header's dialogue normalisation gain, dB, 0 or below
    /// (`dca::FrameInfo::dialnorm_db`).
    pub dialnorm_db: f32,
    /// How far the frame's sound is delayed beyond its arriving, frames at
    /// 48 kHz: what the latency told Kodi must count (the DTS block delay).
    pub delay_frames: f64,
}

impl Decoded {
    /// Elements in this frame: the named ones and the objects.
    pub fn channels(&self) -> usize {
        self.labels.len() + self.objects.len()
    }
}

/// A decoder of one DTS access unit (the mock point, as `eac3::Core`).
pub trait Dts {
    /// Decodes `au` into `out`, whose buffers it reuses (its labels are
    /// empty): its channels named, `samples`, `rate`, `class`, `fallback`,
    /// `meta_error` set. On `Err` `out` is not used.
    fn decode_into(&mut self, au: &frame::Au<'_>, out: &mut Decoded) -> Result<(), Fail>;

    /// After a gap or a pause: what it holds of the frames before is gone, the
    /// stream goes on.
    fn reset(&mut self);

    /// Back from a seek: what it holds of the place before is gone for good.
    fn forget(&mut self) {
        self.reset();
    }

    /// A frame's decode panicked: the decoder starts again, what it holds of the sound
    /// before is kept as far as it is whole.
    fn panicked(&mut self) {
        self.forget();
    }

    /// `out` is the silence that takes the place of a frame that did not
    /// decode (the last good frame's channels and rate): a decoder that
    /// holds sound back (a delay) puts what is due there into it.
    fn lost(&mut self, _out: &mut Decoded) {}
}

/// The `dca` decoders: the lossless and extension one for a frame with an
/// extension substream, the core's alone for one without (a core-only
/// stream, or HD passthrough that Kodi falls back from). Each keeps its own
/// history, so a stream that goes from one to the other starts afresh.
pub struct DcaCore {
    hd: dca::HdDecoder,
    core: dca::PcmDecoder,
    frame: dca::HdFrame,
    core_frame: dca::CorePcmFrame,
    /// The rate of the last lossless frame since the last reset: the core
    /// stands in for a lost one only at that rate (a stream at 96 kHz does
    /// not drop to a 48 kHz core and back for a damaged frame; that frame
    /// is silence at 96 kHz), and at any rate before one (after a join,
    /// the peak-bitrate buffer fills first).
    lossless_rate: Option<u32>,
    /// The stream is DTS:X and at which rate (`decode_into`).
    x_stream: XStream,
    /// The class of the last lossless frame: a frame the core stands in for
    /// keeps it, so the route's name does not flip between "DTS-HD MA" and
    /// "DTS" with every damaged frame.
    lossless_class: Class,
    /// No lossless frame yet since the start or the last reset: the first one
    /// is muted (`decode_into`).
    settling: bool,
    /// DTS:X's heights and objects out of the bed (`x`).
    unfold: x::Unfold,
    /// Auro-3D's heights out of a lossless carrier (`auro`).
    auro: auro::Auro,
}

impl Default for DcaCore {
    fn default() -> Self {
        Self::new()
    }
}

impl DcaCore {
    /// Builds the decoders and the tables they share (about forty Huffman
    /// tables, the first time): call it off the audio path where there is one.
    pub fn new() -> Self {
        dca::warm_up();
        Self { hd: dca::HdDecoder::new(), core: dca::PcmDecoder::new(), frame: dca::HdFrame::default(), core_frame: dca::CorePcmFrame::default(), lossless_rate: None, x_stream: XStream::default(), lossless_class: Class::Core, settling: true, unfold: x::Unfold::new(), auro: auro::Auro::new() }
    }

    /// The frame of an HD decode (or the core's fallback) into `out`: the
    /// bed, with the folds the stream states taken out of it, then DTS:X's
    /// heights and objects as elements of their own (`x::Unfold`).
    fn take_hd(&mut self, out: &mut Decoded) -> Result<(), Fail> {
        let f = &mut self.frame;
        let n = f.bed_sample_count();
        if n == 0 || f.sample_rate == 0 {
            return Err(Fail::Core);
        }
        let verdict = self.unfold.prepare(f);
        let present = |f: &dca::HdFrame, i: usize| f.samples.get(i).is_some_and(Option::is_some);
        let side_pairs = present(f, 9) || present(f, 10);
        let mut k = 0;
        for (i, slot) in f.samples.iter_mut().enumerate() {
            let Some(v) = slot else { continue };
            let name = names::speaker(i, side_pairs);
            if name == "?" || v.len() != n {
                continue;
            }
            if out.pcm.len() <= k {
                out.pcm.push(Vec::new());
            }
            if self.unfold.touches(i) {
                // the bed with what the heights were folded into it taken out;
                // the waveforms are still the frame's (taken below)
                self.unfold.clean(i, v, &f.x_samples, &mut out.pcm[k]);
            } else {
                // the decoder refills the buffer it is left with
                std::mem::swap(&mut out.pcm[k], v);
            }
            out.labels.push(name);
            k += 1;
        }
        if verdict == x::Verdict::Ready {
            self.unfold.elements(&mut f.x_samples, n, out);
        }
        out.samples = n;
        out.rate = f.sample_rate;
        out.meta_error = f.xxch_decode_error.is_some() || f.x_decode_error.is_some() || verdict == x::Verdict::Failed;
        out.class = match (f.lossless, f.x_present, f.x_imax) {
            (_, _, true) => Class::XImax,
            (_, true, _) => Class::X,
            (true, _, _) => Class::Ma,
            _ => Class::Hd,
        };
        Ok(())
    }

    /// A frame with no extension substream, through the core's decoder alone.
    fn core_only(&mut self, core: &[u8], out: &mut Decoded) -> Result<(), Fail> {
        // no extension substream: nothing kept of DTS:X's frames applies
        self.unfold.reset();
        match self.core.decode_into(core, &mut self.core_frame) {
            Ok(_) => {}
            Err(dca::DecodeError::Header(_)) => return Err(Fail::Header),
            Err(_) => return Err(Fail::Core),
        }
        let f = &mut self.core_frame;
        let n = f.samples_per_channel();
        if n == 0 || f.sample_rate == 0 {
            return Err(Fail::Core);
        }
        let mut k = 0;
        let order = f.fullband_channel_order.iter().map(|c| names::bed(*c));
        for (name, v) in order.zip(f.fullband_channels.iter_mut()).chain(f.lfe_channel.as_mut().map(|v| ("LFE", v))) {
            if v.len() != n {
                continue;
            }
            if out.pcm.len() <= k {
                out.pcm.push(Vec::new());
            }
            std::mem::swap(&mut out.pcm[k], v);
            out.labels.push(name);
            k += 1;
        }
        out.samples = n;
        out.rate = f.sample_rate;
        out.class = Class::Core;
        out.meta_error = false;
        Ok(())
    }
}

/// Whether the stream is DTS:X: from the first frame that says so until frames say it is not
/// for `NOT_X_S` running (decoded ones with a descriptor that says so; core-only ones, with no
/// extension substream at all; or decoded ones at another rate). A frame that says
/// nothing (a damaged EXSS, the core standing in for a lossless frame) does not end it, and a
/// single core-only frame does not either. A gap, a panic or a seek is not an end (the next item
/// says what it is).
#[derive(Default, Clone, Copy)]
struct XStream {
    on: bool,
    rate: u32,
    /// Samples of decoded frames that said it is not, in a run: a frame that says it is DTS:X
    /// ends it (a decoded frame that says nothing, or a fallback, leaves it as it is).
    not: usize,
    /// Samples of core-only frames in a run (a frame with an extension substream ends it).
    bare: usize,
    /// Samples of decoded frames at another rate than the stream's, in a run (a decoded
    /// frame at its rate ends it): one frame at another rate may be a damaged EXSS that
    /// parsed (it has no CRC), not another stream.
    other: usize,
}

/// Seconds of frames that say it is not DTS:X after which a stream that was is another one: a
/// frame of DTS:X whose extension is missed (a stream with no navigation word) says it too, and
/// is not the end of it.
const NOT_X_S: f32 = 0.2;

/// What a frame says of itself.
struct Facts {
    /// Its class is DTS:X, or it has objects.
    x: bool,
    /// It has an extension substream.
    exss: bool,
    /// What the asset descriptor says (`dca::HdDecoder::x_declared`).
    descriptor: Option<bool>,
    /// The core stands in for it (a lossless frame that did not decode).
    fallback: bool,
}

impl Facts {
    /// `Some(true)`: DTS:X; `Some(false)`: a decoded frame whose descriptor says it is not;
    /// `None`: nothing.
    fn says(&self) -> Option<bool> {
        if self.x {
            return Some(true);
        }
        match self.descriptor {
            Some(true) if self.exss => Some(true),
            Some(false) if self.exss && !self.fallback => Some(false),
            _ => None,
        }
    }
}

impl XStream {
    fn see(&mut self, f: &Facts, rate: u32, samples: usize) -> bool {
        let says = f.says();
        if says == Some(true) {
            *self = Self { on: true, rate, ..Self::default() };
            return true;
        }
        // a frame the core stands in for has the core's rate, and a core-only one no rate to go by
        let decoded = f.exss && !f.fallback;
        self.bare = if f.exss { 0 } else { self.bare + samples };
        if decoded {
            self.other = if rate == self.rate { 0 } else { self.other + samples };
        }
        // (a decoded frame that says nothing leaves the run as it is)
        match says {
            Some(false) => self.not += samples,
            _ => {}
        }
        let limit = NOT_X_S * rate as f32;
        if self.on && (self.other as f32 >= limit || self.not as f32 >= limit || self.bare as f32 >= limit) {
            self.on = false;
        }
        self.on
    }
}

impl Dts for DcaCore {
    fn decode_into(&mut self, au: &frame::Au<'_>, out: &mut Decoded) -> Result<(), Fail> {
        // a stream that began as the core alone stays so until a seek (`auro::Auro::core_alone`)
        let alone;
        let au = if self.auro.core_alone(au.exss.is_some()) {
            alone = frame::Au { core: au.core, exss: None };
            &alone
        } else {
            au
        };
        self.decode_au(au, out)?;
        // The lossless frame that starts a stream, or follows a seek, is
        // decoded without the history it predicts from: its first block is as
        // wrong as the signal (measured: error 88 % of the signal's rms, 28,
        // 15, 8 % in the blocks after, then exact), as FFmpeg's decoder knows
        // (it outputs silence there). That block is muted.
        let muted = self.settling && self.frame.lossless && !out.fallback;
        // DTS:X is the stream's: what a frame says of it (`Facts`), kept through the frames
        // that say nothing, and through a gap, a panic or a seek (`XStream`).
        let facts = Facts {
            x: matches!(out.class, Class::X | Class::XImax) || !out.objects.is_empty(),
            exss: au.exss.is_some(),
            descriptor: self.hd.x_declared(),
            fallback: out.fallback,
        };
        let x = self.x_stream.see(&facts, out.rate, out.samples);
        if muted {
            self.settling = false;
            let n = out.samples;
            out.pcm.iter_mut().take(out.labels.len() + out.objects.len()).for_each(|p| p[..n].fill(0.0));
        }
        // Auro-3D: the carrier's low bits hold the heights, exact only here, before any gain.
        // A frame with no extension substream, no stream held by the stage, starts no stream:
        // the core alone (a burst of IEC 61937-5's core types, 11 to 13, carries the core frame
        // only) has no lossless samples, so no Auro-3D, and plays undelayed (`auro::Auro::holds`).
        if au.exss.is_none() && !self.auro.holds() {
            // as it came: `out.delay_frames` stays 0
        } else if muted {
            self.auro.muted(out, x);
        } else {
            self.auro.process(out, x);
        }
        out.dialnorm_db = dca::parse_header(au.core).map_or(0.0, |i| f32::from(i.dialnorm_db));
        Ok(())
    }

    fn reset(&mut self) {
        self.reset_state();
        self.auro.gap();
    }

    fn forget(&mut self) {
        self.reset_state();
        self.auro.forget();
    }

    fn panicked(&mut self) {
        self.reset_state();
        self.auro.panicked();
    }

    fn lost(&mut self, out: &mut Decoded) {
        self.auro.lost(out);
    }
}

impl DcaCore {
    fn decode_au(&mut self, au: &frame::Au<'_>, out: &mut Decoded) -> Result<(), Fail> {
        let Some(exss) = au.exss else { return self.core_only(au.core, out) };
        let fail = match self.hd.decode_into(au.core, exss, &mut self.frame) {
            Ok(()) => {
                self.take_hd(out)?;
                if self.frame.lossless {
                    self.lossless_rate = Some(out.rate);
                    self.lossless_class = out.class;
                }
                return Ok(());
            }
            Err(dca::HdError::Header(_)) => {
                self.unfold.invalidate();
                return Err(Fail::Header);
            }
            Err(dca::HdError::Core) => {
                self.unfold.invalidate();
                return Err(Fail::Core);
            }
            Err(dca::HdError::Exss) => Fail::Exss,
            Err(dca::HdError::Xll(_)) => Fail::Xll,
            Err(dca::HdError::Pending) => Fail::Pending,
        };
        // a lost lossless frame: the extension's history is not the next frame's
        self.unfold.invalidate();
        // the lossless frame is not available (buffering after a join, or
        // damaged): the core's own audio for it, if that does not change the
        // stream's rate
        self.hd.fallback_to_core(&mut self.frame);
        if self.lossless_rate.is_some_and(|r| r != self.frame.sample_rate) {
            return Err(fail);
        }
        self.take_hd(out)?;
        out.fallback = true;
        out.class = if self.lossless_rate.is_some() { self.lossless_class } else { Class::Core };
        Ok(())
    }

    fn reset_state(&mut self) {
        self.hd.reset();
        self.core.reset();
        self.lossless_rate = None;
        self.lossless_class = Class::Core;
        self.settling = true;
        self.unfold.reset();
    }
}

/// Units kept for reuse: a read gives two bursts at most in steady state.
const POOL: usize = 4;
/// Panics in a row after which a stream is muted until the next reset.
pub const MOST_PANICS: u32 = 8;
/// The most samples a frame can have (an XLL frame, 16384, with room): more
/// is not a frame.
const MOST_SAMPLES: usize = 32_768;

/// The frames' side of `Source`: decoding, and what is owed when it fails.
pub struct Frames<C: Dts> {
    core: C,
    pool: Vec<Decoded>,
    /// The carrier Kodi opened: channels and rate, from which a burst's
    /// period is a time.
    carrier: (u32, u32),
    /// The last good frame: what a lost one is silent as.
    last_rate: u32,
    last_samples: usize,
    last_class: Class,
    last_delay_frames: f64,
    last_dialnorm_db: f32,
    last_labels: Vec<&'static str>,
    /// How many object elements the last good frame had.
    last_objects: usize,
    /// The remainder of the silence owed, in units of one carrier word per
    /// second over the channels (a lost burst's time at the last rate is not
    /// a whole number of samples): carried to the next, not lost.
    owed: u64,
    panics_in_a_row: u32,
    muted: bool,
    /// Bursts taken; those replaced by silence (flagged, not Kodi's,
    /// undecodable, muted); among them the frames that could not be split or
    /// decoded; frames that played the core in place of a lossless one;
    /// frames whose extension failed; panics caught.
    pub frames: u64,
    pub silent: u64,
    pub errors: u64,
    pub fallbacks: u64,
    pub meta_errors: u64,
    pub panics: u64,
}

impl<C: Dts> Frames<C> {
    pub fn new(core: C, carrier: (u32, u32)) -> Self {
        Self {
            core,
            pool: Vec::with_capacity(POOL),
            carrier,
            last_rate: 0,
            last_samples: 0,
            last_class: Class::Core,
            last_delay_frames: 0.0,
            last_dialnorm_db: 0.0,
            last_labels: Vec::with_capacity(16),
            last_objects: 0,
            owed: 0,
            panics_in_a_row: 0,
            muted: false,
            frames: 0,
            silent: 0,
            errors: 0,
            fallbacks: 0,
            meta_errors: 0,
            panics: 0,
        }
    }

    /// After a gap: everything held belongs to audio that is gone. What a
    /// lost frame is silent as (the last good frame's rate and channels) is
    /// kept, the stream goes on.
    pub fn reset(&mut self) {
        self.core.reset();
        self.owed = 0;
        self.panics_in_a_row = 0;
        self.muted = false;
    }

    /// The sound it holds of the frames before is gone (back from a seek).
    pub fn forget_sound(&mut self) {
        self.core.forget();
        self.resume();
    }

    /// A stream that was muted for a run of panics is tried again: Kodi's
    /// stop, pause or seek ends the run (a mute that only a capture gap ended
    /// would keep a stream silent that may well decode now).
    pub fn resume(&mut self) {
        self.panics_in_a_row = 0;
        self.muted = false;
    }

    pub fn recycle(&mut self, u: Decoded) {
        if self.pool.len() < POOL {
            self.pool.push(u);
        }
    }

    fn unit(&mut self) -> Decoded {
        let mut u = self.pool.pop().unwrap_or_default();
        u.labels.clear();
        u.objects.clear();
        (u.samples, u.rate, u.class, u.lost, u.fallback, u.meta_error, u.delay_frames) = (0, 0, Class::Core, false, false, false, 0.0);
        u
    }

    /// What the decoder gave is sound: a rate and a length, every channel
    /// as long as the frame.
    fn sound(u: &Decoded) -> bool {
        (8_000..=768_000).contains(&u.rate)
            && (1..=MOST_SAMPLES).contains(&u.samples)
            && !u.labels.is_empty()
            && u.pcm.len() >= u.channels()
            && u.pcm.iter().take(u.channels()).all(|p| p.len() >= u.samples)
    }

    /// One burst's frame (`None`: none could be taken from it), whose
    /// repetition `period` is how long it stands for if it cannot be
    /// decoded (`spdif::Burst::period`, 0 when unknown).
    pub fn burst(&mut self, frame: Option<&[u8]>, period: usize, ready: &mut VecDeque<Decoded>) {
        self.frames += 1;
        let Some(frame) = frame.filter(|_| !self.muted) else {
            self.silence(period, ready);
            return;
        };
        let au = match frame::split(frame) {
            Ok(au) => au,
            Err(_) => {
                self.errors += 1;
                self.silence(period, ready);
                return;
            }
        };
        let mut out = self.unit();
        let run = catch_unwind(AssertUnwindSafe(|| self.core.decode_into(&au, &mut out)));
        match run {
            Ok(Ok(())) if Self::sound(&out) => {
                self.panics_in_a_row = 0;
                self.fallbacks += out.fallback as u64;
                self.meta_errors += out.meta_error as u64;
                self.last_rate = out.rate;
                self.last_samples = out.samples;
                self.last_class = out.class;
                self.last_delay_frames = out.delay_frames;
                self.last_dialnorm_db = out.dialnorm_db;
                self.last_labels.clear();
                self.last_labels.extend_from_slice(&out.labels);
                self.last_objects = out.objects.len();
                ready.push_back(out);
            }
            Ok(_) => {
                self.errors += 1;
                self.recycle(out);
                self.silence(period, ready);
            }
            Err(_) => {
                // a bad frame must not trip the player: that frame is silent,
                // the decoder starts again, and a stream that does it every
                // frame is muted until a reset
                self.panics += 1;
                self.errors += 1;
                self.panics_in_a_row += 1;
                self.muted |= self.panics_in_a_row >= MOST_PANICS;
                // what the stage holds is kept, its channels made equal
                self.core.panicked();
                self.recycle(out);
                self.silence(period, ready);
            }
        }
    }

    /// Silence for a burst's time, as the last good frame (its channels, its
    /// rate): its time is owed to the engine whatever happened to its sound.
    /// None before a good frame, or for a burst whose time is under a sample.
    fn silence(&mut self, period: usize, ready: &mut VecDeque<Decoded>) {
        self.silent += 1;
        if self.last_rate == 0 {
            return;
        }
        // a burst is 2 * period words of the carrier's channels at its rate: that
        // time in samples at the last rate, exactly, the remainder carried
        let n = if period == 0 {
            self.last_samples
        } else {
            let den = self.carrier.0.max(1) as u64 * self.carrier.1.max(1) as u64;
            let total = self.owed + 2 * period as u64 * self.last_rate as u64;
            self.owed = total % den;
            (total / den) as usize
        };
        if n == 0 {
            return;
        }
        let mut u = self.unit();
        let ch = self.last_labels.len() + self.last_objects;
        u.pcm.resize_with(ch.max(u.pcm.len()), Vec::new);
        for p in u.pcm.iter_mut().take(ch) {
            p.clear();
            p.resize(n, 0.0);
        }
        u.labels.extend_from_slice(&self.last_labels);
        // objects play nowhere in a lost frame
        u.objects.extend(std::iter::repeat_n(None, self.last_objects));
        (u.samples, u.rate, u.class, u.lost, u.dialnorm_db, u.delay_frames) = (n, self.last_rate, self.last_class, true, self.last_dialnorm_db, self.last_delay_frames);
        self.core.lost(&mut u);
        ready.push_back(u);
    }
}

/// Kodi's DTS passthrough end to end: captured S16_LE in, units out.
pub struct Source<C: Dts> {
    pub unwrap: spdif::Unwrapper,
    pub decoder: Frames<C>,
    ready: VecDeque<Decoded>,
}

impl<C: Dts> Source<C> {
    /// `carrier`: the channels and rate Kodi's sink was opened with.
    pub fn new(core: C, carrier: (u32, u32)) -> Self {
        Self { unwrap: Default::default(), decoder: Frames::new(core, carrier), ready: VecDeque::with_capacity(POOL * 2) }
    }

    /// After a gap in the capture.
    pub fn reset(&mut self) {
        self.unwrap.reset();
        self.decoder.reset();
        while let Some(u) = self.ready.pop_front() {
            self.decoder.recycle(u);
        }
    }

    /// Takes captured interleaved S16_LE samples (2 or 8 channels). A burst
    /// whose frame cannot be taken or decoded is silence of its period.
    pub fn push_s16le(&mut self, bytes: &[u8]) {
        self.unwrap.push_s16le(bytes);
        while let Some(b) = self.unwrap.next_burst() {
            self.decoder.burst(b.frame, b.period, &mut self.ready);
        }
    }

    /// Takes a frame of an elementary stream (`frame::elementary`) as a
    /// burst's frame; a frame that cannot be decoded is as long as the last.
    pub fn push_frame(&mut self, frame: &[u8]) {
        self.decoder.burst(Some(frame), 0, &mut self.ready);
    }

    pub fn next_unit(&mut self) -> Option<Decoded> {
        self.ready.pop_front()
    }

    /// Hands a unit's buffers back once it has played.
    pub fn recycle(&mut self, u: Decoded) {
        self.decoder.recycle(u);
    }
}

#[cfg(any(test, feature = "test-support"))]
#[allow(dead_code, unused_imports)]
pub mod tests {
    use super::*;
    use frame::tests::{MONO_96K, STEREO, cores};
    use spdif::tests::{kodi_dts_core, kodi_dtshd};

    /// A decoder of fixed shape: `channels` of a tone at `rate`, `samples`
    /// a frame; the frames in `fails` (by count) fail as `Fail`, the ones in
    /// `panics` panic, the ones in `fallbacks` say they are the core's.
    pub struct Mock {
        pub labels: Vec<&'static str>,
        pub rate: u32,
        pub samples: usize,
        pub frame: usize,
        pub fails: Vec<(usize, Fail)>,
        pub panics: Vec<usize>,
        pub fallbacks: Vec<usize>,
        pub resets: std::sync::Arc<std::sync::atomic::AtomicU32>,
        pub wave: fn(usize, usize) -> f32,
        /// The object elements after the named ones.
        pub objects: Vec<Option<crate::Polar>>,
        pub dialnorm_db: f32,
        /// The block delay it says it has (Auro-3D's), frames at 48 kHz.
        pub delay: f64,
    }

    pub const SEVEN_ONE_FOUR: [&str; 12] = ["L", "R", "C", "LFE", "Ls", "Rs", "Lb", "Rb", "Tfl", "Tfr", "Trl", "Trr"];
    pub const FIVE_ONE: [&str; 6] = ["L", "R", "C", "LFE", "Ls", "Rs"];

    pub fn tone(_: usize, i: usize) -> f32 {
        0.25 * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 48_000.0).sin()
    }

    impl Mock {
        pub fn new(labels: &[&'static str], rate: u32, samples: usize) -> Self {
            Self { labels: labels.to_vec(), rate, samples, frame: 0, fails: vec![], panics: vec![], fallbacks: vec![], resets: Default::default(), wave: tone, objects: vec![], dialnorm_db: 0.0, delay: 0.0 }
        }
    }

    impl Dts for Mock {
        fn decode_into(&mut self, _: &frame::Au<'_>, out: &mut Decoded) -> Result<(), Fail> {
            let k = self.frame;
            self.frame += 1;
            if self.panics.contains(&k) {
                panic!("a decoder that panics");
            }
            if let Some((_, f)) = self.fails.iter().find(|(at, _)| *at == k) {
                return Err(*f);
            }
            let n = self.samples;
            let all = self.labels.len() + self.objects.len();
            out.pcm.resize_with(all.max(out.pcm.len()), Vec::new);
            for (c, p) in out.pcm.iter_mut().take(all).enumerate() {
                p.clear();
                p.extend((0..n).map(|i| (self.wave)(c, k * n + i)));
            }
            out.labels.extend_from_slice(&self.labels);
            out.objects.extend_from_slice(&self.objects);
            out.samples = n;
            out.rate = self.rate;
            out.dialnorm_db = self.dialnorm_db;
            out.fallback = self.fallbacks.contains(&k);
            out.class = if out.fallback { Class::Core } else { Class::Ma };
            out.delay_frames = self.delay;
            Ok(())
        }
        fn reset(&mut self) {
            self.resets.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// `n` Master Audio bursts as Kodi writes them on its 8-channel carrier
    /// (type 17, period 8192), the frames the stereo fixture's cores
    /// cycled: valid cores for `frame::split`, which a `Mock` does not decode.
    pub fn ma_bursts(n: usize) -> Vec<u8> {
        let cores = cores(STEREO);
        (0..n).flat_map(|k| kodi_dtshd(&cores[k % cores.len()], 8192)).collect()
    }

    const CARRIER: (u32, u32) = (8, 192_000);

    fn units<C: Dts>(src: &mut Source<C>) -> Vec<Decoded> {
        std::iter::from_fn(|| src.next_unit()).collect()
    }

    /// Every burst is a unit of its frame's samples, whatever the read size;
    /// the channels carry their names.
    #[test]
    fn a_burst_is_a_unit() {
        for read in [6usize * 16, 7680, 49_152] {
            let mut src = Source::new(Mock::new(&FIVE_ONE, 48_000, 512), CARRIER);
            let mut got = Vec::new();
            for piece in ma_bursts(12).chunks(read) {
                src.push_s16le(piece);
                got.extend(units(&mut src));
            }
            assert_eq!(got.len(), 12, "read {read}");
            assert!(got.iter().all(|u| (u.samples, u.rate, u.lost, u.channels()) == (512, 48_000, false, 6)));
            assert_eq!(got[0].labels, FIVE_ONE);
            assert_eq!(src.unwrap.dts_bursts, 12);
        }
    }

    /// A frame that fails, a burst flagged in error and a burst whose frame
    /// is not Kodi's are each silence of the burst's time at the last good
    /// rate and with its channels; the fraction of a sample a time is not a
    /// whole number of is carried, not lost.
    #[test]
    fn a_frame_that_cannot_be_decoded_is_silence_of_its_time() {
        let mut mock = Mock::new(&FIVE_ONE, 44_100, 512);
        mock.fails = vec![(3, Fail::Core), (4, Fail::Xll)];
        let mut src = Source::new(mock, CARRIER);
        let mut stream = ma_bursts(10);
        stream[5 * 32_768 + 4] |= 0x80; // burst 5 flagged in error
        stream[7 * 32_768 + 9] ^= 0xff; // burst 7 without Kodi's start code
        let mut got = Vec::new();
        for piece in stream.chunks(7680) {
            src.push_s16le(piece);
            got.extend(units(&mut src));
        }
        let shape: Vec<(bool, usize)> = got.iter().map(|u| (u.lost, u.channels())).collect();
        assert_eq!(shape.len(), 10);
        assert_eq!(shape.iter().filter(|s| s.0).count(), 4, "{shape:?}");
        assert!(got.iter().all(|u| u.rate == 44_100 && u.channels() == 6));
        let lost: usize = got.iter().filter(|u| u.lost).map(|u| u.samples).sum();
        // 10.667 ms at 44.1 kHz is 470.4 samples
        assert!((lost as f64 - 4.0 * 470.4).abs() <= 1.0, "{lost}");
        assert!(got.iter().filter(|u| u.lost).all(|u| u.pcm[..6].iter().all(|p| p.iter().all(|v| *v == 0.0))));
        let d = &src.decoder;
        assert_eq!((d.silent, d.errors, src.unwrap.flagged, src.unwrap.bad_prefix), (4, 2, 1, 1));
    }

    /// Before any good frame there is nothing to be silent as: a lost burst
    /// gives no unit, and the stream goes on.
    #[test]
    fn a_stream_that_starts_with_a_lost_frame_gives_nothing_for_it() {
        let mut mock = Mock::new(&FIVE_ONE, 48_000, 512);
        mock.fails = vec![(0, Fail::Pending)];
        let mut src = Source::new(mock, CARRIER);
        src.push_s16le(&ma_bursts(3));
        assert_eq!(units(&mut src).len(), 2);
        assert_eq!(src.decoder.silent, 1);
    }

    /// A decoder that panics costs that frame (silent), is reset, and is
    /// muted only after `MOST_PANICS` in a row, until a reset.
    #[test]
    fn a_panic_is_caught_per_frame_and_a_stream_of_them_is_muted_until_reset() {
        let mut mock = Mock::new(&FIVE_ONE, 48_000, 512);
        mock.panics = vec![2];
        let resets = mock.resets.clone();
        let mut src = Source::new(mock, CARRIER);
        src.push_s16le(&ma_bursts(6));
        let got = units(&mut src);
        assert_eq!(got.iter().map(|u| u.lost).collect::<Vec<_>>(), [false, false, true, false, false, false]);
        assert_eq!((src.decoder.panics, resets.load(std::sync::atomic::Ordering::Relaxed)), (1, 1));
        // every frame from here on
        let mut mock = Mock::new(&FIVE_ONE, 48_000, 512);
        mock.panics = (1..100).collect();
        let mut src = Source::new(mock, CARRIER);
        src.push_s16le(&ma_bursts(14));
        let got = units(&mut src);
        assert_eq!(got.len(), 14);
        assert!(got[1..].iter().all(|u| u.lost));
        assert_eq!(src.decoder.panics, MOST_PANICS as u64, "muted: the decoder is not called again");
        src.reset();
        src.push_s16le(&ma_bursts(1));
        assert_eq!(units(&mut src).len(), 1);
        assert_eq!(src.decoder.panics, MOST_PANICS as u64 + 1, "called again after the reset");
    }

    /// A decoder's nonsense (no channels, a rate of 0, short channels) is a
    /// failed frame, not a unit.
    #[test]
    fn a_frame_that_is_not_a_frame_is_a_failed_one() {
        struct Nonsense(usize);
        impl Dts for Nonsense {
            fn decode_into(&mut self, _: &frame::Au<'_>, out: &mut Decoded) -> Result<(), Fail> {
                self.0 += 1;
                let (rate, labels, len) = match self.0 {
                    1 => (48_000, 6, 512),
                    2 => (0, 6, 512),
                    3 => (48_000, 0, 512),
                    4 => (48_000, 6, 100),
                    _ => (48_000, 6, 512),
                };
                out.pcm.resize_with(6, Vec::new);
                out.pcm.iter_mut().for_each(|p| p.resize(len, 0.0));
                out.labels.extend_from_slice(&FIVE_ONE[..labels]);
                (out.samples, out.rate) = (512, rate);
                Ok(())
            }
            fn reset(&mut self) {}
        }
        let mut src = Source::new(Nonsense(0), CARRIER);
        src.push_s16le(&ma_bursts(5));
        let got: Vec<bool> = std::iter::from_fn(|| src.next_unit()).map(|u| u.lost).collect();
        assert_eq!(got, [false, true, true, true, false]);
        assert_eq!(src.decoder.errors, 3);
    }

    /// A core stream (type 11, two channels at the core's rate) is units of
    /// the core's own length; the pool gives its buffers back.
    #[test]
    fn core_bursts_are_units_and_the_pool_is_bounded() {
        let cores = cores(STEREO);
        let mut src = Source::new(Mock::new(&["L", "R"], 48_000, 512), (2, 48_000));
        for c in &cores {
            src.push_s16le(&kodi_dts_core(c, iec_type_512()));
        }
        let got = units(&mut src);
        assert_eq!(got.len(), 10);
        for u in got {
            src.recycle(u);
        }
        for _ in 0..3 * POOL {
            let u = Decoded::default();
            src.recycle(u);
        }
        assert!(src.decoder.pool.len() <= POOL);
    }

    fn iec_type_512() -> u16 {
        crate::iec::TYPE_DTS_512
    }

    /// The real decoder on the committed fixtures: a stereo core at 48 kHz
    /// and a mono one at its own rate, as core bursts and as type-17 bursts
    /// without an extension substream (core-only HD passthrough). The frames
    /// come out as the decoder gives them directly, named, undelayed: the core
    /// alone has no lossless samples, so no Auro-3D, and starts no block delay
    /// (`auro::Auro::holds`), told 0.
    #[test]
    fn the_real_core_decoder_plays_core_streams() {
        for (stream, labels) in [(STEREO, vec!["L", "R"]), (MONO_96K, vec!["C"])] {
            let frames = cores(stream);
            let mut direct = dca::PcmDecoder::new();
            let want: Vec<dca::CorePcmFrame> = frames.iter().map(|f| direct.push_access_unit(f).unwrap().pcm).collect();
            for hd in [false, true] {
                let mut src = Source::new(DcaCore::new(), if hd { (8, 192_000) } else { (2, want[0].sample_rate) });
                for f in &frames {
                    src.push_s16le(&if hd { kodi_dtshd(f, 8192) } else { kodi_dts_core(f, crate::iec::TYPE_DTS_512) });
                }
                let got = units(&mut src);
                assert_eq!(got.len(), 10, "hd {hd}");
                // the stream's sound as the decoder gives it, bit for bit, from its first sample
                let mut played = Vec::new();
                let mut wanted = Vec::new();
                for (u, w) in got.iter().zip(&want) {
                    assert_eq!((&u.labels[..labels.len()], u.rate, u.samples, u.lost, u.fallback, u.class, u.delay_frames), (&labels[..], w.sample_rate, w.samples_per_channel(), false, false, Class::Core, 0.0));
                    played.extend_from_slice(&u.pcm[0][..u.samples]);
                    wanted.extend_from_slice(&w.fullband_channels[0]);
                }
                assert_eq!(played[..], wanted[..], "hd {hd}: the same samples, undelayed");
            }
        }
    }

    /// The core alone, then frames with an extension substream: a stream that began as the
    /// core alone plays undelayed, told 0, and its frames with a substream play as their core,
    /// still undelayed, the sound continuous (the same samples as the core alone gives), each
    /// counted as a defect; no silence comes into it. After a seek a frame with a substream
    /// starts a delayed stream (silence before its first frame, told the block), in which a
    /// core-alone frame stands in, delayed; and after another seek the core alone is
    /// undelayed again.
    #[test]
    fn a_stream_of_the_core_alone_stays_undelayed_and_a_late_substream_is_a_counted_defect() {
        let frames = cores(STEREO);
        let mut direct = dca::PcmDecoder::new();
        let want: Vec<Vec<f32>> = frames.iter().map(|f| direct.push_access_unit(f).unwrap().pcm.fullband_channels[0].clone()).collect();
        // a substream that is no substream: decoded with it, the core plays as a fallback
        let with_exss = |f: &[u8]| -> Vec<u8> { f.iter().copied().chain([0u8; 40]).collect() };
        let mut core = DcaCore::new();
        let mut out = Decoded::default();
        let mut play = |core: &mut DcaCore, bytes: &[u8]| -> (Vec<f32>, f64, bool) {
            // as `Frames::unit` hands each frame its unit
            out.labels.clear();
            out.objects.clear();
            out.delay_frames = 0.0;
            core.decode_into(&frame::split(bytes).unwrap(), &mut out).unwrap();
            (out.pcm[0][..out.samples].to_vec(), out.delay_frames, out.fallback)
        };
        // the core alone, then substreams in it: every frame as decoded, in sequence, told 0
        for k in 0..10 {
            let bytes = if k < 5 { frames[k].clone() } else { with_exss(&frames[k]) };
            let (pcm, delay, fallback) = play(&mut core, &bytes);
            assert_eq!((pcm, delay, fallback), (want[k].clone(), 0.0, false), "frame {k}");
        }
        assert_eq!(core.auro.late_substreams, 5);
        // a seek: a frame with a substream starts a delayed stream, silence before it
        core.forget();
        let (pcm, delay, fallback) = play(&mut core, &with_exss(&frames[0]));
        assert!(fallback && delay == auro::DELAY as f64 && pcm.iter().all(|v| *v == 0.0), "a stream after a seek, told the block");
        let (_, delay, _) = play(&mut core, &frames[1]);
        assert_eq!(delay, auro::DELAY as f64, "a core-alone frame within it stands in");
        core.forget();
        let (_, delay, _) = play(&mut core, &frames[2]);
        assert_eq!(delay, 0.0, "the core alone after a seek");
        assert_eq!(core.auro.late_substreams, 5);
    }

    /// Cut, flipped and spliced frames through the real decoder: no panic,
    /// no hang, and every unit has the shape of sound.
    #[test]
    fn mangled_frames_never_break_the_real_decoder() {
        let frames = cores(STEREO);
        let mut x = 0x9e37_79b9u32;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        let mut src = Source::new(DcaCore::new(), (8, 192_000));
        for round in 0..300 {
            let mut f = frames[round % frames.len()].clone();
            match next() % 4 {
                0 => f.truncate((next() as usize % f.len()).max(1)),
                1 => (0..1 + next() % 8).for_each(|_| {
                    let i = next() as usize % f.len();
                    f[i] ^= 1 << (next() % 8);
                }),
                2 => f.splice(100..100, frames[(round + 3) % frames.len()][..60].iter().copied()).for_each(drop),
                _ => {}
            }
            // a burst of Kodi's, whatever is in it
            src.push_s16le(&kodi_dtshd(&f, 8192));
            while let Some(u) = src.next_unit() {
                assert!(u.samples > 0 && u.rate > 0 && u.pcm.len() >= u.channels() && u.pcm.iter().take(u.channels()).all(|p| p.len() >= u.samples));
                assert!(u.pcm.iter().take(u.channels()).flatten().all(|v| v.is_finite()));
                src.recycle(u);
            }
        }
    }

    fn facts(x: bool, exss: bool, descriptor: Option<bool>, fallback: bool) -> Facts {
        Facts { x, exss, descriptor, fallback }
    }

    /// The decision, frame by frame, on what the frames say: the paths a real stream takes
    /// at a seek, a damaged frame, an item change.
    #[test]
    fn a_dts_x_stream_ends_on_frames_that_say_it_is_not_and_on_nothing_else() {
        const FRAME: usize = 512;
        let enough = (NOT_X_S * 48_000.0) as usize / FRAME + 1;
        let x_on = || {
            let mut s = XStream::default();
            assert!(s.see(&facts(true, true, Some(true), false), 48_000, FRAME));
            s
        };
        // no frame has said so
        assert!(!XStream::default().see(&facts(false, true, None, false), 48_000, FRAME));
        // nothing is said: a damaged EXSS, a core-only frame, the core in place of a frame
        // that did not decode (Pending, after a reset or panic: it says not-X by its class
        // and descriptor alike, and is not believed), a lossless frame at another rate
        // that is a core's
        let mut s = x_on();
        for _ in 0..4 * enough {
            assert!(s.see(&facts(false, true, None, true), 48_000, FRAME), "a damaged EXSS is a fallback");
            assert!(s.see(&facts(false, false, None, false), 48_000, FRAME), "core only");
            assert!(s.see(&facts(false, true, Some(false), true), 48_000, FRAME), "fallback");
            assert!(s.see(&facts(false, true, None, true), 48_000, FRAME), "a core in a 96 kHz stream's place");
        }
        // a decoded frame without the extension, now and then, is not the end: an X frame
        // between them says it again
        let mut s = x_on();
        for _ in 0..4 * enough {
            for _ in 0..enough - 1 {
                assert!(s.see(&facts(false, true, Some(false), false), 48_000, FRAME), "missed syncword");
            }
            assert!(s.see(&facts(true, true, Some(true), false), 48_000, FRAME));
        }
        // the next item says it is not, and keeps saying it: another stream
        let mut s = x_on();
        for k in 0..enough {
            assert_eq!(s.see(&facts(false, true, Some(false), false), 48_000, FRAME), k + 1 < enough, "frame {k}");
        }
        // decoded frames at another rate: one (a lossy-route frame of a damaged EXSS inside a
        // 96 kHz film) is not another stream, a run of them lasting NOT_X_S is, and a frame at
        // the stream's rate between them starts the run again
        let mut s = x_on();
        assert!(s.see(&facts(false, true, Some(false), false), 96_000, FRAME), "one frame at another rate");
        let mut s = x_on();
        for _ in 0..4 * enough {
            for _ in 0..enough - 1 {
                assert!(s.see(&facts(false, true, Some(false), false), 48_000, FRAME));
                assert_eq!(s.other, 0, "a decoded frame at the stream's rate ends the run");
                assert!(s.see(&facts(false, true, None, false), 96_000, FRAME));
            }
            s.see(&facts(true, true, Some(true), false), 48_000, FRAME);
        }
        let mut s = x_on();
        let at_96 = 2 * enough; // (NOT_X_S of 96 kHz is twice the samples)
        for k in 0..at_96 {
            assert_eq!(s.see(&facts(false, true, None, false), 96_000, FRAME), k + 1 < at_96, "frame {k}");
        }
        // a single core-only frame, at any rate: nothing; a run of them lasting NOT_X_S is a
        // plain DTS core item
        let mut s = x_on();
        assert!(s.see(&facts(false, false, None, false), 48_000, FRAME), "one core-only frame");
        assert!(s.see(&facts(false, true, None, false), 48_000, FRAME), "a frame with an EXSS ends the run");
        for _ in 0..enough - 1 {
            assert!(s.see(&facts(false, false, None, false), 48_000, FRAME));
        }
        assert!(s.see(&facts(false, true, None, false), 48_000, FRAME), "and so does a damaged one");
        for k in 0..enough {
            assert_eq!(s.see(&facts(false, false, None, false), 48_000, FRAME), k + 1 < enough, "core-only frame {k}");
        }
        // a damaged EXSS (a fallback: the core plays) between the frames that say it is not
        // keeps the run: the item is another stream all the same
        let mut s = x_on();
        for k in 0..enough {
            if k % 3 == 1 {
                assert!(s.see(&facts(false, true, None, true), 48_000, FRAME));
            }
            assert_eq!(s.see(&facts(false, true, Some(false), false), 48_000, FRAME), k + 1 < enough, "frame {k}");
        }
        // a lossy asset says it with its descriptor (a lossy item after X, an HRA one)
        let mut s = x_on();
        for _ in 0..enough {
            s.see(&facts(false, true, Some(false), false), 48_000, FRAME);
        }
        assert!(!s.on);
    }

    /// A real DTS:X stream (`X_DTS`, a raw `.dts` of a minute of one): none of its frames is
    /// delayed once the stream has said what it is (its first frame with an EXSS says it),
    /// not the frame after a damaged EXSS, not the frames after a seek. Skipped without it.
    #[test]
    #[ignore = "needs a DTS:X stream (X_DTS=path to a raw .dts)"]
    fn a_real_dts_x_stream_is_never_delayed() {
        let path = std::env::var_os("X_DTS").expect("X_DTS");
        let bytes = std::fs::read(&path).unwrap();
        let frames: Vec<&[u8]> = frame::elementary(&bytes).take(1200).collect();
        let mut core = DcaCore::new();
        let (mut x_frames, mut first_x, mut decoded, mut damaged_failed) = (0, None, 0, 0);
        let mut longest = 0usize;
        for (k, f) in frames.iter().enumerate() {
            let au = frame::split(f).unwrap();
            // a damaged EXSS every 200 frames: the extension substream is noise
            let noise: Vec<u8>;
            let au = if k % 200 == 150 && au.exss.is_some() {
                noise = au.exss.unwrap().iter().enumerate().map(|(i, b)| b ^ (i as u8).wrapping_mul(37)).collect();
                frame::Au { core: au.core, exss: Some(&noise) }
            } else {
                au
            };
            let mut out = Decoded::default();
            if k == 600 {
                // a seek: the core before the extension, as after a join
                core.forget();
            }
            if core.decode_into(&au, &mut out).is_err() {
                damaged_failed += 1;
                continue;
            }
            decoded += 1;
            // the stream's own runs, as they stand: the headroom of NOT_X_S
            longest = longest.max(core.x_stream.not).max(core.x_stream.bare).max(core.x_stream.other);
            let x = matches!(out.class, Class::X | Class::XImax) || !out.objects.is_empty();
            if x {
                x_frames += 1;
                first_x.get_or_insert(k);
            }
            if first_x.is_some() {
                assert_eq!(out.delay_frames, 0.0, "frame {k} of a DTS:X stream is delayed");
            }
        }
        eprintln!("{path:?}: {decoded} frames decoded, {damaged_failed} failed, {x_frames} DTS:X, the first at {first_x:?}");
        eprintln!("the longest run (not X, core-only, another rate) in the stream: {longest} samples (NOT_X_S is {})", (NOT_X_S * 48_000.0) as usize);
        assert!(first_x.is_some(), "no DTS:X in it");
        assert!((longest as f32) < NOT_X_S * 48_000.0 / 2.0, "{longest} samples of 'not X' inside DTS:X: NOT_X_S has no headroom");
    }

    /// A DTS:X item and then a plain lossless one (`X_DTS`, `MA_DTS`: raw `.dts` of a minute
    /// each) on the same decoder, no reset between (Kodi's stop does not reset it): the plain
    /// one is delayed from the first frame that says it is not X. And X, a panic, then a
    /// damaged frame: still told 0, no frame of it silenced by the stage.
    #[test]
    #[ignore = "needs a DTS:X and a plain DTS-HD MA stream (X_DTS, MA_DTS)"]
    fn a_plain_item_after_a_dts_x_one_is_delayed_and_a_panic_does_not_end_x() {
        let x_bytes = std::fs::read(std::env::var_os("X_DTS").expect("X_DTS")).unwrap();
        let ma_bytes = std::fs::read(std::env::var_os("MA_DTS").expect("MA_DTS")).unwrap();
        let mut core = DcaCore::new();
        // a unit of its own per frame, as `Frames` makes them
        let mut out;
        for f in frame::elementary(&x_bytes).take(200) {
            out = Decoded::default();
            core.decode_into(&frame::split(f).unwrap(), &mut out).unwrap();
            assert_eq!(out.delay_frames, 0.0);
        }
        // a panic mid-stream and a damaged frame after it
        core.panicked();
        let f = frame::elementary(&x_bytes).nth(200).unwrap();
        let au = frame::split(f).unwrap();
        let noise: Vec<u8> = au.exss.unwrap().iter().enumerate().map(|(i, b)| b ^ (i as u8).wrapping_mul(37)).collect();
        let damaged = frame::Au { core: au.core, exss: Some(&noise) };
        out = Decoded::default();
        core.decode_into(&damaged, &mut out).unwrap();
        assert_eq!(out.delay_frames, 0.0, "a damaged frame of DTS:X after a panic");
        assert!(out.pcm.iter().take(out.channels()).any(|p| p[..out.samples].iter().any(|&v| v != 0.0)), "silenced");
        // the next item, no reset: the plain lossless one is delayed once its frames have said, for
        // `NOT_X_S`, that it is not DTS:X
        let mut delayed_from = None;
        for (k, f) in frame::elementary(&ma_bytes).take(300).enumerate() {
            out = Decoded::default();
            if core.decode_into(&frame::split(f).unwrap(), &mut out).is_err() {
                continue;
            }
            if out.delay_frames > 0.0 {
                delayed_from.get_or_insert(k);
            } else {
                assert!(delayed_from.is_none(), "frame {k} undelayed after the delay began");
            }
        }
        eprintln!("the plain item is delayed from its frame {delayed_from:?}");
        assert!(delayed_from.is_some_and(|k| k < 30), "{delayed_from:?}");
    }

    /// Streams from `BD_DTS_DIR`: the synthetic Kodi capture of each
    /// decodes to the same samples as the frames given to the decoder
    /// directly, with no frame lost, the frames the lossless decoder
    /// buffers at the start the core's (flagged), none after them, and a
    /// second pass allocation free is for a real-time caller. Skipped without the directory.
    #[test]
    fn corpus_streams_decode_as_the_decoder_alone_does() {
        let Some(dir) = std::env::var_os("BD_DTS_DIR") else {
            eprintln!("skipping: BD_DTS_DIR is not set");
            return;
        };
        for entry in std::fs::read_dir(dir).expect("the corpus directory").flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "dts") {
                continue;
            }
            let bytes = std::fs::read(&path).unwrap();
            let frames: Vec<&[u8]> = frame::elementary(&bytes).take(300).collect();
            let mut direct = DcaCore::new();
            let mut src = Source::new(DcaCore::new(), CARRIER);
            let mut fallbacks = 0;
            for (k, f) in frames.iter().enumerate() {
                let au = frame::split(f).unwrap();
                let mut want = Decoded::default();
                let r = direct.decode_into(&au, &mut want);
                src.push_s16le(&kodi_dtshd(f, 8192));
                let Some(got) = src.next_unit() else {
                    // nothing to be silent as before a first good frame
                    assert!(r.is_err(), "{path:?}: no unit for frame {k}");
                    continue;
                };
                assert!(r.is_ok() == !got.lost, "{path:?}: frame {k}");
                if r.is_ok() {
                    assert_eq!((got.samples, got.rate, &got.labels), (want.samples, want.rate, &want.labels), "{path:?}: frame {k}");
                    for c in 0..got.channels() {
                        assert_eq!(got.pcm[c], want.pcm[c], "{path:?}: frame {k} channel {c}");
                    }
                }
                fallbacks += got.fallback as usize;
                src.recycle(got);
            }
            assert_eq!(src.decoder.errors, 0, "{path:?}: frames lost");
            eprintln!("{path:?}: {} frames, {fallbacks} played from the core", frames.len());
        }
    }
}
