// SPDX-License-Identifier: LGPL-3.0-or-later
//! The complex 64-band QMF bank of TS 103 420 clause 7, in which JOC
//! reconstructs objects. Analysis and synthesis follow pseudocode 8-17; their
//! complex modulation (a 64 x 128 matrix product per slot) is computed as one
//! 128-point FFT between two twiddles, which gives the same numbers for a
//! fraction of the work (checked against the literal pseudocode in the tests).
//!
//! Synthesis uses the clause's equation for the matrix N, exp(i pi (k + 1/2)
//! (j - 2n + 1/2) / n) / n. Pseudocode 14 writes the exponent as (2 sb + 1)
//! (2 j - 2 n - 1) pi / 4n, which disagrees with it and does not reconstruct
//! (3 dB SNR); the equation gives back the input 577 samples late at 78 dB.

use super::tables::QWIN;
use rustfft::num_complex::Complex32;
use rustfft::{Fft, FftPlanner};
use std::f64::consts::PI;
use std::sync::Arc;

pub const BANDS: usize = 64;
const N: usize = BANDS;
const LEN: usize = 640;

/// Samples by which synthesis(analysis(x)) lags x (measured by `delay_is_constant`).
pub const DELAY: usize = 577;

/// A history of `len` samples, newest first, that takes `step` new ones at a
/// time without moving the rest: stored twice over, it always reads as one
/// contiguous slice.
struct History {
    buf: Vec<f32>,
    len: usize,
    head: usize,
}

impl History {
    fn new(len: usize) -> Self {
        Self { buf: vec![0.0; 2 * len], len, head: 0 }
    }

    fn clear(&mut self) {
        self.buf.fill(0.0);
    }

    /// Makes room for `step` new samples at the front and returns them to fill.
    fn push(&mut self, step: usize, fill: impl Fn(&mut [f32])) {
        self.head = (self.head + self.len - step) % self.len;
        let (h, l) = (self.head, self.len);
        fill(&mut self.buf[h..h + step]);
        let (a, b) = self.buf.split_at_mut(l);
        if h + l + step <= 2 * l {
            b[h..h + step].copy_from_slice(&a[h..h + step]);
        }
    }

    fn get(&self) -> &[f32] {
        &self.buf[self.head..self.head + self.len]
    }
}

fn twiddle(phase: f64) -> Complex32 {
    Complex32::new(phase.cos() as f32, phase.sin() as f32)
}

/// One plan and the twiddles, shared by every bank of a decoder.
pub struct Plan {
    fft: Arc<dyn Fft<f32>>,
    ana_pre: Vec<Complex32>,
    ana_post: Vec<Complex32>,
    syn_pre: Vec<Complex32>,
    syn_post: Vec<Complex32>,
}

impl Plan {
    pub fn new() -> Arc<Self> {
        let fft = FftPlanner::new().plan_fft_inverse(2 * N);
        let n = N as f64;
        Arc::new(Self {
            fft,
            // Q[sb] = e^{-i pi (sb/2 + 1/4)/n} sum_j (u[j] e^{i pi j/2n}) e^{2 pi i sb j / 2n}
            ana_pre: (0..2 * N).map(|j| twiddle(PI * 0.5 * j as f64 / n)).collect(),
            ana_post: (0..N).map(|sb| twiddle(-PI * (0.5 * sb as f64 + 0.25) / n)).collect(),
            // x[j] = Re(-e^{i pi (j + 1/2)/2n} sum_sb (Q[sb]/n e^{i pi sb/2n}) e^{2 pi i sb j/2n})
            syn_pre: (0..N).map(|sb| twiddle(PI * sb as f64 / (2.0 * n)) / n as f32).collect(),
            syn_post: (0..2 * N).map(|j| -twiddle(PI * (j as f64 + 0.5) / (2.0 * n))).collect(),
        })
    }
}

pub struct Analysis {
    plan: Arc<Plan>,
    filt: History,
    buf: Vec<Complex32>,
    scratch: Vec<Complex32>,
}

