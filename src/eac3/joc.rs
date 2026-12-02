// SPDX-License-Identifier: LGPL-3.0-or-later
//! Joint Object Coding (TS 103 420 clause 6): the side information that turns
//! the 5 or 7 channels of the E-AC-3 core into up to 16 objects. Per object
//! and data point it codes one matrix row (a coefficient per core channel and
//! parameter band), Huffman and delta coded; the decoder dequantizes it,
//! interpolates it over the frame's QMF slots and applies it to the core's
//! QMF samples.
//!
//! Where the pseudocode is ambiguous this follows the reading the decoded
//! streams confirm (see README.md): the steep interpolation of pseudocode 6
//! indexes the dequantized matrix by `sb_to_pb(sb)` like the smooth one.

use super::bits::{Bits, OutOfBits, Result};
use super::qmf::BANDS;
use super::tables;
use rustfft::num_complex::Complex32;

pub const MAX_OBJECTS: usize = 16;
pub const MAX_CHANNELS: usize = 7;
const MAX_BANDS: usize = 23;

/// Table 50.
const NUM_BANDS: [usize; 8] = [1, 3, 5, 7, 9, 12, 15, 23];

/// Table 54: the parameter band of each QMF subband, for each band count.
fn band_map(bands: usize) -> [u8; BANDS] {
    // the first subband of each run, then the band for 23, 15, 12, 9, 7, 5, 3, 1
    const ROWS: [(usize, [u8; 8]); 23] = [
        (0, [0, 0, 0, 0, 0, 0, 0, 0]),
        (1, [1, 1, 1, 1, 1, 1, 0, 0]),
        (2, [2, 2, 2, 2, 2, 1, 0, 0]),
        (3, [3, 3, 3, 3, 2, 2, 1, 0]),
        (4, [4, 4, 4, 3, 3, 2, 1, 0]),
        (5, [5, 5, 4, 4, 3, 2, 1, 0]),
        (6, [6, 6, 5, 4, 3, 2, 1, 0]),
        (7, [7, 7, 5, 5, 3, 2, 1, 0]),
        (8, [8, 8, 6, 5, 4, 2, 1, 0]),
        (9, [9, 9, 6, 6, 4, 3, 1, 0]),
        (10, [10, 9, 6, 6, 4, 3, 1, 0]),
        (11, [11, 10, 7, 6, 4, 3, 1, 0]),
        (12, [12, 10, 7, 6, 4, 3, 1, 0]),
        (14, [13, 11, 8, 7, 5, 3, 2, 0]),
        (16, [14, 11, 8, 7, 5, 3, 2, 0]),
        (18, [15, 12, 9, 7, 5, 3, 2, 0]),
        (20, [16, 12, 9, 7, 5, 3, 2, 0]),
        (23, [17, 13, 10, 8, 6, 4, 2, 0]),
        (26, [18, 13, 10, 8, 6, 4, 2, 0]),
        (30, [19, 13, 10, 8, 6, 4, 2, 0]),
        (35, [20, 14, 11, 8, 6, 4, 2, 0]),
        (41, [21, 14, 11, 8, 6, 4, 2, 0]),
        (48, [22, 14, 11, 8, 6, 4, 2, 0]),
    ];
    let col = [23, 15, 12, 9, 7, 5, 3, 1].iter().position(|&b| b == bands).unwrap();
    let mut m = [0u8; BANDS];
    for (k, (from, v)) in ROWS.iter().enumerate() {
        let to = ROWS.get(k + 1).map(|r| r.0).unwrap_or(BANDS);
        m[*from..to].fill(v[col]);
    }
    m
}

fn huff(b: &mut Bits, tree: &[[i16; 2]]) -> Result<u32> {
    let mut node = 0usize;
    loop {
        let next = tree.get(node).ok_or(OutOfBits)?[b.get(1)? as usize];
        if next <= 0 {
            return Ok((-next - 1) as u32);
        }
        node = next as usize;
    }
}

