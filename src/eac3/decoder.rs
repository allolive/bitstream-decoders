// SPDX-License-Identifier: LGPL-3.0-or-later
//! Program frames to objects: the core decoded, its channels taken into the
//! QMF domain, JOC applied, every object synthesized back, the LFE (which JOC
//! bypasses) and the metadata delayed by the bank's 577 samples to stay with
//! them. A frame without JOC side information plays its core channels as
//! beds, through the same delay, so a stream can switch without a jump. AC-3
//! alone carries no JOC: its channels come out as decoded, undelayed. An AC-3
//! syncframe followed by E-AC-3 dependent substreams (a 7.1 stream with an
//! AC-3 core) is an E-AC-3 program frame, its JOC in the last dependent one.

use super::emdf;
use super::frame::ProgramFrame;
use super::joc::{Joc, MAX_OBJECTS, Sparse, Upmix};
use super::oamd;
use super::qmf::{Analysis, BANDS, DELAY, Plan, Synthesis};
use super::{Core, Unit};
use rustfft::num_complex::Complex32;
use std::collections::VecDeque;
use std::sync::Arc;
use truehd::structs::oamd::{ObjectAudioMetadataPayload, ObjectData};

/// The core channels JOC takes, in its order, for each downmix configuration
/// (TS 103 420 tables 47 and 53).
pub fn joc_inputs(dmx_config: u8) -> &'static [&'static str] {
    match dmx_config {
        0 | 3 => &["L", "R", "C", "Ls", "Rs"],
        1 => &["L", "R", "C", "Ls", "Rs", "Lb", "Rb"],
        _ => &["L", "R", "C", "Ls", "Rs", "Tfl", "Tfr"],
    }
}

