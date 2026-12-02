// SPDX-License-Identifier: LGPL-3.0-or-later
//! The check that needs no reference decoder: JOC objects are an upmix of the
//! core, so panned back to 5.0 from their own OAMD positions they must give
//! the core channels again. The downmix rule is not in TS 103 420, so a plain
//! one stands in for it: pairwise sine/cosine panning between the front row
//! (L, C, R at y' = 1) and the surround row (Ls, Rs at the sides, everything
//! behind them included), height ignored, and one gain fitted per channel
//! (Dolby's 5.1 downmix pads the surrounds). Where the downmix carries the
//! 90 degree shift, it is applied again to the surround sums through the QMF
//! bank before comparing, and the core is delayed to match.

use super::qmf::{Analysis, BANDS, DELAY, Plan, Synthesis};
use super::{CorePcm, Unit};
use rustfft::num_complex::Complex32;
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

#[derive(Debug, Clone, Copy)]
pub struct ChannelResult {
    pub name: &'static str,
    /// Fitted gain from the objects' downmix to the core channel.
    pub gain: f64,
    pub snr_db: f64,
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
        }
    }

    /// One decoded unit and the core of the same program frame; `shifted` when
    /// its downmix carries the 90 degree phase shift.
    pub fn push(&mut self, u: &Unit, core: &CorePcm, shifted: bool) {
        let n = u.samples;
        let Some(md) = u.oamd.first().filter(|_| u.objects) else { return };
        let pos = md.get_damf_pos();
        let objs: Vec<usize> = (0..u.pcm.len()).filter(|&e| u.labels[e] != "LFE").collect();
        let mut dmx = vec![vec![0f32; n]; 5];
        for (k, &e) in objs.iter().enumerate() {
            let src = objs[(k + self.permute) % objs.len()];
            let Some(p) = pos.get(src).and_then(|b| b.first()) else { continue };
            let g = downmix_gains(*p);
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

    pub fn result(&self) -> Vec<ChannelResult> {
        (0..5)
            .map(|c| {
                let [xy, yy, xx] = self.acc[c];
                let gain = if yy > 0.0 { xy / yy } else { 0.0 };
                let residual = (xx - gain * xy).max(1e-30);
                ChannelResult { name: CHANNELS[c], gain, snr_db: 10.0 * (xx / residual).log10() }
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
    use truehd::structs::oamd::{ObjectAudioMetadataPayload, ObjectElement, ObjectInfoBlock, ObjectRenderInfo};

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