impl Analysis {
    pub fn new(plan: Arc<Plan>) -> Self {
        let scratch = vec![Complex32::default(); plan.fft.get_inplace_scratch_len()];
        Self { plan, filt: History::new(LEN), buf: vec![Complex32::default(); 2 * N], scratch }
    }

    pub fn reset(&mut self) {
        self.filt.clear();
    }

    /// 64 time samples in, one slot of 64 complex subband samples out.
    pub fn process(&mut self, pcm: &[f32], q: &mut [Complex32]) {
        debug_assert!(pcm.len() == N && q.len() == N);
        self.filt.push(N, |new| {
            for (j, s) in new.iter_mut().enumerate() {
                *s = pcm[N - 1 - j];
            }
        });
        let filt = self.filt.get();
        // summed tap by tap over fixed-size rows, in the same order: it vectorizes
        let mut u = [0f32; 2 * N];
        for k in 0..LEN / (2 * N) {
            let f: &[f32; 2 * N] = filt[k * 2 * N..(k + 1) * 2 * N].try_into().unwrap();
            let w: &[f32; 2 * N] = QWIN[k * 2 * N..(k + 1) * 2 * N].try_into().unwrap();
            for j in 0..2 * N {
                u[j] += f[j] * w[j];
            }
        }
        for ((b, p), u) in self.buf.iter_mut().zip(&self.plan.ana_pre).zip(&u) {
            *b = *p * *u;
        }
        self.plan.fft.process_with_scratch(&mut self.buf, &mut self.scratch);
        for ((q, b), p) in q[..N].iter_mut().zip(&self.buf[..N]).zip(&self.plan.ana_post[..N]) {
            *q = *b * *p;
        }
    }
}

pub struct Synthesis {
    plan: Arc<Plan>,
    filt: History,
    buf: Vec<Complex32>,
    scratch: Vec<Complex32>,
}

impl Synthesis {
    pub fn new(plan: Arc<Plan>) -> Self {
        let scratch = vec![Complex32::default(); plan.fft.get_inplace_scratch_len()];
        Self { plan, filt: History::new(2 * LEN), buf: vec![Complex32::default(); 2 * N], scratch }
    }

    pub fn reset(&mut self) {
        self.filt.clear();
    }