/// One object's side information in one frame, dequantized.
#[derive(Debug, Clone, Default)]
pub struct Object {
    pub present: bool,
    pub bands: usize,
    pub sparse: bool,
    pub fine: bool,
    /// Steep (stepwise) rather than smooth interpolation.
    pub steep: bool,
    pub dpoints: usize,
    /// QMF slot at which each data point takes effect (steep interpolation).
    pub offset_ts: [usize; 2],
    /// `[dp][ch][pb]`, the first `dpoints` (fixed: nothing to allocate per frame)
    pub mtx: [[[f32; MAX_BANDS]; MAX_CHANNELS]; 2],
}

#[derive(Debug, Default)]
pub struct Joc {
    pub dmx_config: u8,
    pub channels: usize,
    pub objects: Vec<Object>,
    pub ext_config: u8,
    pub clipgain: f32,
    pub seq_count: u16,
}

impl Clone for Joc {
    fn clone(&self) -> Self {
        let mut j = Self { objects: Vec::with_capacity(self.objects.capacity()), ..*self };
        j.objects.extend_from_slice(&self.objects);
        j
    }

    /// Into the room this one has: nothing allocated once it has some.
    fn clone_from(&mut self, src: &Self) {
        self.objects.clone_from(&src.objects);
        (self.dmx_config, self.channels, self.ext_config, self.clipgain, self.seq_count) = (src.dmx_config, src.channels, src.ext_config, src.clipgain, src.seq_count);
    }
}

/// What a sparse row gives the channels it does not code (TS 103 420
/// pseudocode 2 sets them to the offset, 50 or 100, which pseudocode 5 then
/// dequantizes to two steps, 0.4 or 0.2, not to nothing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sparse {
    /// Nothing: a sparse row codes one channel per band (the reading used).
    Zero,
    /// The pseudocode's value as printed.
    Literal,
}