/// A fixed delay of `DELAY` samples per channel, by name and which of that
/// name it is in the frame (libavcodec names the surround directs as the
/// sides): a ring per channel, made once.
#[derive(Default)]
struct Delay {
    lines: Vec<((&'static str, usize), VecDeque<f32>)>,
}

/// Most samples a program frame has.
const MAX_FRAME: usize = 1536;

impl Delay {
    fn line(&mut self, name: (&'static str, usize)) -> &mut VecDeque<f32> {
        if let Some(i) = self.lines.iter().position(|l| l.0 == name) {
            return &mut self.lines[i].1;
        }
        let mut l = VecDeque::with_capacity(DELAY + MAX_FRAME);
        l.extend(std::iter::repeat_n(0.0, DELAY));
        self.lines.push((name, l));
        &mut self.lines.last_mut().unwrap().1
    }

    /// Every line silent again, as a new one starts: its room kept.
    fn reset(&mut self) {
        for (_, l) in self.lines.iter_mut() {
            l.clear();
            l.extend(std::iter::repeat_n(0.0, DELAY));
        }
    }

    /// Pushes channel `c` of `names` in and writes as many delayed samples to `out`.
    fn run(&mut self, names: &[&'static str], c: usize, x: &[f32], out: &mut [f32]) {
        let nth = names[..c].iter().filter(|n| **n == names[c]).count();
        let l = self.line((names[c], nth));
        l.extend(x);
        for (o, v) in out.iter_mut().zip(l.drain(..x.len())) {
            *o = v;
        }
    }

    /// Runs `n` samples of silence through every line whose channel is not
    /// in `names`: what it held of an earlier frame goes out now, unheard.
    fn idle(&mut self, names: &[&'static str], n: usize) {
        for ((name, nth), l) in self.lines.iter_mut() {
            if names.iter().filter(|c| *c == name).count() <= *nth {
                l.extend(std::iter::repeat_n(0.0, n));
                l.drain(..n);
            }
        }
    }
}

/// Units kept for reuse.
const POOL: usize = 8;

pub struct Decoder<C: Core> {
    core: C,
    plan: Arc<Plan>,
    ana: Vec<Analysis>,
    syn: Vec<Synthesis>,
    upmix: Upmix,
    delay: Delay,
    /// The downmix configuration the analysis banks hold history for.
    config: Option<u8>,
    /// The channels of the last frame the core decoded (none since a reset).
    good_channels: Vec<&'static str>,
    /// Objects the last frame had.
    nobj: usize,
    /// Side information to hold when a frame has none (when `has_joc`).
    last_joc: Joc,
    has_joc: bool,
    /// Which OAMD elements are the LFE bed, from the last metadata.
    elements: Vec<bool>,
    x: Vec<Vec<Complex32>>,
    z: Vec<Vec<Complex32>>,
    /// The core's last frame, units that played, and scratch for delay lines no unit takes.
    core_pcm: super::CorePcm,
    pool: Vec<Unit>,
    sink: Vec<f32>,
    /// What the surrounds' QMF samples are multiplied by before JOC when the
    /// downmix carries a 90 degree phase shift (configurations 3 and 4).
    pub surround_rotation: Complex32,
    pub frames: u64,
    /// Frames the core decoder gave nothing for (silence in their place).
    pub core_errors: u64,
    pub joc_frames: u64,
    /// JOC frames whose side information was missing or unreadable (held).
    pub joc_held: u64,
    pub oamd_errors: u64,
    /// Object samples beyond full scale, before any conversion.
    pub over: u64,
    /// The last frame's rate, dialogue level, and whether it was AC-3 (and its acmod).
    last: Option<(u32, u8, Option<u8>)>,
    /// Frames lost on the way: silence in their place.
    pub lost: u64,
    /// Object metadata has come since the start or a reset; JOC frames
    /// decoded without it, and frames since the last JOC side information.
    oamd_seen: bool,
    waiting: usize,
    joc_missing: usize,
    /// The frame's object metadata, read (kept for its room).
    mds: Vec<(ObjectAudioMetadataPayload, u64)>,
    /// The objects' block lists of payloads played, read into again (`oamd::parse_reusing`).
    oamd_spare: Vec<ObjectData>,
    /// The frame's EMDF payloads, and side information read or held, kept
    /// for their room: nothing of a JOC frame is allocated per frame.
    emdf: emdf::Payloads,
    joc: Joc,
    /// Latest E-AC-3 `dynrng` (line) and `compr` (RF) DRC gains in dB.
    drc_line_db: f32,
    drc_rf_db: f32,
}

/// JOC frames played as objects without any metadata yet (128 ms) before
/// the core plays as beds: objects have no place to come from without it.
const OAMD_FRAMES: usize = 4;
/// Frames JOC side information is held when it stops coming (1 s), before
/// the core plays as beds.
const JOC_HOLD: usize = 32;

impl<C: Core> Decoder<C> {
    pub fn new(core: C) -> Self {
        let plan = Plan::new();
        Self {
            core,
            ana: (0..7).map(|_| Analysis::new(plan.clone())).collect(),
            syn: (0..MAX_OBJECTS).map(|_| Synthesis::new(plan.clone())).collect(),
            plan,
            upmix: Upmix::default(),
            delay: Delay::default(),
            config: None,
            good_channels: Vec::with_capacity(16),
            nobj: 0,
            last_joc: Joc::with_room(),
            has_joc: false,
            elements: Vec::with_capacity(2 * MAX_OBJECTS),
            x: vec![vec![Complex32::default(); 24 * BANDS]; 7],
            z: vec![vec![Complex32::default(); 24 * BANDS]; MAX_OBJECTS],
            core_pcm: super::CorePcm::default(),
            pool: Vec::with_capacity(POOL),
            sink: vec![0.0; MAX_FRAME],
            surround_rotation: Complex32::new(0.0, -1.0),
            frames: 0,
            core_errors: 0,
            joc_frames: 0,
            joc_held: 0,
            oamd_errors: 0,
            over: 0,
            last: None,
            lost: 0,
            oamd_seen: false,
            waiting: 0,
            joc_missing: 0,
            mds: Vec::with_capacity(4),
            oamd_spare: Vec::with_capacity(ObjectAudioMetadataPayload::SPARE_MOST),
            emdf: emdf::Payloads::default(),
            joc: Joc::with_room(),
            drc_line_db: 0.0,
            drc_rf_db: 0.0,
        }
    }

    /// After a gap: everything held belongs to audio that is gone.
    pub fn reset(&mut self) {
        self.core.reset();
        self.ana.iter_mut().for_each(Analysis::reset);
        self.syn.iter_mut().for_each(Synthesis::reset);
        self.upmix.reset();
        self.delay.reset();
        self.config = None;
        self.good_channels.clear();
        self.has_joc = false;
        self.elements.clear();
        self.last = None;
        self.drc_line_db = 0.0;
        self.drc_rf_db = 0.0;
        (self.oamd_seen, self.waiting, self.joc_missing) = (false, 0, 0);
    }

    /// Latest E-AC-3 bitstream DRC gain in dB (`0` = off, `1` = line, `2` = RF).
    pub fn drc_db(&self, mode: u8) -> f32 {
        match mode {
            1 => self.drc_line_db,
            2 => self.drc_rf_db,
            _ => 0.0,
        }
    }

    /// The sound it holds of the frames before is gone (back from a seek):
    /// the core's overlap, the banks' and the delay lines'
    /// history start from silence, their delays as they were, so what
    /// follows lands where it would have. What it knows of the stream (its
    /// channels, its side information, its metadata) stays.
    pub fn forget_sound(&mut self) {
        self.core.reset();
        self.ana.iter_mut().for_each(Analysis::reset);
        self.syn.iter_mut().for_each(Synthesis::reset);
        self.delay.reset();
    }

    /// Frames whose JOC sequence counter did not follow on.
    pub fn splices(&self) -> u64 {
        self.upmix.splices
    }

    pub fn plan(&self) -> &Arc<Plan> {
        &self.plan
    }

    /// Hands a unit back once it has played: its buffers make the next one.
    pub fn recycle(&mut self, u: Unit) {
        if self.pool.len() < POOL {
            self.pool.push(u);
        }
    }

    /// A unit of `elements` silent channels of `n` samples, from the pool when it can.
    fn unit(&mut self, elements: usize, n: usize, objects: bool) -> Unit {
        let mut u = self.pool.pop().unwrap_or_default();
        u.pcm.resize_with(elements, Vec::new);
        for p in u.pcm.iter_mut() {
            p.clear();
            p.resize(n, 0.0);
        }
        u.labels.clear();
        for p in u.oamd.drain(..) {
            p.give_back(&mut self.oamd_spare);
        }
        (u.samples, u.rate, u.objects, u.dialnorm, u.lost, u.tail, u.core_lfe, u.splice) = (n, crate::pcm::RATE, objects, 0, false, 0, None, false);
        u
    }

    pub fn decode(&mut self, f: &ProgramFrame) -> Unit {
        self.frames += 1;
        let n = f.samples();
        let h = f.independent();
        let (rate, dialnorm) = (h.sample_rate, h.dialnorm);
        self.drc_line_db = h.dynrng.map_or(0.0, super::frame::Header::dynrng_gain_db);
        // ETSI TS 102 366 §7.7.1.2: RF mode uses `compr` when present, else falls back to `dynrng`.
        self.drc_rf_db = h.compr.map_or(self.drc_line_db, super::frame::Header::compr_gain_db);
        // AC-3 alone; an AC-3 syncframe with dependent substreams after it is
        // independent substream 0 of an E-AC-3 bit stream (TS 102 366
        // E.1.3.1.2), and the last of them carries the stream's JOC (TS 103 420 8.2)
        let ac3 = (h.ac3() && f.parts.len() == 1).then_some(h.acmod);
        if !self.decode_core(f, n) {
            // nothing of a frame whose core failed is trusted, its side
            // information neither, its header's rate neither (a corrupt
            // fscod): as a frame lost, the stream's time at the last good
            // frame's rate (the header's before any)
            let (rate, dialnorm, ac3) = self.last.unwrap_or((rate, dialnorm, ac3));
            let mut unit = self.silent(n, ac3);
            (unit.rate, unit.dialnorm) = (rate, dialnorm);
            self.last = Some((rate, dialnorm, ac3));
            return unit;
        }
        let core = std::mem::take(&mut self.core_pcm);
        let mut unit = match ac3 {
            Some(acmod) => self.ac3(&core, n, acmod),
            None => self.eac3(f, &core, n),
        };
        self.core_pcm = core;
        (unit.rate, unit.dialnorm) = (rate, dialnorm);
        self.last = Some((rate, dialnorm, ac3));
        unit
    }

    /// `n` samples of silence where a frame was lost on the way (one that
    /// could not be read): as the last frame would have gone on, its
    /// channels silent, its objects' banks and delay lines run through the
    /// silence so what they held comes out first. None before any frame.
    pub fn lost(&mut self, n: usize) -> Option<Unit> {
        let (rate, dialnorm, ac3) = self.last?;
        self.lost += 1;
        let mut unit = self.silent(n, ac3);
        (unit.rate, unit.dialnorm) = (rate, dialnorm);
        Some(unit)
    }

    /// `n` samples of silence in place of a frame, the last side
    /// information held (`lost`).
    fn silent(&mut self, n: usize, ac3: Option<u8>) -> Unit {
        let mut core = std::mem::take(&mut self.core_pcm);
        for p in core.pcm.iter_mut() {
            p.clear();
            p.resize(n, 0.0);
        }
        let mut j = std::mem::take(&mut self.joc);
        let held = self.has_joc && {
            j.clone_from(&self.last_joc);
            hold(&mut j);
            true
        };
        let inputs = joc_inputs(j.dmx_config);
        let mut md = std::mem::take(&mut self.mds);
        for (p, _) in md.drain(..) {
            p.give_back(&mut self.oamd_spare);
        }
        let mut unit = match ac3 {
            Some(acmod) => self.ac3(&core, n, acmod),
            None if held && inputs.iter().all(|c| core.channels.contains(c)) && n.is_multiple_of(BANDS) => self.objects(&j, inputs, &core, n, &mut md),
            _ => self.beds(&core, n),
        };
        self.mds = md;
        self.joc = j;
        self.core_pcm = core;
        unit.lost = true;
        unit.tail = if ac3.is_some() { 0 } else { DELAY.min(n) };
        unit
    }

    /// An AC-3 frame's channels as they are.
    fn ac3(&mut self, core: &super::CorePcm, n: usize, acmod: u8) -> Unit {
        let mut u = self.unit(core.pcm.len(), n, false);
        for (o, p) in u.pcm.iter_mut().zip(&core.pcm) {
            o.copy_from_slice(&p[..n]);
        }
        u.labels.extend_from_slice(&core.channels);
        if acmod == 0 {
            // dual mono: two programs (two languages, often), not a stereo pair;
            // the first plays from the centre, the second not at all
            for c in u.labels.iter_mut() {
                *c = if *c == "L" { "C" } else { "?" };
            }
        }
        u
    }

    fn eac3(&mut self, f: &ProgramFrame, core: &super::CorePcm, n: usize) -> Unit {
        let found = emdf::find_into(f.carrier().1, &mut self.emdf);
        let mut j = std::mem::take(&mut self.joc);
        let read = found && self.emdf.iter().find(|p| p.id == emdf::JOC).is_some_and(|p| j.read(&p.bytes, Sparse::Zero).is_ok());
        // every object metadata payload of the frame, each at its own offset
        let mut parsed = std::mem::take(&mut self.mds);
        for (p, _) in parsed.drain(..) {
            p.give_back(&mut self.oamd_spare);
        }
        for p in self.emdf.iter().filter(|p| p.id == emdf::OAMD) {
            match oamd::parse_reusing(&p.bytes, &mut self.oamd_spare) {
                Some(o) => parsed.push((o, p.sample_offset.unwrap_or(0) as u64)),
                None => self.oamd_errors += 1,
            }
        }
        // an object stream keeps decoding objects through a frame without side information
        let expects_joc = f.carrier().0.extension_a.is_some() || self.has_joc;
        let have = if read {
            self.joc_missing = 0;
            true
        } else if expects_joc && self.joc_missing < JOC_HOLD {
            self.joc_missing += 1;
            self.joc_held += self.has_joc as u64;
            self.has_joc && {
                j.clone_from(&self.last_joc);
                hold(&mut j);
                true
            }
        } else {
            false
        };
        // a payload without an object element (trims only) places nothing
        self.oamd_seen |= parsed.iter().any(|(o, _)| o.object_element.is_some());
        // objects without any metadata have no place: after a while the core
        // plays as beds, until metadata comes
        let placed = self.oamd_seen || self.waiting < OAMD_FRAMES;
        let inputs = joc_inputs(j.dmx_config);
        let have_all = inputs.iter().all(|c| core.channels.contains(c));
        let unit = if have && have_all && n.is_multiple_of(BANDS) && placed {
            self.waiting += !self.oamd_seen as usize;
            self.joc_frames += 1;
            let unit = self.objects(&j, inputs, core, n, &mut parsed);
            self.keep_joc(&mut j);
            unit
        } else if have && !placed {
            // still JOC: objects as soon as their metadata comes
            self.keep_joc(&mut j);
            self.beds(core, n)
        } else {
            self.has_joc = false;
            self.beds(core, n)
        };
        self.joc = j;
        // what no unit took (beds played): its lists to the next read
        for (p, _) in parsed.drain(..) {
            p.give_back(&mut self.oamd_spare);
        }
        self.mds = parsed;
        unit
    }

    /// `j` is the side information to hold from now: swapped in, the old
    /// one's room left in `j`.
    fn keep_joc(&mut self, j: &mut Joc) {
        std::mem::swap(&mut self.last_joc, j);
        self.has_joc = true;
    }

    /// The core's channels into `core_pcm` (non-finite samples as silence),
    /// or false and silence in their place when it cannot decode them.
    fn decode_core(&mut self, f: &ProgramFrame, n: usize) -> bool {
        let c = &mut self.core_pcm;
        if self.core.decode_into(f, c) && c.pcm.len() == c.channels.len() && c.pcm.iter().all(|p| p.len() == n) {
            // a core's samples are not trusted: anything not finite is silence
            for v in c.pcm.iter_mut().flatten() {
                if !v.is_finite() {
                    *v = 0.0;
                }
            }
            self.good_channels.clone_from(&c.channels);
            return true;
        }
        self.core_errors += 1;
        // in the buffers it has (the audio thread allocates nothing here): the
        // last good frame's channels (a dependent substream's with them), or
        // the independent substream's own
        if self.good_channels.is_empty() {
            super::frame::channels_into(f.independent().acmod, f.independent().lfeon, &mut c.channels);
        } else {
            c.channels.clone_from(&self.good_channels);
        }
        c.pcm.resize_with(c.channels.len(), Vec::new);
        for p in c.pcm.iter_mut() {
            p.clear();
            p.resize(n, 0.0);
        }
        false
    }

    fn objects(
        &mut self,
        j: &Joc,
        inputs: &[&'static str],
        core: &super::CorePcm,
        n: usize,
        md: &mut Vec<(ObjectAudioMetadataPayload, u64)>,
    ) -> Unit {
        if self.config != Some(j.dmx_config) {
            // other channels in the banks, or objects back after beds: no history carries over
            self.ana.iter_mut().for_each(Analysis::reset);
            self.syn.iter_mut().for_each(Synthesis::reset);
            self.config = Some(j.dmx_config);
        }
        let slots = n / BANDS;
        for (ch, name) in inputs.iter().enumerate() {
            let pcm = &core.pcm[core.channels.iter().position(|c| c == name).unwrap()];
            for ts in 0..slots {
                let (x, a) = (&mut self.x[ch], &mut self.ana[ch]);
                if x.len() < slots * BANDS {
                    x.resize(slots * BANDS, Complex32::default());
                }
                a.process(&pcm[ts * BANDS..(ts + 1) * BANDS], &mut x[ts * BANDS..(ts + 1) * BANDS]);
            }
            if matches!(j.dmx_config, 3 | 4) && matches!(*name, "Ls" | "Rs") {
                let r = self.surround_rotation;
                self.x[ch][..slots * BANDS].iter_mut().for_each(|v| *v *= r);
            }
        }
        let nobj = j.objects.len();
        // objects gone this frame: one that comes back has no tail and no old matrix
        if nobj < self.nobj {
            self.syn[nobj..self.nobj].iter_mut().for_each(Synthesis::reset);
            self.upmix.forget(nobj);
        }
        self.nobj = nobj;
        for z in self.z.iter_mut() {
            if z.len() < slots * BANDS {
                z.resize(slots * BANDS, Complex32::default());
            }
        }
        let splices = self.upmix.splices;
        self.upmix.apply(j, &self.x, slots, &mut self.z);
        let splice = self.upmix.splices != splices;
        if let Some((p, _)) = md.first() {
            oamd::lfe_elements_into(p, 2 * MAX_OBJECTS, &mut self.elements);
        }
        // element order is the metadata's: beds first, the LFE bed from the core;
        // an element the side information has no object for stays silent
        let core_lfe = core.channels.iter().position(|c| *c == "LFE");
        let mut labels = [""; 4 * MAX_OBJECTS];
        let mut element_of = [0usize; MAX_OBJECTS];
        let (mut e, mut k, mut lfe) = (0, 0, None);
        for is_lfe in self.elements.iter().take(2 * MAX_OBJECTS) {
            if *is_lfe {
                lfe = lfe.or(Some(e));
                labels[e] = "LFE";
            } else {
                if k < nobj {
                    element_of[k] = e;
                }
                k += 1;
                labels[e] = "Obj";
            }
            e += 1;
        }
        for o in element_of.iter_mut().take(nobj).skip(k) {
            *o = e;
            labels[e] = "Obj";
            e += 1;
        }
        // metadata without an LFE bed: the core's LFE plays all the same
        let mut added = None;
        if lfe.is_none() && core_lfe.is_some() {
            (lfe, added) = (Some(e), Some(e));
            labels[e] = "LFE";
            e += 1;
        }
        let mut unit = self.unit(e, n, true);
        (unit.core_lfe, unit.splice) = (added, splice);
        unit.labels.extend_from_slice(&labels[..e]);
        for (o, &el) in element_of.iter().enumerate().take(nobj) {
            let out = &mut unit.pcm[el];
            for ts in 0..slots {
                self.syn[o].process(&self.z[o][ts * BANDS..(ts + 1) * BANDS], &mut out[ts * BANDS..(ts + 1) * BANDS]);
            }
            self.over += out.iter().filter(|s| s.abs() > 1.0).count() as u64;
        }
        // every core channel's delay line keeps running: a switch to beds is seamless
        for (c, name) in core.channels.iter().enumerate() {
            let out = match lfe {
                Some(el) if *name == "LFE" => &mut unit.pcm[el][..],
                _ => &mut self.sink[..n],
            };
            self.delay.run(&core.channels, c, &core.pcm[c], out);
        }
        self.delay.idle(&core.channels, n);
        for (mut p, off) in md.drain(..) {
            p.evo_sample_offset += DELAY as u64 + off;
            unit.oamd.push(p);
        }
        unit
    }

    fn beds(&mut self, core: &super::CorePcm, n: usize) -> Unit {
        // the analysis banks stop here: objects that come back start them afresh
        self.config = None;
        let mut unit = self.unit(core.channels.len(), n, false);
        for (c, (p, out)) in core.pcm.iter().zip(unit.pcm.iter_mut()).enumerate() {
            self.delay.run(&core.channels, c, p, out);
        }
        self.delay.idle(&core.channels, n);
        unit.labels.extend_from_slice(&core.channels);
        unit
    }
}

/// Side information that holds the previous matrix through a frame without
/// any: `j`, a copy of the last, made to.
fn hold(j: &mut Joc) {
    for o in j.objects.iter_mut().filter(|o| o.present) {
        o.mtx[0] = o.mtx[o.dpoints - 1];
        o.dpoints = 1;
        o.steep = true;
        o.offset_ts = [0, 0];
    }
    j.seq_count = if j.seq_count >= 1023 { 1 } else { j.seq_count + 1 };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eac3::CorePcm;
    use crate::eac3::joc::{MAX_CHANNELS, Object};

    struct Nothing;
    impl Core for Nothing {
        fn decode(&mut self, _: &ProgramFrame) -> Option<CorePcm> {
            None
        }
        fn reset(&mut self) {}
    }

    const N: usize = 1536;

    /// 5.1 core: noise on the five, a tone on the LFE.
    fn core(seed: u32) -> CorePcm {
        let mut s = seed;
        let mut noise = || {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            (s >> 8) as f32 / (1 << 24) as f32 - 0.5
        };
        let mut pcm: Vec<Vec<f32>> = (0..5).map(|_| (0..N).map(|_| noise()).collect()).collect();
        pcm.push((0..N).map(|i| (i as f32 * 0.01).sin()).collect());
        CorePcm { channels: vec!["L", "R", "C", "Ls", "Rs", "LFE"], pcm }
    }

    /// One object: half of L and half of C, the same in every band.
    fn joc(seq: u16) -> Joc {
        let mut m = [[0f32; 23]; MAX_CHANNELS];
        m[0] = [0.5; 23];
        m[2] = [0.5; 23];
        let o = Object { present: true, bands: 1, dpoints: 1, mtx: [m; 2], ..Default::default() };
        Joc { dmx_config: 0, channels: 5, objects: vec![o], seq_count: seq, ..Default::default() }
    }

    fn inputs() -> &'static [&'static str] {
        joc_inputs(0)
    }

    #[test]
    fn the_core_lfe_plays_when_the_metadata_has_no_lfe_bed() {
        let mut d = Decoder::new(Nothing);
        d.objects(&joc(1), inputs(), &core(1), N, &mut Vec::new());
        let u = d.objects(&joc(2), inputs(), &core(2), N, &mut Vec::new());
        let lfe = u.labels.iter().position(|l| &l[..] == "LFE").expect("no LFE element");
        assert!(u.pcm[lfe][DELAY..].iter().any(|v| *v != 0.0));
        assert_eq!(u.core_lfe, Some(lfe), "the renderer is told it is the LFE");
    }

    /// Channels of the same name (libavcodec names SURROUND_DIRECT Ls and Rs,
    /// beside the sides) each keep their own delay line: delayed, not mixed.
    #[test]
    fn channels_of_one_name_keep_their_own_delay_lines() {
        let names = vec!["L", "R", "C", "LFE", "Ls", "Rs", "Ls", "Rs"];
        let frame = |k: usize| CorePcm { channels: names.clone(), pcm: (0..names.len()).map(|c| (0..N).map(|i| ((k * N + i) as f32 * 0.001 * (c + 1) as f32).sin()).collect()).collect() };
        let mut d = Decoder::new(Nothing);
        let units: Vec<Unit> = (0..3).map(|k| d.beds(&frame(k), N)).collect();
        let input: Vec<Vec<f32>> = (0..names.len()).map(|c| (0..3).flat_map(|k| frame(k).pcm[c].clone()).collect()).collect();
        for c in 0..names.len() {
            let out: Vec<f32> = units.iter().flat_map(|u| u.pcm[c].clone()).collect();
            assert!(out[DELAY..].iter().zip(&input[c]).all(|(a, b)| a == b), "{} ({c}) is not its own input delayed", names[c]);
        }
    }

    /// 5.1 between two 7.1 sections (a title change while paused, the
    /// decoder kept): the backs' delay lines run on through the 5.1 frames,
    /// so the 7.1 that follows does not open with the end of the first one.
    #[test]
    fn a_line_its_channel_is_missing_from_runs_on_silent() {
        let seven = vec!["L", "R", "C", "LFE", "Ls", "Rs", "Lb", "Rb"];
        let frame = |names: &[&'static str], v: f32| CorePcm { channels: names.to_vec(), pcm: vec![vec![v; N]; names.len()] };
        let mut d = Decoder::new(Nothing);
        d.beds(&frame(&seven, 0.5), N);
        d.beds(&frame(&seven[..6], 0.0), N);
        let back = d.beds(&frame(&seven, 0.0), N);
        let lb = back.labels.iter().position(|l| *l == "Lb").unwrap();
        let stale = back.pcm[lb].iter().filter(|v| **v != 0.0).count();
        assert_eq!(stale, 0, "Lb opens with {stale} samples of the first 7.1");
    }

    /// An object that goes (fewer objects for a while) and comes back starts
    /// afresh: not with its old synthesis tail, nor interpolating from its old matrix.
    #[test]
    fn an_object_that_comes_back_starts_afresh() {
        let two = |seq: u16| {
            let mut j = joc(seq);
            let mut o = j.objects[0].clone();
            let mut m = [[0f32; 23]; MAX_CHANNELS];
            m[1] = [0.5; 23];
            o.mtx = [m; 2];
            j.objects.push(o);
            j
        };
        let mut a = Decoder::new(Nothing);
        a.objects(&two(1), inputs(), &core(1), N, &mut Vec::new());
        a.objects(&joc(2), inputs(), &core(2), N, &mut Vec::new());
        let back = a.objects(&two(3), inputs(), &core(3), N, &mut Vec::new());
        let mut b = Decoder::new(Nothing);
        b.objects(&joc(1), inputs(), &core(1), N, &mut Vec::new());
        b.objects(&joc(2), inputs(), &core(2), N, &mut Vec::new());
        let fresh = b.objects(&two(3), inputs(), &core(3), N, &mut Vec::new());
        assert_eq!(back.pcm[1], fresh.pcm[1]);
    }

    /// Objects that resume after beds start from silence, not from the analysis
    /// and synthesis history of the objects before.
    #[test]
    fn objects_after_beds_start_the_banks_afresh() {
        let mut d = Decoder::new(Nothing);
        d.objects(&joc(1), inputs(), &core(1), N, &mut Vec::new());
        d.beds(&core(2), N);
        let after = d.objects(&joc(9), inputs(), &core(3), N, &mut Vec::new());
        let mut fresh = Decoder::new(Nothing);
        let want = fresh.objects(&joc(9), inputs(), &core(3), N, &mut Vec::new());
        let obj = |u: &Unit| u.pcm[u.labels.iter().position(|l| &l[..] != "LFE").unwrap()].clone();
        assert_eq!(obj(&after), obj(&want));
    }

    /// A 5.1 core that cannot decode the frames in `fails` (by count).
    struct Failing {
        fails: &'static [usize],
        k: usize,
    }

    impl Core for Failing {
        fn decode(&mut self, _: &ProgramFrame) -> Option<CorePcm> {
            self.k += 1;
            (!self.fails.contains(&(self.k - 1))).then(|| core(self.k as u32))
        }
        fn reset(&mut self) {}
    }

    /// A 7.1 core (a dependent substream's backs) that cannot decode one frame:
    /// that frame is silence in the 7.1's channels, not a 5.1 without the backs.
    #[test]
    fn a_failed_frame_keeps_the_channels_of_the_last_good_one() {
        struct Seven(usize);
        impl Core for Seven {
            fn decode(&mut self, _: &ProgramFrame) -> Option<CorePcm> {
                self.0 += 1;
                let mut c = core(self.0 as u32);
                c.channels.extend(["Lb", "Rb"]);
                c.pcm.extend([vec![0.1; N], vec![0.1; N]]);
                (self.0 != 2).then_some(c)
            }
            fn reset(&mut self) {}
        }
        let a = joc_frame(&[]);
        let mut d = Decoder::new(Seven(0));
        assert!(d.decode_core(&a, N));
        assert!(!d.decode_core(&a, N));
        assert_eq!(d.core_pcm.channels, ["L", "R", "C", "Ls", "Rs", "LFE", "Lb", "Rb"]);
        assert!(d.core_pcm.pcm.iter().all(|p| p.len() == N && p.iter().all(|v| *v == 0.0)));
    }

    /// A first frame the core cannot decode is silence in the channels its
    /// header says (no good frame before it to take them from).
    #[test]
    fn a_failed_first_frame_is_silence_in_its_headers_channels() {
        let mut d = Decoder::new(Failing { fails: &[0], k: 0 });
        assert!(!d.decode_core(&joc_frame(&[]), N));
        assert_eq!(d.core_errors, 1);
        assert_eq!(d.core_pcm.channels, ["L", "C", "R", "Ls", "Rs", "LFE"]);
        assert!(d.core_pcm.pcm.iter().all(|p| p.len() == N && p.iter().all(|v| *v == 0.0)));
    }

    /// Object metadata that cannot be read is counted, and nothing else of the frame lost.
    #[test]
    fn unreadable_object_metadata_is_counted() {
        assert!(oamd::parse(&[]).is_none());
        let mut d = Decoder::new(Failing { fails: &[], k: 0 });
        let u = d.decode(&joc_frame_with(&[(emdf::OAMD, &[])]));
        assert_eq!((d.oamd_errors, d.core_errors), (1, 0));
        assert!(u.oamd.is_empty() && u.samples == N && !u.lost);
    }

    /// JOC's inputs by its downmix configuration (TS 103 420 tables 47 and 53).
    #[test]
    fn joc_takes_the_core_channels_its_downmix_names() {
        assert_eq!(joc_inputs(0), joc_inputs(3));
        assert_eq!(joc_inputs(0), ["L", "R", "C", "Ls", "Rs"]);
        assert_eq!(joc_inputs(1), ["L", "R", "C", "Ls", "Rs", "Lb", "Rb"]);
        assert_eq!(joc_inputs(2), ["L", "R", "C", "Ls", "Rs", "Tfl", "Tfr"]);
        assert_eq!(joc_inputs(4), joc_inputs(2));
    }

    /// An E-AC-3 5.1 frame at 48 kHz, six blocks, carrying `joc` side information.
    fn joc_frame(joc: &[u8]) -> ProgramFrame {
        joc_frame_with(&[(emdf::JOC, joc)])
    }

    /// The same carrying `payloads` (EMDF id, bytes).
    fn joc_frame_with(payloads: &[(u32, &[u8])]) -> ProgramFrame {
        let at: Vec<(u32, &[u8], Option<u32>)> = payloads.iter().map(|(id, b)| (*id, *b, None)).collect();
        joc_frame_at(&at)
    }

    use super::super::testing::{ac3_core_frame_at, joc_frame_at};

    /// An AC-3 core with an E-AC-3 dependent substream after it is an E-AC-3
    /// stream (TS 102 366 E.1.3.1.2): the JOC its dependent carries (TS 103
    /// 420 8.2) decodes to objects, and without it its channels play as beds
    /// through the same delay; an AC-3 syncframe alone plays undelayed.
    #[test]
    fn an_ac3_core_with_a_dependent_substream_carries_joc() {
        use crate::eac3::joc::tests::sparse;
        let j = sparse(2, 10);
        let joc = ac3_core_frame_at(&[(emdf::JOC, &j, None)], true);
        assert!(joc.independent().ac3() && joc.parts.len() == 2 && joc.carrier().0.dependent());
        let mut d = Decoder::new(Failing { fails: &[], k: 0 });
        let u = d.decode(&joc);
        assert!(u.objects && d.joc_frames == 1, "{:?}", u.labels);
        let mut d = Decoder::new(Failing { fails: &[], k: 0 });
        let beds = d.decode(&ac3_core_frame_at(&[], false));
        assert!(!beds.objects && d.joc_frames == 0);
        let c = beds.labels.iter().position(|l| *l == "C").unwrap();
        assert!(beds.pcm[c][..DELAY].iter().all(|v| *v == 0.0) && beds.pcm[c][DELAY..].iter().any(|v| *v != 0.0), "beds delayed");
        let mut alone = joc.clone();
        alone.bytes.truncate(alone.parts[0].1.end);
        alone.parts.truncate(1);
        let mut d = Decoder::new(Failing { fails: &[], k: 0 });
        let u = d.decode(&alone);
        let c = u.labels.iter().position(|l| *l == "C").unwrap();
        assert!(!u.objects && u.pcm[c][..DELAY].iter().any(|v| *v != 0.0), "AC-3 alone undelayed");
    }

    /// A frame whose core fails is played as a frame lost: its side
    /// information is not applied (a CRC-failed frame's JOC matrix is as
    /// wrong as its audio), the last good one is held.
    #[test]
    fn a_frame_whose_core_fails_holds_the_side_information_before_it() {
        use crate::eac3::joc::tests::sparse;
        let (a, b) = (joc_frame(&sparse(2, 10)), joc_frame(&sparse(0, 20)));
        let mut d = Decoder::new(Failing { fails: &[2], k: 0 });
        d.decode(&a);
        d.decode(&a);
        let held = d.last_joc.objects[0].mtx;
        let u = d.decode(&b);
        assert_eq!(d.core_errors, 1);
        assert_eq!(d.last_joc.objects[0].mtx, held, "the failed frame's matrix applied");
        assert!(u.lost && u.objects, "lost {} objects {}", u.lost, u.objects);
        let u = d.decode(&b);
        assert!(!u.lost);
        assert_ne!(d.last_joc.objects[0].mtx, held, "the next frame's own");
    }

    /// An object stream whose metadata never comes (or never reads): its
    /// objects would stay silent for good; after `OAMD_FRAMES` its core
    /// plays as beds, the objects again once metadata comes.
    #[test]
    fn objects_without_metadata_fall_back_to_the_core() {
        use crate::eac3::joc::tests::sparse;
        let a = joc_frame(&sparse(2, 10));
        let mut d = Decoder::new(Failing { fails: &[], k: 0 });
        let kinds: Vec<bool> = (0..2 * OAMD_FRAMES).map(|_| d.decode(&a).objects).collect();
        assert!(kinds[..OAMD_FRAMES].iter().all(|o| *o), "{kinds:?}");
        assert!(kinds[OAMD_FRAMES..].iter().all(|o| !*o), "{kinds:?}");
        let u = d.decode(&a);
        assert!(u.labels.contains(&"C") && u.labels.contains(&"LFE"), "{:?}", u.labels);
    }

    /// A frame whose JOC sequence does not follow the last one's (TS 103 420
    /// clause 6.3.3.3) says so in its unit; one that follows does not.
    #[test]
    fn a_frame_out_of_its_sequence_is_a_splice() {
        use crate::eac3::joc::tests::sparse_at;
        let mut d = Decoder::new(Failing { fails: &[], k: 0 });
        d.oamd_seen = true;
        let splices: Vec<bool> = [5, 6, 7, 40, 41].iter().map(|s| d.decode(&joc_frame(&sparse_at(2, 10, *s))).splice).collect();
        assert_eq!(splices, [false, false, false, true, false]);
    }

    /// Object metadata without an object element (trims only, here no
    /// element at all) places nothing: the objects still have no place, and
    /// the core plays as beds after `OAMD_FRAMES` as without metadata.
    #[test]
    fn a_payload_without_objects_is_not_their_metadata() {
        use crate::eac3::joc::tests::sparse;
        // version 0, one object, dynamic only without LFE, no element
        let none = [0x01u8, 0x00];
        let md = oamd::parse(&none).expect("it reads");
        assert!(md.object_element.is_none());
        let j = sparse(2, 10);
        let a = joc_frame_with(&[(emdf::JOC, &j), (emdf::OAMD, &none)]);
        let mut d = Decoder::new(Failing { fails: &[], k: 0 });
        let kinds: Vec<bool> = (0..2 * OAMD_FRAMES).map(|_| d.decode(&a).objects).collect();
        assert!(kinds[OAMD_FRAMES..].iter().all(|o| !*o), "{kinds:?}");
    }

    /// JOC side information that stops coming is held a while, then the
    /// stream plays its core as beds.
    #[test]
    fn joc_that_stops_coming_gives_way_to_the_core() {
        use crate::eac3::joc::tests::sparse;
        let (a, none) = (joc_frame(&sparse(2, 10)), joc_frame(&[]));
        let mut d = Decoder::new(Failing { fails: &[], k: 0 });
        d.oamd_seen = true;
        assert!(d.decode(&a).objects);
        let kinds: Vec<bool> = (0..2 * JOC_HOLD).map(|_| d.decode(&none).objects).collect();
        assert!(kinds[..JOC_HOLD].iter().all(|o| *o), "{kinds:?}");
        assert!(kinds[JOC_HOLD..].iter().all(|o| !*o), "{kinds:?}");
    }

    /// JOC frames, one without its side information (held), and one whose
    /// EMDF payloads come in two containers: once warm, decoding them, and
    /// handing their units back, allocates nothing.
    #[test]
    fn a_joc_stream_with_a_held_frame_decodes_without_allocating() {
        use crate::eac3::joc::tests::sparse_at;
        let frames: Vec<ProgramFrame> = (1..=40u64)
            .map(|k| match k % 8 {
                3 => joc_frame(&[]),
                5 => joc_frame_with(&[(emdf::JOC, &sparse_at(2, 10, k)), (99, &[1, 2, 3])]),
                _ => joc_frame(&sparse_at(2, 10 + k as u32 % 3, k)),
            })
            .collect();
        /// The 5.1 core of `core`, written into the buffers it is given.
        struct Reusing(u32);
        impl Core for Reusing {
            fn decode(&mut self, _: &ProgramFrame) -> Option<CorePcm> {
                None
            }
            fn decode_into(&mut self, _: &ProgramFrame, out: &mut CorePcm) -> bool {
                self.0 += 1;
                out.channels.clear();
                out.channels.extend_from_slice(&["L", "R", "C", "Ls", "Rs", "LFE"]);
                out.pcm.resize_with(6, Vec::new);
                for (c, p) in out.pcm.iter_mut().enumerate() {
                    p.clear();
                    p.extend((0..N).map(|i| ((i as u32 * 7919 + self.0 * 31 + c as u32) % 1000) as f32 / 2000.0 - 0.25));
                }
                true
            }
            fn reset(&mut self) {}
        }
        let mut d = Decoder::new(Reusing(0));
        d.oamd_seen = true;
        for f in &frames[..16] {
            let u = d.decode(f);
            d.recycle(u);
        }
        let n = crate::alloc_count::count(|| {
            for f in &frames[16..] {
                let u = d.decode(f);
                d.recycle(u);
            }
        });
        assert!(d.joc_held > 0);
        assert_eq!(n, 0);
    }

    use super::super::testing::oamd_payloads;

    /// An object stream with its metadata, a payload a frame, its units
    /// handed back: once warm, what decoding allocates is what reading
    /// each payload into the block lists of those before allocates, the
    /// payload's other Vecs (`read_reusing`), nothing more: no block list
    /// made and dropped a frame.
    #[test]
    fn object_metadata_is_read_into_the_lists_of_the_payloads_before() {
        use crate::eac3::joc::tests::sparse_at;
        use truehd::structs::oamd::ObjectAudioMetadataPayload as Oamd;
        let md = oamd_payloads();
        let frames: Vec<ProgramFrame> = (1..=80u64)
            .map(|k| joc_frame_at(&[(emdf::JOC, &sparse_at(2, 10, k), None), (emdf::OAMD, &md[k as usize % md.len()], Some(0))]))
            .collect();
        /// A 5.1 core written into the buffers it is given (a core that allocates would count).
        struct Reusing(CorePcm);
        impl Core for Reusing {
            fn decode(&mut self, _: &ProgramFrame) -> Option<CorePcm> {
                None
            }
            fn decode_into(&mut self, _: &ProgramFrame, out: &mut CorePcm) -> bool {
                let c = &self.0;
                out.channels.clone_from(&c.channels);
                out.pcm.resize_with(c.pcm.len(), Vec::new);
                for (o, p) in out.pcm.iter_mut().zip(&c.pcm) {
                    o.clone_from(p);
                }
                true
            }
            fn reset(&mut self) {}
        }
        let mut d = Decoder::new(Reusing(core(3)));
        for f in &frames[..40] {
            let u = d.decode(f);
            d.recycle(u);
        }
        let n = crate::alloc_count::count(|| {
            for f in &frames[40..] {
                let u = d.decode(f);
                d.recycle(u);
            }
        });
        // the same payloads read alone, into a pool as warm, each given back
        let mut spare = Vec::new();
        for k in 1..=40u64 {
            Oamd::read_reusing(&md[k as usize % md.len()], &mut spare).unwrap().give_back(&mut spare);
        }
        let reading = crate::alloc_count::count(|| {
            for k in 41..=80u64 {
                Oamd::read_reusing(&md[k as usize % md.len()], &mut spare).unwrap().give_back(&mut spare);
            }
        });
        let lists: usize = (41..=80u64).map(|k| Oamd::read(&md[k as usize % md.len()]).unwrap().object_element.map_or(0, |e| e.object_data.len())).sum();
        assert!(lists > 0, "no object lists in the payloads");
        assert!(n <= reading, "{n} allocations and frees decoding, {reading} reading the payloads alone ({lists} block lists in them)");
    }

    /// A frame may carry more than one object metadata payload (EMDF
    /// containers hold several), each at its own sample offset: every one
    /// is scheduled, at its own offset (behind the QMF bank's delay), in order.
    #[test]
    fn every_object_metadata_payload_of_a_frame_is_scheduled() {
        use crate::eac3::joc::tests::sparse;
        let md = oamd_payloads();
        assert!(md.len() >= 2 && oamd::parse(&md[0]).is_some(), "{} payloads", md.len());
        let base: Vec<u64> = md[..2].iter().map(|m| oamd::parse(m).unwrap().evo_sample_offset).collect();
        let j = sparse(2, 10);
        let f = joc_frame_at(&[(emdf::JOC, &j, None), (emdf::OAMD, &md[0], Some(0)), (emdf::OAMD, &md[1], Some(768))]);
        let mut d = Decoder::new(Failing { fails: &[], k: 0 });
        let u = d.decode(&f);
        assert!(u.objects);
        let at: Vec<u64> = u.oamd.iter().zip(&base).map(|(o, b)| o.evo_sample_offset - b).collect();
        assert_eq!(at, [DELAY as u64, DELAY as u64 + 768]);
    }

}
