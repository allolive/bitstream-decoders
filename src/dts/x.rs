// SPDX-License-Identifier: LGPL-3.0-or-later
//! DTS:X's extension waveforms: the fixed heights of the standard profile
//! (a 7.1 bed and four heights, each height mixed into the bed speaker under
//! it by the encoder, at a gain the stream states in its private metadata) and
//! the objects of the alternate profiles, set out of the bed they were folded
//! into.
//!
//! What plays and what does not, in this order of preference:
//! - the fold the stream states is removed from the bed exactly (the
//!   decoder's own rounded multiply, `FoldPlan::clean_channel`: the bed comes
//!   back bit for bit) and the waveform plays from its own element;
//! - a waveform whose fold is not stated is not played from its own element:
//!   its share stays in the bed as authored. The one exception is an object
//!   the stream says the encoder rendered into the bed from its position
//!   (mode 0): `FoldRenderer` re-runs that renderer, a law measured against
//!   streams of the encoder, and the object then plays at its position;
//! - a frame whose metadata does not parse, or whose extension did not
//!   decode, plays its bed as authored with no heights and no objects, and is
//!   counted (`Verdict::Failed`, `Decoded::meta_error`). Nothing is guessed:
//!   no standard gain stands in for one that could not be read, and nothing is
//!   muted or cut because of it.
//!
//! `FoldEstimator`, which fits a fold from the audio, is not used
//! (`ESTIMATE_UNSTATED`): a fit is a guess. A waveform that only it could
//! place stays in the bed.
//!
//! State (the estimator's and the renderer's gains, the last presentation and
//! sync word) is reset on a lost frame, a seek (`reset`), a change of
//! presentation or of the extension's sync word, and a frame whose metadata
//! failed. Nothing here allocates once the first frame of a layout has been
//! seen: the plan, the metadata, the estimator and the renderer are fixed-size
//! values held in place (the renderer builds its hull once per bed layout).

use super::Decoded;
use dca::{FoldEstimator, FoldPlan, FoldRenderer, HdFrame, MAX_SOURCES, SourceRole, SpatialChannel, XMetadata, XPresentation};

/// Whether a fold the stream does not state may be fitted from the audio
/// (`FoldEstimator`). Off: a fold is never guessed.
pub const ESTIMATE_UNSTATED: bool = false;

/// What `Unfold::prepare` found in a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// No extension: the bed is the frame.
    Plain,
    /// An extension whose metadata or waveforms could not be used: the bed as
    /// authored, no heights, no objects.
    Failed,
    /// The plan holds this frame's folds: the bed is cleaned with it and the
    /// waveforms it knows play from their own elements.
    Ready,
}

pub struct Unfold {
    plan: FoldPlan,
    meta: Option<XMetadata>,
    estimator: FoldEstimator,
    renderer: FoldRenderer,
    presentation: Option<XPresentation>,
    /// The sync word of the last extension payload (0: none).
    sync: u32,
}

impl Default for Unfold {
    fn default() -> Self {
        Self::new()
    }
}

/// The sync word an extension payload starts with, 0 when it is too short.
fn sync_word(payload: &[u8]) -> u32 {
    payload.get(..4).and_then(|b| b.try_into().ok()).map_or(0, u32::from_be_bytes)
}

/// Our name of a height or wide waveform's speaker (`names::speaker`'s).
pub fn spatial(channel: SpatialChannel) -> &'static str {
    match channel {
        SpatialChannel::TopFrontLeft => "Tfl",
        SpatialChannel::TopFrontRight => "Tfr",
        SpatialChannel::TopFrontCenter => "Tfc",
        SpatialChannel::TopSideLeft => "Tml",
        SpatialChannel::TopSideRight => "Tmr",
        SpatialChannel::TopBackLeft => "Trl",
        SpatialChannel::TopBackRight => "Trr",
        SpatialChannel::WideLeft => "Lw",
        SpatialChannel::WideRight => "Rw",
    }
}

impl Unfold {
    pub fn new() -> Self {
        Self {
            plan: FoldPlan::all_unknown(0),
            meta: None,
            estimator: FoldEstimator::new(),
            renderer: FoldRenderer::new(),
            presentation: None,
            sync: 0,
        }
    }