    /// One slot of 64 subband samples in, 64 time samples out.
    pub fn process(&mut self, q: &[Complex32], pcm: &mut [f32]) {
        debug_assert!(pcm.len() == N && q.len() == N);
        for ((b, q), p) in self.buf[..N].iter_mut().zip(&q[..N]).zip(&self.plan.syn_pre[..N]) {
            *b = *q * *p;
        }
        self.buf[N..].fill(Complex32::default());
        self.plan.fft.process_with_scratch(&mut self.buf, &mut self.scratch);
        let (buf, post) = (&self.buf, &self.plan.syn_post);
        self.filt.push(2 * N, |new| {
            for (j, s) in new.iter_mut().enumerate() {
                *s = (buf[j] * post[j]).re;
            }
        });
        let filt = self.filt.get();
        // in a local row over fixed-size slices, in the same order: it vectorizes
        let mut acc = [0f32; N];
        for j in 0..LEN / (2 * N) {
            let f1: &[f32; N] = filt[4 * N * j..4 * N * j + N].try_into().unwrap();
            let f2: &[f32; N] = filt[4 * N * j + 3 * N..4 * N * (j + 1)].try_into().unwrap();
            let w1: &[f32; N] = QWIN[2 * N * j..2 * N * j + N].try_into().unwrap();
            let w2: &[f32; N] = QWIN[2 * N * j + N..2 * N * (j + 1)].try_into().unwrap();
            for sb in 0..N {
                acc[sb] += f1[sb] * w1[sb];
                acc[sb] += f2[sb] * w2[sb];
            }
        }
        pcm[..N].copy_from_slice(&acc);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pseudocode 8-12, literally.
    struct RefAnalysis(Vec<f64>);
    impl RefAnalysis {
        fn process(&mut self, pcm: &[f32]) -> Vec<(f64, f64)> {
            let (n, l) = (N, LEN);
            for j in (n..l).rev() {
                self.0[j] = self.0[j - n];
            }
            for j in (0..n).rev() {
                self.0[j] = pcm[n - 1 - j] as f64;
            }
            let z: Vec<f64> = (0..l).map(|j| self.0[j] * QWIN[j] as f64).collect();
            let u: Vec<f64> = (0..2 * n).map(|j| (0..l / (2 * n)).map(|k| z[j + k * 2 * n]).sum()).collect();
            (0..n)
                .map(|sb| {
                    let mut q = (0.0, 0.0);
                    for (j, u) in u.iter().enumerate() {
                        let a = PI * (sb as f64 + 0.5) * (j as f64 - 0.5) / n as f64;
                        q.0 += u * a.cos();
                        q.1 += u * a.sin();
                    }
                    q
                })
                .collect()
        }
    }

    /// Pseudocode 13-17, literally, but with the equation's N (see the module doc).
    struct RefSynthesis(Vec<f64>);
    impl RefSynthesis {
        fn process(&mut self, q: &[Complex32]) -> Vec<f64> {
            let (n, l) = (N, LEN);
            for j in (2 * n..2 * l).rev() {
                self.0[j] = self.0[j - 2 * n];
            }
            for j in 0..2 * n {
                let mut s = 0.0;
                for (sb, q) in q.iter().enumerate() {
                    let e = PI * (sb as f64 + 0.5) * (j as f64 - 2.0 * n as f64 + 0.5) / n as f64;
                    s += (q.re as f64 * e.cos() - q.im as f64 * e.sin()) / n as f64;
                }
                self.0[j] = s;
            }
            let mut g = vec![0.0; l];
            for j in 0..l / (2 * n) {
                for sb in 0..n {
                    g[2 * n * j + sb] = self.0[4 * n * j + sb];
                    g[2 * n * j + n + sb] = self.0[4 * n * j + 3 * n + sb];
                }
            }
            let w: Vec<f64> = (0..l).map(|j| g[j] * QWIN[j] as f64).collect();
            (0..n).map(|ts| (0..l / n).map(|j| w[n * j + ts]).sum()).collect()
        }
    }

    fn noise(len: usize, seed: u32) -> Vec<f32> {
        let mut s = seed;
        (0..len)
            .map(|_| {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                (s >> 8) as f32 / (1 << 24) as f32 - 0.5
            })
            .collect()
    }

    #[test]
    fn fast_bank_matches_the_pseudocode() {
        let plan = Plan::new();
        let (mut a, mut s) = (Analysis::new(plan.clone()), Synthesis::new(plan));
        let (mut ra, mut rs) = (RefAnalysis(vec![0.0; LEN]), RefSynthesis(vec![0.0; 2 * LEN]));
        let x = noise(64 * 20, 1);
        let mut q = vec![Complex32::default(); N];
        let mut y = vec![0.0; N];
        for slot in x.chunks(N) {
            a.process(slot, &mut q);
            let rq = ra.process(slot);
            for (f, r) in q.iter().zip(&rq) {
                assert!((f.re as f64 - r.0).abs() < 1e-5 && (f.im as f64 - r.1).abs() < 1e-5, "{f} vs {r:?}");
            }
            s.process(&q, &mut y);
            let ry = rs.process(&q);
            for (f, r) in y.iter().zip(&ry) {
                assert!((*f as f64 - r).abs() < 1e-5, "{f} vs {r}");
            }
        }
    }

    /// The windowing loops as they were before they were written to vectorize.
    fn analysis_scalar(a: &mut Analysis, pcm: &[f32], q: &mut [Complex32]) {
        a.filt.push(N, |new| {
            for (j, s) in new.iter_mut().enumerate() {
                *s = pcm[N - 1 - j];
            }
        });
        let filt = a.filt.get();
        for j in 0..2 * N {
            let mut u = 0.0;
            for k in 0..LEN / (2 * N) {
                let i = j + k * 2 * N;
                u += filt[i] * QWIN[i];
            }
            a.buf[j] = a.plan.ana_pre[j] * u;
        }
        a.plan.fft.process_with_scratch(&mut a.buf, &mut a.scratch);
        for ((q, b), p) in q[..N].iter_mut().zip(&a.buf[..N]).zip(&a.plan.ana_post[..N]) {
            *q = *b * *p;
        }
    }

    fn synthesis_scalar(s: &mut Synthesis, q: &[Complex32], pcm: &mut [f32]) {
        for ((b, q), p) in s.buf[..N].iter_mut().zip(&q[..N]).zip(&s.plan.syn_pre[..N]) {
            *b = *q * *p;
        }
        s.buf[N..].fill(Complex32::default());
        s.plan.fft.process_with_scratch(&mut s.buf, &mut s.scratch);
        let (buf, post) = (&s.buf, &s.plan.syn_post);
        s.filt.push(2 * N, |new| {
            for (j, s) in new.iter_mut().enumerate() {
                *s = (buf[j] * post[j]).re;
            }
        });
        let filt = s.filt.get();
        pcm.fill(0.0);
        for j in 0..LEN / (2 * N) {
            for sb in 0..N {
                let a = 2 * N * j + sb;
                let b = 2 * N * j + N + sb;
                pcm[sb] += filt[4 * N * j + sb] * QWIN[a];
                pcm[sb] += filt[4 * N * j + 3 * N + sb] * QWIN[b];
            }
        }
    }

    /// Vectorized, the banks sum in the same order: the same bits as the scalar loops.
    #[test]
    fn vectorized_bank_is_bit_identical_to_the_scalar_loops() {
        let plan = Plan::new();
        let (mut a, mut s) = (Analysis::new(plan.clone()), Synthesis::new(plan.clone()));
        let (mut ra, mut rs) = (Analysis::new(plan.clone()), Synthesis::new(plan));
        let x = noise(64 * 400, 11);
        let (mut q, mut rq) = (vec![Complex32::default(); N], vec![Complex32::default(); N]);
        let (mut y, mut ry) = (vec![0.0; N], vec![0.0; N]);
        let mut sq = noise(2 * N, 12);
        for (k, slot) in x.chunks(N).enumerate() {
            a.process(slot, &mut q);
            analysis_scalar(&mut ra, slot, &mut rq);
            assert!(q.iter().zip(&rq).all(|(a, b)| a.re.to_bits() == b.re.to_bits() && a.im.to_bits() == b.im.to_bits()), "analysis, slot {k}");
            s.process(&q, &mut y);
            synthesis_scalar(&mut rs, &q, &mut ry);
            assert!(y.iter().zip(&ry).all(|(a, b)| a.to_bits() == b.to_bits()), "synthesis, slot {k}");
            // and on subband samples no analysis gives, with a large range
            sq.rotate_left(3);
            let z: Vec<Complex32> = sq.chunks(2).map(|c| Complex32::new(c[0] * 1e3, c[1] * 1e-3)).collect();
            s.process(&z, &mut y);
            synthesis_scalar(&mut rs, &z, &mut ry);
            assert!(y.iter().zip(&ry).all(|(a, b)| a.to_bits() == b.to_bits()), "synthesis of noise, slot {k}");
        }
    }

    #[test]
    fn delay_is_constant() {
        let plan = Plan::new();
        let (mut a, mut s) = (Analysis::new(plan.clone()), Synthesis::new(plan));
        let x = noise(64 * 200, 7);
        let mut q = vec![Complex32::default(); N];
        let mut y = vec![0.0; x.len()];
        for (xi, yi) in x.chunks(N).zip(y.chunks_mut(N)) {
            a.process(xi, &mut q);
            s.process(&q, yi);
        }
        // the lag that best explains y, and how well
        let (best, _) = (0..1000)
            .map(|d| (d, (d..x.len()).map(|i| y[i] * x[i - d]).sum::<f32>()))
            .fold((0, f32::MIN), |b, c| if c.1 > b.1 { c } else { b });
        assert_eq!(best, DELAY);
        let (mut err, mut sig) = (0.0f64, 0.0f64);
        for i in 2000..x.len() {
            err += ((y[i] - x[i - DELAY]) as f64).powi(2);
            sig += (x[i - DELAY] as f64).powi(2);
        }
        let snr = 10.0 * (sig / err).log10();
        assert!(snr > 70.0, "reconstruction SNR {snr:.1} dB");
    }
}