impl Joc {
    /// Parses the EMDF payload (id 14) of one frame.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        Self::parse_reading(bytes, Sparse::Zero)
    }

    /// The same, with a sparse row's other channels read as `sparse` says.
    pub fn parse_reading(bytes: &[u8], sparse: Sparse) -> Result<Self> {
        let mut j = Self::default();
        j.read(bytes, sparse)?;
        Ok(j)
    }

    /// Room for the most objects: `read` then never allocates.
    pub fn with_room() -> Self {
        Self { objects: Vec::with_capacity(MAX_OBJECTS), ..Default::default() }
    }

    /// Parses into this one, its room kept; on an error it holds nothing usable.
    pub fn read(&mut self, bytes: &[u8], sparse: Sparse) -> Result<()> {
        let mut b = Bits::new(bytes);
        let dmx_config = b.get(3)? as u8;
        let channels = match dmx_config {
            0 | 3 => 5,
            1 | 2 | 4 => 7,
            _ => return Err(OutOfBits),
        };
        let nobj = b.get(6)? as usize + 1;
        if nobj > MAX_OBJECTS {
            return Err(OutOfBits);
        }
        let ext_config = b.get(3)? as u8;
        let x = b.get(3)? as i32;
        let y = b.get(5)? as f32;
        let clipgain = (1.0 + y / 32.0) * 2f32.powi(x - 4);
        let seq_count = b.get(10)? as u16;
        (self.dmx_config, self.channels, self.ext_config, self.clipgain, self.seq_count) = (dmx_config, channels, ext_config, clipgain, seq_count);
        let objects = &mut self.objects;
        objects.clear();
        objects.resize(nobj, Object::default());
        for o in objects.iter_mut() {
            o.present = b.bit()?;
            if !o.present {
                continue;
            }
            o.bands = NUM_BANDS[b.get(3)? as usize];
            o.sparse = b.bit()?;
            o.fine = b.bit()?;
            o.steep = b.bit()?;
            o.dpoints = b.get(1)? as usize + 1;
            if o.steep {
                for dp in 0..o.dpoints {
                    o.offset_ts[dp] = b.get(5)? as usize + 1;
                }
            }
        }
        for o in objects.iter_mut().filter(|o| o.present) {
            let nquant: i32 = if o.fine { 192 } else { 96 };
            let step = 820.0 / (4096.0 * if o.fine { 2.0 } else { 1.0 });
            for dp in 0..o.dpoints {
                let mut q = [[0i32; MAX_BANDS]; MAX_CHANNELS];
                if o.sparse {
                    // pseudocode 2
                    let offset = if o.fine { 100 } else { 50 };
                    let other = if sparse == Sparse::Zero { nquant / 2 } else { offset };
                    let idx_tree: &[[i16; 2]] =
                        if channels == 5 { &tables::POS_INDEX_5CH } else { &tables::POS_INDEX_7CH };
                    let vec_tree: &[[i16; 2]] =
                        if o.fine { &tables::FINE_COEFF_SPARSE } else { &tables::COARSE_COEFF_SPARSE };
                    let mut idx = [0usize; MAX_BANDS];
                    idx[0] = b.get(3)? as usize;
                    for i in idx.iter_mut().take(o.bands).skip(1) {
                        *i = huff(&mut b, idx_tree)? as usize;
                    }
                    let mut vec = [0i32; MAX_BANDS];
                    for v in vec.iter_mut().take(o.bands) {
                        *v = huff(&mut b, vec_tree)? as i32;
                    }
                    let mut ch_mod = 0;
                    for pb in 0..o.bands {
                        ch_mod = if pb == 0 { idx[0] } else { (ch_mod + idx[pb]) % channels };
                        if ch_mod >= channels {
                            return Err(OutOfBits);
                        }
                        for (ch, row) in q.iter_mut().enumerate().take(channels) {
                            row[pb] = if ch != ch_mod {
                                other
                            } else if pb == 0 {
                                (offset + vec[pb]) % nquant
                            } else {
                                (row[pb - 1] + vec[pb]) % nquant
                            };
                        }
                    }
                } else {
                    // pseudocode 3
                    let offset = if o.fine { 96 } else { 48 };
                    let tree: &[[i16; 2]] = if o.fine { &tables::FINE_GENERIC } else { &tables::COARSE_GENERIC };
                    for row in q.iter_mut().take(channels) {
                        for pb in 0..o.bands {
                            let d = huff(&mut b, tree)? as i32;
                            row[pb] = if pb == 0 { (offset + d) % nquant } else { (row[pb - 1] + d) % nquant };
                        }
                    }
                }
                // pseudocode 5
                let mut m = [[0f32; MAX_BANDS]; MAX_CHANNELS];
                for (mr, qr) in m.iter_mut().zip(&q).take(channels) {
                    for pb in 0..o.bands {
                        mr[pb] = (qr[pb] - nquant / 2) as f32 * step;
                    }
                }
                o.mtx[dp] = m;
            }
        }
        Ok(())
    }
}

/// The JOC decoder's state across frames: the previous matrix of every
/// object (pseudocode 6's `joc_mix_mtx_prev`), per subband.
pub struct Upmix {
    prev: Vec<[[f32; BANDS]; MAX_CHANNELS]>,
    /// Each segment's matrix value and step per (ch, sb), made once.
    cur: [[f32; BANDS]; MAX_CHANNELS],
    step: [[f32; BANDS]; MAX_CHANNELS],
    seq: Option<u16>,
    /// Frames whose sequence counter did not follow on: a splice.
    pub splices: u64,
}

impl Default for Upmix {
    fn default() -> Self {
        Self { prev: vec![[[0.0; BANDS]; MAX_CHANNELS]; MAX_OBJECTS], cur: [[0.0; BANDS]; MAX_CHANNELS], step: [[0.0; BANDS]; MAX_CHANNELS], seq: None, splices: 0 }
    }
}