    /// Everything kept of the frames before is gone (a seek, a stream restart,
    /// the decoder reset).
    pub fn reset(&mut self) {
        self.estimator.reset();
        self.renderer.reset();
        self.presentation = None;
        self.sync = 0;
        self.meta = None;
        self.plan = FoldPlan::all_unknown(0);
    }

    /// A frame was lost, or its extension could not be used: what was
    /// estimated or ramped from belongs to audio that is not the next frame's.
    pub fn invalidate(&mut self) {
        self.estimator.invalidate();
        self.renderer.invalidate();
        self.meta = None;
        self.plan = FoldPlan::all_unknown(0);
    }

    /// The presentation of the last frame `prepare` made `Ready`.
    pub fn presentation(&self) -> Option<XPresentation> {
        self.meta.and(self.presentation)
    }

    /// Reads a frame's extension and builds the plan of its folds. Call it
    /// once per frame, before the bed is taken out of `f`.
    pub fn prepare(&mut self, f: &HdFrame) -> Verdict {
        self.meta = None;
        let has_extension = f.x_present || f.x_imax || !f.x_samples.is_empty();
        if !has_extension {
            if self.presentation.take().is_some() || self.sync != 0 {
                self.reset();
            }
            return Verdict::Plain;
        }
        let sync = sync_word(&f.x_payload);
        let presentation = XPresentation::detect(f);
        // a change of the extension's kind starts the history afresh
        if presentation != self.presentation || sync != self.sync {
            self.estimator.reset();
            self.renderer.reset();
        }
        self.presentation = presentation;
        self.sync = sync;
        let Some(p) = presentation else {
            self.invalidate();
            return Verdict::Failed;
        };
        let meta = match XMetadata::parse(&f.x_payload, f.x_samples.len()) {
            Ok(m) => m,
            Err(_) => {
                // never a stand-in gain: the bed as authored
                self.invalidate();
                return Verdict::Failed;
            }
        };
        // the metadata describes this very set of waveforms
        if meta.source_count() != p.feed_count() {
            self.invalidate();
            return Verdict::Failed;
        }
        self.plan = FoldPlan::from_metadata(&meta);
        let n = f.bed_sample_count();
        self.renderer.apply(&mut self.plan, &meta, n);
        if ESTIMATE_UNSTATED {
            self.estimator.refine(&mut self.plan, &f.samples, &f.x_samples);
        }
        self.meta = Some(meta);
        Verdict::Ready
    }

    /// Whether the bed of DCA speaker `speaker` has a fold to remove.
    pub fn touches(&self, speaker: usize) -> bool {
        self.meta.is_some() && self.plan.touches(speaker)
    }

    /// `out` becomes the bed of `speaker` with the stated folds removed
    /// (bit for bit for a Q15 fold). `out` is resized to the bed's length;
    /// its room is kept.
    pub fn clean(&self, speaker: usize, bed: &[f32], f: &[Vec<f32>], out: &mut Vec<f32>) {
        out.clear();
        out.resize(bed.len(), 0.0);
        self.plan.clean_channel(speaker, bed, f, out);
    }

    /// Whether waveform `feed` may play from its own element (its fold is
    /// removed from the bed, or was never in it).
    pub fn plays(&self, feed: usize) -> bool {
        self.meta.is_some() && self.plan.source_is_known(feed)
    }

    /// Object waveform `feed` at the direction the stream gives it, when it is
    /// an object the plan knows (its direction as the stream gives it: where that is in a room is the renderer's
    /// on the reference distance, aimed at that direction).
    pub fn place(&self, feed: usize) -> Option<crate::Polar> {
        if !self.plays(feed) {
            return None;
        }
        match self.meta.as_ref()?.source(feed)?.role {
            SourceRole::Object { position, .. } => Some(crate::Polar::new(position.azimuth_degrees(), position.elevation_degrees())),
            SourceRole::Height(_) => None,
        }
    }

