// SPDX-License-Identifier: LGPL-3.0-or-later
//! The check that needs no reference decoder: JOC objects are an upmix of the
//! core, so panned back to 5.0 from their own OAMD positions they must give
//! the core channels again. The downmix rule is not in TS 103 420, so a plain
//! one stands in for it: pairwise sine/cosine panning between the front row
//! (L, C, R at y' = 1) and the surround row (Ls, Rs at the sides, everything
//! behind them included), height ignored, and one gain fitted per channel
//! (Dolby's 5.1 downmix pads the surrounds); beds at their speakers. Where the
//! downmix carries the 90 degree shift, it is applied again to the surround
//! sums through the QMF bank before comparing, and the core is delayed to match.

use super::qmf::{Analysis, BANDS, DELAY, Plan, Synthesis};
use super::{CorePcm, Unit};
use rustfft::num_complex::Complex32;
use truehd::structs::oamd::ObjectAudioMetadataPayload;
use std::collections::VecDeque;
use std::sync::Arc;

pub const CHANNELS: [&str; 5] = ["L", "R", "C", "Ls", "Rs"];

/// Gains of a position (`get_damf_pos` coordinates: x' left -1 .. right 1,
/// y' back -1 .. front 1) to L, R, C, Ls, Rs.
pub fn downmix_gains(p: [f64; 3]) -> [f32; 5] {
    let (x, y) = (p[0].clamp(-1.0, 1.0), p[1].clamp(-1.0, 1.0));
    let q = std::f64::consts::FRAC_PI_2;
    let front = (y.max(0.0) * q).sin();
    let surround = (y.max(0.0) * q).cos();
    let mut g = [0f64; 5];
    if x < 0.0 {
        let a = (x + 1.0) * q;
        g[0] = front * a.cos();
        g[2] = front * a.sin();
    } else {
        let a = x * q;
        g[2] = front * a.cos();
        g[1] = front * a.sin();
    }
    let a = (x + 1.0) / 2.0 * q;
    g[3] = surround * a.cos();
    g[4] = surround * a.sin();
    g.map(|v| v as f32)
}

/// Where each element of `md` is panned from, in `get_damf_pos` coordinates:
/// an object at its first update block's position, a bed at its speaker (a
/// bed codes no position: `get_damf_pos` gives it the room's centre).
pub fn element_positions(md: &ObjectAudioMetadataPayload) -> Vec<Option<[f64; 3]>> {
    let pos = md.get_damf_pos();
    super::oamd::bed_speakers(md)
        .into_iter()
        .enumerate()
        .map(|(e, bed)| match bed {
            Some(s) => Some(s.pos().map(f64::from)),
            None => pos.get(e).and_then(|b| b.first()).copied(),
        })
        .collect()
}

#[derive(Debug, Clone, Copy)]
pub struct ChannelResult {
    pub name: &'static str,
    /// Fitted gain from the objects' downmix to the core channel.
    pub gain: f64,
    pub snr_db: f64,
    /// The most a perfect decoder could reach here with the stand-in panner
    /// (`Check::push`); None where it is not measured (a channel carrying the
    /// 90 degree shift, or none of the objects' sound).
    pub ceiling_db: Option<f64>,
}

pub struct Check {
    ana: Vec<Analysis>,
    syn: Vec<Synthesis>,
    core_delay: Vec<VecDeque<f32>>,
    /// Offset the object-to-channel assignment by this much (a negative control).
    pub permute: usize,
    /// The shift the downmix's surrounds carry, undone by the decoder's
    /// `surround_rotation`: its inverse.
    pub surround_shift: Complex32,
    acc: [[f64; 3]; 5],
    /// The core as the decoder's objects stand to it (`DELAY` later), for the ceiling.
    plain_delay: Vec<VecDeque<f32>>,
    /// Per channel: the core's part the objects carry (P) against the stand-in's
    /// downmix of them (M): PP, PM, MM; and whether a frame was shifted.
    ceil: [[f64; 3]; 5],
    shifted_any: bool,
}