impl Upmix {
    pub fn reset(&mut self) {
        self.prev.iter_mut().for_each(|p| *p = [[0.0; BANDS]; MAX_CHANNELS]);
        (self.cur, self.step, self.seq) = ([[0.0; BANDS]; MAX_CHANNELS], [[0.0; BANDS]; MAX_CHANNELS], None);
    }

    /// Objects `from` on are gone: one that comes back starts from no matrix.
    pub fn forget(&mut self, from: usize) {
        for p in self.prev.iter_mut().skip(from) {
            *p = [[0.0; BANDS]; MAX_CHANNELS];
        }
    }

    /// Reconstructs `joc.objects.len()` objects from the core's QMF samples:
    /// `x[ch][ts][sb]` in, `z[obj][ts][sb]` out, `slots` slots.
    pub fn apply(&mut self, joc: &Joc, x: &[Vec<Complex32>], slots: usize, z: &mut [Vec<Complex32>]) {
        let nch = joc.channels;
        let expected = self.seq.map(|s| if s >= 1023 { 1 } else { s + 1 });
        if joc.seq_count == 0 || expected.is_some_and(|e| e != joc.seq_count) {
            if self.seq.is_some() {
                self.splices += 1;
            }
            // after a splice the previous matrix belongs to other audio
            for p in self.prev.iter_mut() {
                *p = [[0.0; BANDS]; MAX_CHANNELS];
            }
        }
        self.seq = Some(joc.seq_count);
        // the matrix moves linearly within each segment of slots: a value and a step per (ch, sb)
        let (cur, step) = (&mut self.cur, &mut self.step);
        for (obj, o) in joc.objects.iter().enumerate() {
            let zo = &mut z[obj];
            // an object without side information this frame: silent (not in the spec)
            let zero = [[[0f32; MAX_BANDS]; MAX_CHANNELS]; 1];
            let (mtx, map, dpoints, steep) = if o.present {
                (&o.mtx[..o.dpoints], band_map(o.bands), o.dpoints, o.steep)
            } else {
                (&zero[..], [0u8; BANDS], 1, false)
            };
            let prev = &mut self.prev[obj];
            // segment starts, and for each: (first slot value, step) from (prev, dq0, dq1)
            let ts2 = slots / 2;
            let starts: [usize; 3] = if !steep {
                if dpoints == 1 { [0, slots, slots] } else { [0, ts2, slots] }
            } else if dpoints == 1 {
                [0, o.offset_ts[0].min(slots), slots]
            } else {
                [0, o.offset_ts[0].min(slots), o.offset_ts[1].max(o.offset_ts[0]).min(slots)]
            };
            let set = |seg: usize, cur: &mut [[f32; BANDS]], step: &mut [[f32; BANDS]], prev: &[[f32; BANDS]; MAX_CHANNELS]| {
                for ch in 0..nch {
                    for sb in 0..BANDS {
                        let pb = map[sb] as usize;
                        let p = prev[ch][sb];
                        let d0 = mtx[0][ch][pb];
                        let (v, s) = match (steep, dpoints, seg) {
                            (false, 1, _) => {
                                let d = (d0 - p) / slots as f32;
                                (p + d, d)
                            }
                            (false, _, 0) => {
                                let d = (d0 - p) / ts2 as f32;
                                (p + d, d)
                            }
                            (false, _, _) => {
                                let d = (mtx[1][ch][pb] - d0) / (slots - ts2) as f32;
                                (d0 + d, d)
                            }
                            (true, _, 0) => (p, 0.0),
                            (true, 1, _) | (true, _, 1) => (d0, 0.0),
                            (true, _, _) => (mtx[1][ch][pb], 0.0),
                        };
                        cur[ch][sb] = v;
                        step[ch][sb] = s;
                    }
                }
            };
            let mut seg = 0;
            set(0, cur, step, prev);
            for ts in 0..slots {
                while seg + 1 < 3 && ts >= starts[seg + 1] {
                    seg += 1;
                    set(seg, cur, step, prev);
                }
                // the slot summed channel by channel in local rows (the same order as into
                // a zeroed z), written once: it vectorizes
                let (mut re, mut im) = ([0f32; BANDS], [0f32; BANDS]);
                for ch in 0..nch {
                    let xs: &[Complex32; BANDS] = x[ch][ts * BANDS..(ts + 1) * BANDS].try_into().unwrap();
                    let (g, s) = (&mut cur[ch], &step[ch]);
                    for sb in 0..BANDS {
                        re[sb] += xs[sb].re * g[sb];
                        im[sb] += xs[sb].im * g[sb];
                        g[sb] += s[sb];
                    }
                }
                for ((z, r), i) in zo[ts * BANDS..(ts + 1) * BANDS].iter_mut().zip(&re).zip(&im) {
                    *z = Complex32::new(*r, *i);
                }
            }
            for ch in 0..nch {
                for sb in 0..BANDS {
                    prev[ch][sb] = mtx[dpoints - 1][ch][map[sb] as usize];
                }
            }
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
#[allow(dead_code, unused_imports)]
pub mod tests {
    use super::*;

    #[test]
    fn band_map_matches_table_54_examples() {
        assert_eq!(band_map(15)[24], 13);
        let m23 = band_map(23);
        assert_eq!((m23[12], m23[13], m23[14], m23[47], m23[48], m23[63]), (12, 12, 13, 21, 22, 22));
        assert!(band_map(1).iter().all(|&b| b == 0));
        // every map is monotonic and ends on its last band
        for &n in &NUM_BANDS {
            let m = band_map(n);
            assert!(m.windows(2).all(|w| w[0] <= w[1]));
            assert_eq!(m[63] as usize, n - 1);
        }
    }

    /// Pseudocode 6 and 7, literally (steep indexed through sb_to_pb).
    fn literal(prev: &mut [[f32; BANDS]; MAX_CHANNELS], o: &Object, nch: usize, x: &[Vec<Complex32>], slots: usize) -> Vec<Complex32> {
        let map = band_map(o.bands);
        let mut z = vec![Complex32::default(); slots * BANDS];
        let mut interp = vec![[[0f32; BANDS]; MAX_CHANNELS]; slots];
        for ch in 0..nch {
            for sb in 0..BANDS {
                let pb = map[sb] as usize;
                for (ts, at) in interp.iter_mut().enumerate() {
                    let p = prev[ch][sb];
                    let dq = |dp: usize| o.mtx[dp][ch][pb];
                    at[ch][sb] = if !o.steep {
                        if o.dpoints == 1 {
                            p + (ts + 1) as f32 * (dq(0) - p) / slots as f32
                        } else {
                            let ts2 = slots / 2;
                            if ts < ts2 {
                                p + (ts + 1) as f32 * (dq(0) - p) / ts2 as f32
                            } else {
                                dq(0) + (ts - ts2 + 1) as f32 * (dq(1) - dq(0)) / (slots - ts2) as f32
                            }
                        }
                    } else if ts < o.offset_ts[0] {
                        p
                    } else if o.dpoints == 1 || ts < o.offset_ts[1] {
                        dq(0)
                    } else {
                        dq(1)
                    };
                }
                prev[ch][sb] = o.mtx[o.dpoints - 1][ch][pb];
            }
        }
        for ch in 0..nch {
            for ts in 0..slots {
                for sb in 0..BANDS {
                    z[ts * BANDS + sb] += x[ch][ts * BANDS + sb] * interp[ts][ch][sb];
                }
            }
        }
        z
    }

    #[test]
    fn segmented_interpolation_matches_the_pseudocode() {
        let mut s = 7u32;
        let mut rnd = || {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            (s >> 8) as f32 / (1 << 24) as f32 - 0.5
        };
        let slots = 24;
        let x: Vec<Vec<Complex32>> =
            (0..7).map(|_| (0..slots * BANDS).map(|_| Complex32::new(rnd(), rnd())).collect()).collect();
        let cases = [(false, 1, [0, 0]), (false, 2, [0, 0]), (true, 1, [5, 0]), (true, 2, [3, 17]), (true, 2, [30, 31])];
        for nch in [5, 7] {
            let mut objects = Vec::new();
            for (k, (steep, dpoints, offset_ts)) in cases.iter().enumerate() {
                let mut mtx = [[[0f32; MAX_BANDS]; MAX_CHANNELS]; 2];
                for m in mtx.iter_mut().take(*dpoints) {
                    m.iter_mut().flatten().for_each(|v| *v = rnd() * 4.0);
                }
                let bands = NUM_BANDS[(k * 3) % 8];
                objects.push(Object { present: true, bands, steep: *steep, dpoints: *dpoints, offset_ts: *offset_ts, mtx, ..Default::default() });
            }
            let joc = Joc { dmx_config: if nch == 5 { 0 } else { 1 }, channels: nch, objects, seq_count: 1, ..Default::default() };
            let mut up = Upmix::default();
            let mut prevs = vec![[[0f32; BANDS]; MAX_CHANNELS]; MAX_OBJECTS];
            for p in prevs.iter_mut().chain(up.prev.iter_mut()) {
                p.iter_mut().flatten().for_each(|v| *v = 0.25);
            }
            // two frames, so the second starts from the first's last matrix
            for frame in 0..2 {
                let mut j = joc.clone();
                j.seq_count = 1 + frame;
                let mut z = vec![vec![Complex32::default(); slots * BANDS]; MAX_OBJECTS];
                up.apply(&j, &x, slots, &mut z);
                for (o, obj) in j.objects.iter().enumerate() {
                    let want = literal(&mut prevs[o], obj, nch, &x, slots);
                    let err = want.iter().zip(&z[o]).map(|(a, b)| (a - b).norm()).fold(0f32, f32::max);
                    assert!(err < 1e-4, "object {o} frame {frame}: {err}");
                }
            }
        }
    }

    /// `Upmix::apply` as it was before its slot loop was written to vectorize.
    fn apply_scalar(up: &mut Upmix, joc: &Joc, x: &[Vec<Complex32>], slots: usize, z: &mut [Vec<Complex32>]) {
        let nch = joc.channels;
        let expected = up.seq.map(|s| if s >= 1023 { 1 } else { s + 1 });
        if joc.seq_count == 0 || expected.is_some_and(|e| e != joc.seq_count) {
            if up.seq.is_some() {
                up.splices += 1;
            }
            for p in up.prev.iter_mut() {
                *p = [[0.0; BANDS]; MAX_CHANNELS];
            }
        }
        up.seq = Some(joc.seq_count);
        let (cur, step) = (&mut up.cur, &mut up.step);
        for (obj, o) in joc.objects.iter().enumerate() {
            let zo = &mut z[obj];
            zo[..slots * BANDS].fill(Complex32::default());
            let zero = [[[0f32; MAX_BANDS]; MAX_CHANNELS]; 1];
            let (mtx, map, dpoints, steep) = if o.present {
                (&o.mtx[..o.dpoints], band_map(o.bands), o.dpoints, o.steep)
            } else {
                (&zero[..], [0u8; BANDS], 1, false)
            };
            let prev = &mut up.prev[obj];
            let ts2 = slots / 2;
            let starts: [usize; 3] = if !steep {
                if dpoints == 1 { [0, slots, slots] } else { [0, ts2, slots] }
            } else if dpoints == 1 {
                [0, o.offset_ts[0].min(slots), slots]
            } else {
                [0, o.offset_ts[0].min(slots), o.offset_ts[1].max(o.offset_ts[0]).min(slots)]
            };
            let set = |seg: usize, cur: &mut [[f32; BANDS]], step: &mut [[f32; BANDS]], prev: &[[f32; BANDS]; MAX_CHANNELS]| {
                for ch in 0..nch {
                    for sb in 0..BANDS {
                        let pb = map[sb] as usize;
                        let p = prev[ch][sb];
                        let d0 = mtx[0][ch][pb];
                        let (v, s) = match (steep, dpoints, seg) {
                            (false, 1, _) => {
                                let d = (d0 - p) / slots as f32;
                                (p + d, d)
                            }
                            (false, _, 0) => {
                                let d = (d0 - p) / ts2 as f32;
                                (p + d, d)
                            }
                            (false, _, _) => {
                                let d = (mtx[1][ch][pb] - d0) / (slots - ts2) as f32;
                                (d0 + d, d)
                            }
                            (true, _, 0) => (p, 0.0),
                            (true, 1, _) | (true, _, 1) => (d0, 0.0),
                            (true, _, _) => (mtx[1][ch][pb], 0.0),
                        };
                        cur[ch][sb] = v;
                        step[ch][sb] = s;
                    }
                }
            };
            let mut seg = 0;
            set(0, cur, step, prev);
            for ts in 0..slots {
                while seg + 1 < 3 && ts >= starts[seg + 1] {
                    seg += 1;
                    set(seg, cur, step, prev);
                }
                let zs = &mut zo[ts * BANDS..(ts + 1) * BANDS];
                for ch in 0..nch {
                    let xs = &x[ch][ts * BANDS..(ts + 1) * BANDS];
                    for (((z, x), g), s) in zs.iter_mut().zip(xs).zip(cur[ch].iter_mut()).zip(&step[ch]) {
                        *z += x * *g;
                        *g += s;
                    }
                }
            }
            for ch in 0..nch {
                for sb in 0..BANDS {
                    prev[ch][sb] = mtx[dpoints - 1][ch][map[sb] as usize];
                }
            }
        }
    }

    /// Vectorized, the upmix sums in the same order: the same bits as the scalar loop,
    /// whatever the output held before, over every interpolation, a splice and an
    /// object without side information.
    #[test]
    fn vectorized_upmix_is_bit_identical_to_the_scalar_loop() {
        let mut s = 21u32;
        let mut rnd = || {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            (s >> 8) as f32 / (1 << 24) as f32 - 0.5
        };
        let cases = [(false, 1, [0, 0]), (false, 2, [0, 0]), (true, 1, [5, 0]), (true, 2, [3, 17]), (true, 2, [30, 31]), (true, 2, [9, 4])];
        for slots in [8, 16, 24] {
            for nch in [5, 7] {
                let (mut up, mut reference) = (Upmix::default(), Upmix::default());
                for frame in 0..6u16 {
                    let x: Vec<Vec<Complex32>> =
                        (0..7).map(|_| (0..slots * BANDS).map(|_| Complex32::new(rnd() * 1e3, rnd() * 1e-3)).collect()).collect();
                    let mut objects = Vec::new();
                    for k in 0..MAX_OBJECTS {
                        let (steep, dpoints, offset_ts) = cases[(k + frame as usize) % cases.len()];
                        let mut mtx = [[[0f32; MAX_BANDS]; MAX_CHANNELS]; 2];
                        for m in mtx.iter_mut().take(dpoints) {
                            m.iter_mut().flatten().for_each(|v| *v = rnd() * 4.0);
                        }
                        let bands = NUM_BANDS[(k * 3 + frame as usize) % 8];
                        let present = (k + frame as usize) % 7 != 3;
                        objects.push(Object { present, bands, steep, dpoints, offset_ts, mtx, ..Default::default() });
                    }
                    // frame 4 does not follow on from 3: a splice
                    let seq_count = if frame == 4 { 100 } else { frame + 1 };
                    let joc = Joc { dmx_config: if nch == 5 { 0 } else { 1 }, channels: nch, objects, seq_count, ..Default::default() };
                    let mut z = vec![vec![Complex32::new(f32::NAN, 7.0); slots * BANDS]; MAX_OBJECTS];
                    let mut rz = vec![vec![Complex32::new(-3.0, f32::INFINITY); slots * BANDS]; MAX_OBJECTS];
                    up.apply(&joc, &x, slots, &mut z);
                    apply_scalar(&mut reference, &joc, &x, slots, &mut rz);
                    for (o, (a, b)) in z.iter().zip(&rz).enumerate() {
                        let same = a.iter().zip(b).all(|(a, b)| a.re.to_bits() == b.re.to_bits() && a.im.to_bits() == b.im.to_bits());
                        assert!(same, "slots {slots}, {nch} channels, frame {frame}, object {o}");
                    }
                    assert_eq!(up.splices, reference.splices);
                }
            }
        }
    }

    /// Every leaf of every tree is reachable and the trees decode what they encode.
    #[test]
    fn huffman_trees_are_complete() {
        for (tree, values) in [
            (&tables::COARSE_GENERIC[..], 96),
            (&tables::FINE_GENERIC[..], 192),
            (&tables::COARSE_COEFF_SPARSE[..], 96),
            (&tables::FINE_COEFF_SPARSE[..], 192),
            (&tables::POS_INDEX_5CH[..], 5),
            (&tables::POS_INDEX_7CH[..], 7),
        ] {
            let mut seen = vec![false; values];
            for n in tree.iter().flatten() {
                if *n <= 0 {
                    seen[(-n - 1) as usize] = true;
                }
            }
            assert!(seen.iter().all(|s| *s), "tree of {values}");
            assert_eq!(tree.len(), values - 1);
        }
    }

    /// The code of `value` in a Huffman tree, as bits.
    fn code(tree: &[[i16; 2]], value: u32) -> Vec<u8> {
        fn walk(tree: &[[i16; 2]], node: usize, value: u32, path: &mut Vec<u8>) -> bool {
            for bit in 0..2 {
                path.push(bit as u8);
                let next = tree[node][bit];
                if (next <= 0 && (-next - 1) as u32 == value) || (next > 0 && walk(tree, next as usize, value, path)) {
                    return true;
                }
                path.pop();
            }
            false
        }
        let mut path = Vec::new();
        assert!(walk(tree, 0, value, &mut path));
        path
    }

    /// A sparse coarse object, one band, coding channel `ch` only with delta `v`.
    pub fn sparse(ch: u64, v: u32) -> Vec<u8> {
        sparse_at(ch, v, 1)
    }

    /// The same, at frame `seq` of its sequence (joc_seq_count).
    pub fn sparse_at(ch: u64, v: u32, seq: u64) -> Vec<u8> {
        let mut w = crate::eac3::emdf::tests::Writer::default();
        w.put(3, 0); // dmx_config: 5 channels
        w.put(6, 0); // one object
        w.put(3, 0);
        w.put(3, 4);
        w.put(5, 0);
        w.put(10, seq);
        w.put(1, 1); // present
        w.put(3, 0); // one band
        w.put(1, 1); // sparse
        w.put(1, 0); // coarse
        w.put(1, 0); // smooth
        w.put(1, 0); // one data point
        w.put(3, ch);
        for b in code(&tables::COARSE_COEFF_SPARSE, v) {
            w.put(1, b as u64);
        }
        w.put(16, 0);
        w.bytes
    }

    /// The channels a sparse row does not code are left out of the object (0), not
    /// sent at two steps (0.4) as the pseudocode's offset alone would have it.
    #[test]
    fn a_sparse_rows_other_channels_are_left_out() {
        let j = Joc::parse(&sparse(2, 10)).unwrap();
        let m = &j.objects[0].mtx[0];
        assert!((0..5).filter(|&c| c != 2).all(|c| m[c][0] == 0.0), "{:?}", m.iter().map(|r| r[0]).collect::<Vec<_>>());
        assert!(m[2][0] != 0.0);
        let literal = Joc::parse_reading(&sparse(2, 10), Sparse::Literal).unwrap();
        assert!((literal.objects[0].mtx[0][0][0] - 0.4).abs() < 0.001);
    }
}