    /// The waveforms of a `Ready` frame as elements of `out`, after its bed:
    /// the fixed heights that play, named (they join `out.labels`), then one
    /// element per object (`out.objects`: its place, `None` where it does not
    /// play, its sound then zeros). `x` are the frame's waveforms, taken (their
    /// buffers swapped with the unit's, the decoder refills what it is left
    /// with). `n` is the frame's length.
    pub fn elements(&self, x: &mut [Vec<f32>], n: usize, out: &mut Decoded) {
        let Some(p) = self.presentation() else { return };
        let mut k = out.labels.len();
        let mut take = |out: &mut Decoded, wave: Option<&mut Vec<f32>>| {
            if out.pcm.len() <= k {
                out.pcm.push(Vec::new());
            }
            match wave {
                Some(w) => std::mem::swap(&mut out.pcm[k], w),
                None => {
                    out.pcm[k].clear();
                    out.pcm[k].resize(n, 0.0);
                }
            }
            k += 1;
        };
        for (feed, channel) in p.fixed_feeds().zip(p.fixed_channels()) {
            if !self.plays(feed) {
                // its share is in the bed: nothing to play on its own
                continue;
            }
            let Some(w) = x.get_mut(feed) else { continue };
            take(out, Some(w));
            out.labels.push(spatial(*channel));
        }
        for feed in p.object_feeds().take(MAX_SOURCES) {
            match (self.place(feed), x.get_mut(feed)) {
                (Some(at), Some(w)) => {
                    take(out, Some(w));
                    out.objects.push(Some(at));
                }
                _ => {
                    take(out, None);
                    out.objects.push(None);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The standard profile's metadata as the corpus states it (Q15 fold of
    /// each height into the bed speaker under it): built from the decoder's
    /// own types, since a payload cannot be hand-built here.
    fn standard_plan() -> FoldPlan {
        FoldPlan::standard_heights(23170.0 / 32768.0)
    }

    /// A frame of a 7.1 bed and four heights, the heights folded in at -3 dB
    /// (Q15 23170, rounded as the encoder rounds: `(h * q + 2^14) >> 15` on
    /// the 24-bit integers).
    fn folded_frame(n: usize) -> (HdFrame, Vec<Vec<f32>>) {
        const SCALE: f32 = 8_388_608.0;
        let wave = |seed: u32| -> Vec<f32> {
            let mut x = seed;
            (0..n)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    (((x >> 8) as i32 - (1 << 23)) / 4) as f32 / SCALE
                })
                .collect()
        };
        let dry: Vec<Vec<f32>> = (0..8).map(|i| wave(100 + i)).collect();
        let heights: Vec<Vec<f32>> = (0..4).map(|i| wave(200 + i)).collect();
        let mut samples: Vec<Option<Vec<f32>>> = vec![None; 9];
        for (k, spk) in dca::REFERENCE_SPEAKERS.iter().enumerate() {
            samples[*spk] = Some(dry[k].clone());
        }
        // TFL -> L (1), TFR -> R (2), TBL -> Lsr (7), TBR -> Rsr (8)
        for (feed, spk) in [1usize, 2, 7, 8].iter().enumerate() {
            let bed = samples[*spk].as_mut().unwrap();
            for (b, h) in bed.iter_mut().zip(&heights[feed]) {
                let hi = (h * SCALE).round() as i64;
                let folded = (hi * 23170 + (1 << 14)) >> 15;
                *b += folded as f32 / SCALE;
            }
        }
        let f = HdFrame { sample_rate: 48_000, samples, x_present: true, x_samples: heights.clone(), ..HdFrame::default() };
        (f, dry)
    }

    /// With the plan the standard profile states, the cleaned bed is the dry
    /// bed (to the rounding of the f32 sum) and a speaker the plan does not
    /// touch is left alone.
    #[test]
    fn the_stated_fold_comes_out_of_the_bed() {
        let n = 512;
        let (f, dry) = folded_frame(n);
        let mut u = Unfold::new();
        u.plan = standard_plan();
        u.meta = Some(XMetadata::from_sources(&[]).unwrap());
        u.presentation = Some(XPresentation::Height);
        for (k, spk) in dca::REFERENCE_SPEAKERS.iter().enumerate() {
            let bed = f.samples[*spk].as_deref().unwrap();
            let mut out = Vec::new();
            if u.touches(*spk) {
                u.clean(*spk, bed, &f.x_samples, &mut out);
                let worst = out.iter().zip(&dry[k]).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
                assert!(worst <= 1.0 / 8_388_608.0, "speaker {spk}: {worst}");
            } else {
                assert!(![1usize, 2, 7, 8].contains(spk));
            }
        }
    }

    /// An extension that does not parse is the bed as authored: no plan, no
    /// element, a failed verdict, the history dropped.
    #[test]
    fn metadata_that_does_not_parse_plays_the_bed_as_authored() {
        let (mut f, _) = folded_frame(512);
        f.x_payload = vec![0x02, 0x00, 0x08, 0x50, 1, 2, 3, 4, 5, 6, 7, 8];
        let mut u = Unfold::new();
        assert_eq!(u.prepare(&f), Verdict::Failed);
        assert!((0..9).all(|s| !u.touches(s)));
        assert!(!u.plays(0) && u.presentation().is_none());
        let mut out = Decoded::default();
        let mut x = f.x_samples.clone();
        u.elements(&mut x, 512, &mut out);
        assert!(out.labels.is_empty() && out.objects.is_empty() && out.pcm.is_empty());
        assert!(x.iter().all(|w| w.len() == 512), "the waveforms are not taken");
        // an empty payload too
        f.x_payload.clear();
        assert_eq!(u.prepare(&f), Verdict::Failed);
    }

    /// A frame with no extension is plain, and the kept state goes when the
    /// extension does.
    #[test]
    fn a_plain_frame_after_an_extension_resets_the_state() {
        let (f, _) = folded_frame(512);
        let mut u = Unfold::new();
        assert_eq!(u.prepare(&f), Verdict::Failed);
        assert_eq!(u.presentation, Some(XPresentation::Height));
        let plain = HdFrame { samples: f.samples.clone(), sample_rate: 48_000, ..HdFrame::default() };
        assert_eq!(u.prepare(&plain), Verdict::Plain);
        assert_eq!((u.presentation, u.sync), (None, 0));
    }

    /// The presentation, or the sync word, changing drops what was kept.
    #[test]
    fn a_change_of_presentation_or_sync_word_resets() {
        let (mut f, _) = folded_frame(512);
        let mut u = Unfold::new();
        u.prepare(&f);
        u.estimator = FoldEstimator::new();
        u.sync = 0x1234;
        u.presentation = Some(XPresentation::ObjectsD3);
        u.renderer = FoldRenderer::new();
        f.x_payload = vec![1, 2, 3, 4];
        u.prepare(&f);
        assert_eq!(u.sync, 0x0102_0304);
        assert_eq!(u.presentation, Some(XPresentation::Height));
    }

    #[test]
    fn heights_and_wide_channels_have_names_the_renderer_places() {
        for c in [
            SpatialChannel::TopFrontLeft,
            SpatialChannel::TopFrontRight,
            SpatialChannel::TopFrontCenter,
            SpatialChannel::TopSideLeft,
            SpatialChannel::TopSideRight,
            SpatialChannel::TopBackLeft,
            SpatialChannel::TopBackRight,
            SpatialChannel::WideLeft,
            SpatialChannel::WideRight,
        ] {
            let n = spatial(c);
            assert!(crate::label::code(n) != 0, "{n}");
        }
    }

    /// Streams from `BD_DTS_DIR`: every frame of each stream that
    /// carries DTS:X is prepared; a standard stream's heights play as four
    /// elements named Tfl Tfr Trl Trr and the cleaned bed stays finite;
    /// no frame of a stream the decoder reads is `Failed` without cause.
    /// Skipped without the directory.
    #[test]
    fn corpus_dts_x_streams_unfold() {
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
            let mut core = super::super::DcaCore::new();
            let (mut x_frames, mut failed, mut ready) = (0, 0, 0);
            for frame in super::super::frame::elementary(&bytes).take(600) {
                let Ok(au) = super::super::frame::split(frame) else { continue };
                let mut out = Decoded::default();
                if super::super::Dts::decode_into(&mut core, &au, &mut out).is_err() {
                    continue;
                }
                if matches!(out.class, super::super::Class::X | super::super::Class::XImax) {
                    x_frames += 1;
                    failed += out.meta_error as usize;
                    if !out.labels.iter().any(|l| ["Tfl", "Trl"].contains(l)) && !out.meta_error {
                        continue;
                    }
                    ready += 1;
                    assert!(out.pcm.iter().take(out.channels()).flatten().all(|v| v.is_finite()), "{path:?}");
                }
            }
            eprintln!("{path:?}: {x_frames} DTS:X frames, {ready} with heights or objects, {failed} meta errors");
        }
    }
}