/// `a x = b` for a symmetric positive semidefinite `a` (`k` by `k`, row major),
/// by Cholesky with a ridge of 1e-9 of its mean diagonal: objects that carry
/// the same sound (one downmix, one band) make it singular, and any split of
/// their share between them is the same projection.
fn solve_spd(a: &[f64], b: &[f64], k: usize) -> Vec<f64> {
    let ridge = (0..k).map(|i| a[i * k + i]).sum::<f64>() / k.max(1) as f64 * 1e-9 + 1e-30;
    let mut l = vec![0f64; k * k];
    for i in 0..k {
        for j in 0..=i {
            let mut v = a[i * k + j] + if i == j { ridge } else { 0.0 };
            for m in 0..j {
                v -= l[i * k + m] * l[j * k + m];
            }
            l[i * k + j] = if i == j { v.max(1e-300).sqrt() } else { v / l[j * k + j] };
        }
    }
    let mut y = b.to_vec();
    for i in 0..k {
        for m in 0..i {
            y[i] -= l[i * k + m] * y[m];
        }
        y[i] /= l[i * k + i];
    }
    for i in (0..k).rev() {
        for m in i + 1..k {
            y[i] -= l[m * k + i] * y[m];
        }
        y[i] /= l[i * k + i];
    }
    y
}

impl Check {
    pub fn new(plan: Arc<Plan>) -> Self {
        Self {
            ana: (0..5).map(|_| Analysis::new(plan.clone())).collect(),
            syn: (0..5).map(|_| Synthesis::new(plan.clone())).collect(),
            core_delay: (0..5).map(|_| std::iter::repeat_n(0.0, 2 * DELAY).collect()).collect(),
            permute: 0,
            surround_shift: Complex32::new(0.0, 1.0),
            acc: [[0.0; 3]; 5],
            plain_delay: (0..5).map(|_| std::iter::repeat_n(0.0, DELAY).collect()).collect(),
            ceil: [[0.0; 3]; 5],
            shifted_any: false,
        }
    }

    /// One decoded unit and the core of the same program frame; `shifted` when
    /// its downmix carries the 90 degree phase shift.
    ///
    /// Beside the check, its ceiling: what the stand-in reaches when the core
    /// is exactly the objects' downmix. Each frame, the core channel is
    /// projected (least squares) onto the decoded objects: that part, P, is
    /// the core as the objects carry it, each with the gain the encoder's own
    /// downmix gave it (a tone stream's objects' tone amplitudes in the core).
    /// The stand-in's downmix of the same objects, M, fitted to P with one
    /// gain over the stream as the check fits it, leaves only the stand-in's
    /// error: the ceiling is P's power over that residual. The objects are
    /// those JOC delivers: where two share a parameter band and a downmix they
    /// come out mixed from any decoder, and the ceiling counts them so.
    pub fn push(&mut self, u: &Unit, core: &CorePcm, shifted: bool) {
        let n = u.samples;
        let Some(md) = u.oamd.first().filter(|_| u.objects) else { return };
        let pos = element_positions(md);
        let objs: Vec<usize> = (0..u.pcm.len()).filter(|&e| u.labels[e] != "LFE").collect();
        self.shifted_any |= shifted;
        if self.permute == 0 {
            self.ceiling(u, core, &objs, &pos);
        }
        let mut dmx = vec![vec![0f32; n]; 5];
        for (k, &e) in objs.iter().enumerate() {
            let src = objs[(k + self.permute) % objs.len()];
            let Some(p) = pos.get(src).copied().flatten() else { continue };
            let g = downmix_gains(p);
            for (c, d) in dmx.iter_mut().enumerate() {
                if g[c] != 0.0 {
                    for (d, s) in d.iter_mut().zip(&u.pcm[e]) {
                        *d += g[c] * s;
                    }
                }
            }
        }
        let mut q = vec![Complex32::default(); BANDS];
        let mut y = vec![0f32; n];
        for c in 0..5 {
            let rot = if shifted && c >= 3 { self.surround_shift } else { Complex32::new(1.0, 0.0) };
            for ts in 0..n / BANDS {
                let r = ts * BANDS..(ts + 1) * BANDS;
                self.ana[c].process(&dmx[c][r.clone()], &mut q);
                q.iter_mut().for_each(|v| *v *= rot);
                self.syn[c].process(&q, &mut y[r]);
            }
            let Some(i) = core.channels.iter().position(|x| *x == CHANNELS[c]) else { continue };
            let line = &mut self.core_delay[c];
            line.extend(&core.pcm[i]);
            for (x, y) in line.drain(..n).zip(&y) {
                let (x, y) = (x as f64, *y as f64);
                self.acc[c][0] += x * y;
                self.acc[c][1] += y * y;
                self.acc[c][2] += x * x;
            }
        }
    }

    /// The ceiling's sums for one unit (unshuffled positions, the objects as
    /// decoded: time domain, the core `DELAY` later to meet them).
    fn ceiling(&mut self, u: &Unit, core: &CorePcm, objs: &[usize], pos: &[Option<[f64; 3]>]) {
        let n = u.samples;
        let k = objs.len();
        let mut a = vec![0f64; k * k];
        for i in 0..k {
            for j in 0..=i {
                let v: f64 = u.pcm[objs[i]].iter().zip(&u.pcm[objs[j]]).map(|(x, y)| *x as f64 * *y as f64).sum();
                (a[i * k + j], a[j * k + i]) = (v, v);
            }
        }
        for c in 0..5 {
            let Some(ch) = core.channels.iter().position(|x| *x == CHANNELS[c]) else { continue };
            let line = &mut self.plain_delay[c];
            line.extend(&core.pcm[ch]);
            let x: Vec<f64> = line.drain(..n).map(f64::from).collect();
            let b: Vec<f64> = objs.iter().map(|&e| u.pcm[e].iter().zip(&x).map(|(o, x)| *o as f64 * x).sum()).collect();
            let w = solve_spd(&a, &b, k);
            let g: Vec<f64> = objs.iter().map(|&e| pos.get(e).copied().flatten().map_or(0.0, |p| downmix_gains(p)[c] as f64)).collect();
            for t in 0..n {
                let (mut p, mut m) = (0f64, 0f64);
                for (i, &e) in objs.iter().enumerate() {
                    let o = u.pcm[e][t] as f64;
                    p += w[i] * o;
                    m += g[i] * o;
                }
                self.ceil[c][0] += p * p;
                self.ceil[c][1] += p * m;
                self.ceil[c][2] += m * m;
            }
        }
    }

    pub fn result(&self) -> Vec<ChannelResult> {
        (0..5)
            .map(|c| {
                let [xy, yy, xx] = self.acc[c];
                let gain = if yy > 0.0 { xy / yy } else { 0.0 };
                let residual = (xx - gain * xy).max(1e-30);
                let [pp, pm, mm] = self.ceil[c];
                let ceiling_db = (pp > 0.0 && mm > 0.0 && !(self.shifted_any && c >= 3)).then(|| 10.0 * (pp / (pp - pm * pm / mm).max(1e-30)).log10());
                ChannelResult { name: CHANNELS[c], gain, snr_db: 10.0 * (xx / residual).log10(), ceiling_db }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_positions_pan_to_their_channel() {
        let at = |x, y| downmix_gains([x, y, 0.0]);
        assert_eq!(at(-1.0, 1.0).map(|g| (g * 1e3).round()), [1000.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(at(0.0, 1.0).map(|g| (g * 1e3).round()), [0.0, 0.0, 1000.0, 0.0, 0.0]);
        assert_eq!(at(1.0, -1.0).map(|g| (g * 1e3).round()), [0.0, 0.0, 0.0, 0.0, 1000.0]);
        for p in [[-0.3, 0.4, 0.0], [0.8, -0.2, 1.0]] {
            let e: f32 = downmix_gains(p).iter().map(|g| g * g).sum();
            assert!((e - 1.0).abs() < 1e-5);
        }
    }

    use crate::eac3::qmf::Plan;
    use truehd::structs::oamd::{ObjectElement, ObjectInfoBlock, ObjectRenderInfo};

    const N: usize = 1536;
    const FRAMES: usize = 8;

    /// Objects at OAMD positions `pos3d` (0..1, x left to right, y front to
    /// back), one block each; `count` elements in all (those past the
    /// positions have no place).
    fn payload(pos3d: &[[f64; 3]], count: usize) -> ObjectAudioMetadataPayload {
        let block = |p: [f64; 3]| ObjectInfoBlock { object_render_info: ObjectRenderInfo { pos3d: p, ..Default::default() }, ..Default::default() };
        ObjectAudioMetadataPayload {
            object_count: count,
            object_element: Some(ObjectElement { object_data: pos3d.iter().map(|p| vec![block(*p)]).collect(), ..Default::default() }),
            ..Default::default()
        }
    }

    fn noise(seed: u32, len: usize) -> Vec<f32> {
        let mut s = seed;
        (0..len)
            .map(|_| {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                (s >> 8) as f32 / (1 << 24) as f32 - 0.5
            })
            .collect()
    }

    /// The objects of `md` (an LFE element last, then one without a place) as
    /// units `DELAY` behind a core that is their downmix, its surrounds at
    /// `surround_gain`, each channel present if in `channels`; the checks'
    /// results after every frame.
    fn run(md: &ObjectAudioMetadataPayload, channels: &[&'static str], surround_gain: f32, setup: impl Fn(&mut Check), shifted: bool, objects: bool) -> Vec<ChannelResult> {
        let placed = md.object_element.as_ref().unwrap().object_data.len();
        let elements = md.object_count;
        let len = FRAMES * N;
        let sig: Vec<Vec<f32>> = (0..elements).map(|e| noise(e as u32 + 1, len)).collect();
        let labels: Vec<&'static str> = (0..elements).map(|e| if e == placed - 1 { "LFE" } else { "Obj" }).collect();
        let pos = md.get_damf_pos();
        let mut core = vec![vec![0f32; len]; 5];
        for e in 0..placed - 1 {
            let g = downmix_gains(pos[e][0]);
            for (c, d) in core.iter_mut().enumerate() {
                let g = if c >= 3 { g[c] * surround_gain } else { g[c] };
                for (d, s) in d.iter_mut().zip(&sig[e]) {
                    *d += g * s;
                }
            }
        }
        let delayed: Vec<Vec<f32>> = sig.iter().map(|x| std::iter::repeat_n(0.0, DELAY).chain(x.iter().copied()).take(len).collect()).collect();
        let mut check = Check::new(Plan::new());
        setup(&mut check);
        for k in 0..FRAMES {
            let r = k * N..(k + 1) * N;
            let u = Unit { samples: N, rate: 48_000, pcm: delayed.iter().map(|x| x[r.clone()].to_vec()).collect(), labels: labels.clone(), oamd: vec![md.clone()], objects, ..Default::default() };
            let c = CorePcm {
                channels: channels.to_vec(),
                pcm: channels.iter().map(|n| core[CHANNELS.iter().position(|x| x == n).unwrap()][r.clone()].to_vec()).collect(),
            };
            check.push(&u, &c, shifted);
        }
        check.result()
    }

    /// Beds sit at their speakers, whatever position their (absent) render
    /// information defaults to; objects at their own; the LFE bed too.
    #[test]
    fn beds_are_placed_at_their_speakers() {
        use truehd::structs::oamd::{BedAssignment, ProgramAssignment, SpeakerLabels as S};
        let mut bed = BedAssignment::default();
        for s in [S::L, S::R, S::C, S::LFE, S::Lss, S::Rss] {
            bed.0[s as usize] = true;
        }
        let mut md = payload(&[[0.5, 0.5, 0.0]; 6].into_iter().chain([[1.0, 1.0, 0.0]]).collect::<Vec<_>>(), 7);
        md.program_assignment = ProgramAssignment { bed_assignment: vec![bed], num_bed_objects: 6, num_dynamic_objects: 1, ..Default::default() };
        let got = element_positions(&md);
        let want = [[-1.0, 1.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0], [-1.0, 1.0, -1.0], [-1.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, -1.0, 0.0]];
        assert_eq!(got, want.map(Some));
        // each bed of the five pans wholly to its own channel
        for (e, c) in [(0, 0), (1, 1), (2, 2), (4, 3), (5, 4)] {
            let g = downmix_gains(got[e].unwrap());
            assert!((g[c] - 1.0).abs() < 1e-6 && g.iter().map(|v| v * v).sum::<f32>() < 1.0 + 1e-5, "{e}: {g:?}");
        }
    }

    /// Objects front left and right, at the centre, behind on the left and
    /// the right (one high), an LFE, and an element with no place.
    fn three() -> ObjectAudioMetadataPayload {
        payload(&[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.5, 0.0, 0.0], [0.1, 0.8, 0.0], [0.8, 0.9, 1.0], [0.5, 0.5, 0.0]], 7)
    }

    /// The downmix of the placed objects through the bank matches the core,
    /// its gains fitted (the surrounds padded here).
    #[test]
    fn objects_panned_back_give_the_core_and_their_gains() {
        let r = run(&three(), &CHANNELS, 0.5, |_| {}, false, true);
        assert_eq!(r.iter().map(|c| c.name).collect::<Vec<_>>(), CHANNELS);
        for c in &r {
            assert!(c.snr_db > 30.0, "{c:?}");
            let want = if c.name.starts_with(['L', 'R']) && c.name.len() == 2 { 0.5 } else { 1.0 };
            assert!((c.gain - want).abs() < 0.02, "{c:?}");
        }
    }

    /// The ceiling is the stand-in's own error: the core exactly its downmix,
    /// it is out of reach; an object the encoder put half into L from the
    /// centre (where the stand-in gives L nothing), equal in power to the one
    /// at L, leaves a quarter of 1.25: 6.99 dB, which a perfect decoder's
    /// check then measures too.
    #[test]
    fn the_ceiling_is_the_stand_ins_own_error() {
        let r = run(&three(), &CHANNELS, 0.5, |_| {}, false, true);
        assert!(r.iter().all(|c| c.ceiling_db.is_some_and(|v| v > 60.0)), "{r:?}");
        let md = payload(&[[0.0, 0.0, 0.0], [0.5, 0.0, 0.0]], 2);
        let len = FRAMES * N;
        let (a, b) = (noise(1, len), noise(2, len));
        let l: Vec<f32> = a.iter().zip(&b).map(|(a, b)| a + 0.5 * b).collect();
        let delayed = |x: &[f32]| -> Vec<f32> { std::iter::repeat_n(0.0, DELAY).chain(x.iter().copied()).take(len).collect() };
        let objs = [delayed(&a), delayed(&b)];
        let mut check = Check::new(Plan::new());
        let mut shuffled = Check::new(Plan::new());
        shuffled.permute = 1;
        for k in 0..FRAMES {
            let r = k * N..(k + 1) * N;
            let u = Unit { samples: N, rate: 48_000, pcm: objs.iter().map(|x| x[r.clone()].to_vec()).collect(), labels: vec!["Obj"; 2], oamd: vec![md.clone()], objects: true, ..Default::default() };
            let c = CorePcm { channels: vec!["L"], pcm: vec![l[r].to_vec()] };
            check.push(&u, &c, false);
            shuffled.push(&u, &c, false);
        }
        let got = check.result()[0];
        let want = 10.0 * (1.25f64 / 0.25).log10();
        assert!((got.ceiling_db.unwrap() - want).abs() < 0.3, "{got:?}");
        assert!((got.snr_db - want).abs() < 0.3, "{got:?}");
        assert_eq!(shuffled.result()[0].ceiling_db, None, "the control has none");
    }

    /// The negative control: the objects' positions shuffled, the channels
    /// they reach no longer match.
    #[test]
    fn shuffled_positions_do_not_match() {
        let good = run(&three(), &CHANNELS, 1.0, |_| {}, false, true);
        let bad = run(&three(), &CHANNELS, 1.0, |k| k.permute = 1, false, true);
        for (g, b) in good.iter().zip(&bad) {
            assert!(b.snr_db < g.snr_db - 20.0, "{g:?} {b:?}");
        }
    }

    /// The 90 degree shift is applied to the surrounds only: on a core
    /// without it they no longer match, the front still does; a shift of
    /// one is no shift.
    #[test]
    fn the_surround_shift_turns_the_surrounds_only() {
        let r = run(&three(), &CHANNELS, 1.0, |_| {}, true, true);
        for c in &r {
            if c.name.len() == 2 {
                assert!(c.snr_db < 3.0, "{c:?}");
            } else {
                assert!(c.snr_db > 30.0, "{c:?}");
            }
        }
        let none = run(&three(), &CHANNELS, 1.0, |k| k.surround_shift = Complex32::new(1.0, 0.0), true, true);
        assert!(none.iter().all(|c| c.snr_db > 30.0), "{none:?}");
    }

    /// A unit of channels, not objects, is not checked; nor a channel the core lacks.
    #[test]
    fn channels_and_a_missing_core_channel_are_not_checked() {
        let r = run(&three(), &CHANNELS, 1.0, |_| {}, false, false);
        assert!(r.iter().all(|c| c.gain == 0.0 && c.snr_db == f64::NEG_INFINITY), "{r:?}");
        let r = run(&three(), &["L", "R", "C", "Ls"], 1.0, |_| {}, false, true);
        assert_eq!((r[4].gain, r[4].snr_db), (0.0, f64::NEG_INFINITY));
        assert!(r[..4].iter().all(|c| c.snr_db > 30.0), "{r:?}");
    }
}
