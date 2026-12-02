// SPDX-License-Identifier: LGPL-2.1-or-later
// Added 2026-11 by the bitstream-decoders contributors: see VENDORED.md.
//
// The fixed-point QMF synthesis of `synth.rs` written with NEON intrinsics
// (aarch64). Same integer arithmetic, value for value: every 64-bit product
// is a widening multiply-accumulate (`smlal`), every rounding shift keeps
// the low 32 bits the scalar code keeps, every clip is the scalar clip.
// `synth.rs` holds the reference and the tests that both produce identical
// samples. The structure follows the scalar code stage by stage (not the
// AVX2 file's transposed one): the delay line keeps the scalar bank's ring
// layout, so `ChannelSynth::memory` reads a NEON channel as a baseline one.
//
// No float is reassociated: the LFE float filter adds the products tap by
// tap in the scalar order, and uses separate multiply and add (never a
// fused multiply-add), so its bits are the scalar ones.

use std::arch::aarch64::*;

use super::core::DCA_LFE_HISTORY;
use super::synth::{DCT_A, DCT_B, MOD_A, MOD_B, MOD_C, MOD64_A, MOD64_B, MOD64_C};
use super::tables::{LFE_FIR_64_FIXED, LFE_FIR_64_FLOAT};

// ───────────────────────────── small helpers ─────────────────────────────

/// Four values of `p` from `i`.
#[inline(always)]
fn ld(p: &[i32], i: usize) -> int32x4_t {
    assert!(i + 4 <= p.len());
    // SAFETY: four values from `i` lie within `p`.
    unsafe { vld1q_s32(p.as_ptr().add(i)) }
}

/// Four values to `p` at `i`.
#[inline(always)]
fn st(p: &mut [i32], i: usize, v: int32x4_t) {
    assert!(i + 4 <= p.len());
    // SAFETY: four values from `i` lie within `p`.
    unsafe { vst1q_s32(p.as_mut_ptr().add(i), v) }
}

/// The scalar `clip23` on four values.
#[inline(always)]
fn clip23(v: int32x4_t) -> int32x4_t {
    // SAFETY: register operations only (NEON is baseline on aarch64).
    unsafe { vminq_s32(vmaxq_s32(v, vdupq_n_s32(-(1 << 23))), vdupq_n_s32((1 << 23) - 1)) }
}

/// `clip23` on every value of `p` (a multiple of four of them).
#[inline(always)]
fn clip_all(p: &mut [i32]) {
    assert!(p.len() % 4 == 0);
    for i in (0..p.len()).step_by(4) {
        let v = clip23(ld(p, i));
        st(p, i, v);
    }
}

/// The four values reversed.
#[inline(always)]
fn rev4(v: int32x4_t) -> int32x4_t {
    // SAFETY: register operations only.
    unsafe {
        // [a b c d] -> [b a d c] -> [d c b a]
        let r = vrev64q_s32(v);
        vextq_s32::<2>(r, r)
    }
}

/// The scalar `mul23` on four values: `(c * x + 2^22) >> 23`, low 32 bits.
#[inline(always)]
fn mul23(c: int32x4_t, x: int32x4_t) -> int32x4_t {
    // SAFETY: register operations only.
    unsafe {
        let round = vdupq_n_s64(1 << 22);
        let lo = vaddq_s64(vmull_s32(vget_low_s32(c), vget_low_s32(x)), round);
        let hi = vaddq_s64(vmull_high_s32(c, x), round);
        vshrn_high_n_s64::<23>(vshrn_n_s64::<23>(lo), hi)
    }
}

/// Two rounded 64-bit sums per half as four 32-bit values: `(sum + 2^22) >> 23`.
#[inline(always)]
fn norm23_pack(lo: int64x2_t, hi: int64x2_t) -> int32x4_t {
    // SAFETY: register operations only.
    unsafe {
        let round = vdupq_n_s64(1 << 22);
        vshrn_high_n_s64::<23>(vshrn_n_s64::<23>(vaddq_s64(lo, round)), vaddq_s64(hi, round))
    }
}

// ───────────────────────────── the transforms ────────────────────────────

/// `DCT_A` and `DCT_B` by column: `[j][i]`, the weights input `j` carries
/// into the eight outputs.
struct Columns<const N: usize>([[i32; 8]; N]);

const fn columns<const N: usize>(rows: &[[i32; N]; 8]) -> Columns<N> {
    let mut cols = [[0i32; 8]; N];
    let mut j = 0;
    while j < N {
        let mut i = 0;
        while i < 8 {
            cols[j][i] = rows[i][j];
            i += 1;
        }
        j += 1;
    }
    Columns(cols)
}

static DCT_A_COLS: Columns<8> = columns(&DCT_A);
static DCT_B_COLS: Columns<7> = columns(&DCT_B);

/// The eight sums `first[i] + sum_j cols[j][i] * input[j]`, the 64-bit
/// accumulators (outputs 0..2, 2..4, 4..6, 6..8) rounded and shifted down.
#[inline(always)]
fn dct8<const N: usize>(cols: &Columns<N>, input: &[i32], first: i64, out: &mut [i32]) {
    assert!(input.len() >= N && out.len() >= 8);
    // SAFETY: register operations and loads of eight values per column.
    unsafe {
        let mut acc = [vdupq_n_s64(first); 4];
        for (col, &x) in cols.0.iter().zip(input) {
            let v = vdupq_n_s32(x);
            let w0 = vld1q_s32(col.as_ptr());
            let w1 = vld1q_s32(col.as_ptr().add(4));
            acc[0] = vmlal_s32(acc[0], vget_low_s32(w0), vget_low_s32(v));
            acc[1] = vmlal_high_s32(acc[1], w0, v);
            acc[2] = vmlal_s32(acc[2], vget_low_s32(w1), vget_low_s32(v));
            acc[3] = vmlal_high_s32(acc[3], w1, v);
        }
        st(out, 0, norm23_pack(acc[0], acc[1]));
        st(out, 4, norm23_pack(acc[2], acc[3]));
    }
}

/// `dct_a`: eight values in, eight out.
#[inline(always)]
fn dct_a(input: &[i32], out: &mut [i32]) {
    dct8(&DCT_A_COLS, input, 0, out);
}

/// `dct_b`: every output starts from `input[0] << 23`, then seven weights.
#[inline(always)]
fn dct_b(input: &[i32], out: &mut [i32]) {
    dct8(&DCT_B_COLS, &input[1..], (input[0] as i64) << 23, out);
}

/// `sum_a`: `out[i] = in[2i] + in[2i + 1]`, `len` outputs (a multiple of 4).
#[inline(always)]
fn sum_a(input: &[i32], out: &mut [i32], len: usize) {
    assert!(len % 4 == 0 && input.len() >= 2 * len && out.len() >= len);
    for i in (0..len).step_by(4) {
        // SAFETY: eight values from `2 i`, within `input`.
        unsafe {
            let p = vld2q_s32(input.as_ptr().add(2 * i));
            st(out, i, vaddq_s32(p.0, p.1));
        }
    }
}

/// `sum_b`: `out[0] = in[0]`, `out[i] = in[2i] + in[2i - 1]`.
#[inline(always)]
fn sum_b(input: &[i32], out: &mut [i32], len: usize) {
    assert!(len % 4 == 0 && len >= 8 && input.len() >= 2 * len && out.len() >= len);
    out[0] = input[0];
    for i in 1..4 {
        out[i] = input[2 * i] + input[2 * i - 1];
    }
    for i in (4..len).step_by(4) {
        // SAFETY: eight values from `2 i - 1`, within `input`.
        unsafe {
            let p = vld2q_s32(input.as_ptr().add(2 * i - 1));
            // .0 = in[2i - 1 + 2l], .1 = in[2i + 2l]
            st(out, i, vaddq_s32(p.0, p.1));
        }
    }
}

/// `sum_c`: `out[i] = in[2i]`.
#[inline(always)]
fn sum_c(input: &[i32], out: &mut [i32], len: usize) {
    assert!(len % 4 == 0 && input.len() >= 2 * len && out.len() >= len);
    for i in (0..len).step_by(4) {
        // SAFETY: eight values from `2 i`, within `input`.
        unsafe {
            let p = vld2q_s32(input.as_ptr().add(2 * i));
            st(out, i, p.0);
        }
    }
}

/// `sum_d`: `out[0] = in[1]`, `out[i] = in[2i - 1] + in[2i + 1]`.
#[inline(always)]
fn sum_d(input: &[i32], out: &mut [i32], len: usize) {
    assert!(len % 4 == 0 && len >= 8 && input.len() >= 2 * len && out.len() >= len);
    out[0] = input[1];
    for i in 1..4 {
        out[i] = input[2 * i - 1] + input[2 * i + 1];
    }
    for i in (4..len).step_by(4) {
        // SAFETY: eight values from `2 i - 2` and from `2 i`, within `input`.
        unsafe {
            let before = vld2q_s32(input.as_ptr().add(2 * i - 2));
            let now = vld2q_s32(input.as_ptr().add(2 * i));
            // .1 of the first = in[2i - 1 + 2l]; .1 of the second = in[2i + 1 + 2l]
            st(out, i, vaddq_s32(before.1, now.1));
        }
    }
}

/// `mod_a` / `mod_c` / `mod64_a` / `mod64_c` for half-size `h`: `2h` values
/// in, `2h` out, `coeff` of `2h`.
#[inline(always)]
fn mod_a(coeff: &[i32], input: &[i32], out: &mut [i32], h: usize) {
    assert!(h % 4 == 0 && coeff.len() >= 2 * h && input.len() >= 2 * h && out.len() >= 2 * h);
    // SAFETY: register operations only.
    unsafe {
        for q in (0..h).step_by(4) {
            let s = vaddq_s32(ld(input, q), ld(input, h + q));
            st(out, q, mul23(ld(coeff, q), s));
            // out[h + m] = mul23(coeff[h + m], in[h - 1 - m] - in[2h - 1 - m]),
            // m = q + l: the ascending loads from h - 4 - q run backwards.
            let d = vsubq_s32(ld(input, h - 4 - q), ld(input, 2 * h - 4 - q));
            st(out, h + q, mul23(ld(coeff, h + q), rev4(d)));
        }
    }
}

/// `mod_b` / `mod64_b` for half-size `h`: `2h` values in (`input` is left
/// alone, its upper half scaled on the way), `2h` out, `coeff` of `h`.
#[inline(always)]
fn mod_b(coeff: &[i32], input: &[i32], out: &mut [i32], h: usize) {
    assert!(h % 4 == 0 && h <= 16 && coeff.len() >= h && input.len() >= 2 * h && out.len() >= 2 * h);
    let mut scaled = [0i32; 16];
    for q in (0..h).step_by(4) {
        let v = mul23(ld(coeff, q), ld(input, h + q));
        st(&mut scaled, q, v);
    }
    for q in (0..h).step_by(4) {
        // SAFETY: register operations only.
        unsafe {
            st(out, q, vaddq_s32(ld(input, q), ld(&scaled, q)));
            let d = vsubq_s32(ld(input, h - 4 - q), ld(&scaled, h - 4 - q));
            st(out, h + q, rev4(d));
        }
    }
}

/// The scalar prescale: `out = (input + round) >> shift` where the shift is 2
/// when the sum of magnitudes passes 2^22, else 0. Returns the shift.
#[inline(always)]
fn prescale(input: &[i32], out: &mut [i32]) -> i32 {
    assert!(input.len() % 4 == 0 && out.len() >= input.len());
    // SAFETY: register operations only.
    unsafe {
        let mut acc = vdupq_n_u64(0);
        for i in (0..input.len()).step_by(4) {
            // |i32::MIN| = 2^31 reads right as unsigned.
            let abs = vreinterpretq_u32_s32(vabsq_s32(ld(input, i)));
            acc = vpadalq_u32(acc, abs);
        }
        let mag = vaddvq_u64(acc);
        let shift: i32 = if mag > 0x40_0000 { 2 } else { 0 };
        let round = vdupq_n_s32(if shift > 0 { 1 << (shift - 1) } else { 0 });
        let down = vdupq_n_s32(-shift);
        for i in (0..input.len()).step_by(4) {
            st(out, i, vshlq_s32(vaddq_s32(ld(input, i), round), down));
        }
        shift
    }
}

/// The last stage of both transforms, the shift taken at the start given
/// back and the two halves folded: `out[i] = clip(b[i] - b[2h - 1 - i])`,
/// `out[h + i] = clip(b[i] + b[2h - 1 - i])`.
#[inline(always)]
fn finish(b: &[i32], shift: i32, out: &mut [i32], h: usize) {
    assert!(h % 4 == 0 && b.len() >= 2 * h && out.len() >= 2 * h);
    // SAFETY: register operations only.
    unsafe {
        let up = vdupq_n_s32(shift);
        for q in (0..h).step_by(4) {
            let x = clip23(vshlq_s32(ld(b, q), up));
            let y = rev4(clip23(vshlq_s32(ld(b, 2 * h - 4 - q), up)));
            st(out, q, clip23(vsubq_s32(x, y)));
            st(out, h + q, clip23(vaddq_s32(x, y)));
        }
    }
}

/// `imdct_half_32`.
pub(super) fn imdct_half_32(output: &mut [i32; 32], input: &[i32; 32]) {
    let mut buf_a = [0i32; 32];
    let mut buf_b = [0i32; 32];

    let shift = prescale(input, &mut buf_a);

    let tmp = buf_a;
    sum_a(&tmp, &mut buf_b[0..], 16);
    sum_b(&tmp, &mut buf_b[16..], 16);
    clip_all(&mut buf_b);

    let tmp = buf_b;
    sum_a(&tmp[0..], &mut buf_a[0..], 8);
    sum_b(&tmp[0..], &mut buf_a[8..], 8);
    sum_c(&tmp[16..], &mut buf_a[16..], 8);
    sum_d(&tmp[16..], &mut buf_a[24..], 8);
    clip_all(&mut buf_a);

    let tmp = buf_a;
    dct_a(&tmp[0..], &mut buf_b[0..]);
    dct_b(&tmp[8..], &mut buf_b[8..]);
    dct_b(&tmp[16..], &mut buf_b[16..]);
    dct_b(&tmp[24..], &mut buf_b[24..]);
    clip_all(&mut buf_b);

    let tmp = buf_b;
    mod_a(&MOD_A, &tmp[0..16], &mut buf_a[0..16], 8);
    mod_b(&MOD_B, &tmp[16..32], &mut buf_a[16..32], 8);
    clip_all(&mut buf_a);

    mod_a(&MOD_C, &buf_a, &mut buf_b, 16);

    finish(&buf_b, shift, output, 16);
}

/// `imdct_half_64`.
pub(super) fn imdct_half_64(output: &mut [i32; 64], input: &[i32; 64]) {
    let mut buf_a = [0i32; 64];
    let mut buf_b = [0i32; 64];

    let shift = prescale(input, &mut buf_a);

    let tmp = buf_a;
    sum_a(&tmp, &mut buf_b[0..], 32);
    sum_b(&tmp, &mut buf_b[32..], 32);
    clip_all(&mut buf_b);

    let tmp = buf_b;
    sum_a(&tmp[0..], &mut buf_a[0..], 16);
    sum_b(&tmp[0..], &mut buf_a[16..], 16);
    sum_c(&tmp[32..], &mut buf_a[32..], 16);
    sum_d(&tmp[32..], &mut buf_a[48..], 16);
    clip_all(&mut buf_a);

    let tmp = buf_a;
    sum_a(&tmp[0..], &mut buf_b[0..], 8);
    sum_b(&tmp[0..], &mut buf_b[8..], 8);
    sum_c(&tmp[16..], &mut buf_b[16..], 8);
    sum_d(&tmp[16..], &mut buf_b[24..], 8);
    sum_c(&tmp[32..], &mut buf_b[32..], 8);
    sum_d(&tmp[32..], &mut buf_b[40..], 8);
    sum_c(&tmp[48..], &mut buf_b[48..], 8);
    sum_d(&tmp[48..], &mut buf_b[56..], 8);
    clip_all(&mut buf_b);

    let tmp = buf_b;
    dct_a(&tmp[0..], &mut buf_a[0..]);
    for k in 1..8 {
        dct_b(&tmp[8 * k..], &mut buf_a[8 * k..]);
    }
    clip_all(&mut buf_a);

    let tmp = buf_a;
    mod_a(&MOD_A, &tmp[0..16], &mut buf_b[0..16], 8);
    mod_b(&MOD_B, &tmp[16..32], &mut buf_b[16..32], 8);
    mod_b(&MOD_B, &tmp[32..48], &mut buf_b[32..48], 8);
    mod_b(&MOD_B, &tmp[48..64], &mut buf_b[48..64], 8);
    clip_all(&mut buf_b);

    let tmp = buf_b;
    mod_a(&MOD64_A, &tmp[0..32], &mut buf_a[0..32], 16);
    mod_b(&MOD64_B, &tmp[32..64], &mut buf_a[32..64], 16);
    clip_all(&mut buf_a);

    mod_a(&MOD64_C, &buf_a, &mut buf_b, 32);

    finish(&buf_b, shift, output, 32);
}

// ─────────────────────────────── the window ──────────────────────────────

/// Eight values of `p` from `i` ascending, as two vectors.
#[inline(always)]
fn ld8(p: &[i32], i: usize) -> [int32x4_t; 2] {
    [ld(p, i), ld(p, i + 4)]
}

/// Eight values of `p` from `i`, in reverse order.
#[inline(always)]
fn ld8_rev(p: &[i32], i: usize) -> [int32x4_t; 2] {
    [rev4(ld(p, i + 4)), rev4(ld(p, i))]
}

/// `acc += w * h` for eight lanes held as four `int64x2_t` (lanes 0-1, 2-3
/// of the first vector, then of the second).
#[inline(always)]
fn mac8(acc: &mut [int64x2_t; 4], w: [int32x4_t; 2], h: [int32x4_t; 2]) {
    // SAFETY: register operations only.
    unsafe {
        acc[0] = vmlal_s32(acc[0], vget_low_s32(w[0]), vget_low_s32(h[0]));
        acc[1] = vmlal_high_s32(acc[1], w[0], h[0]);
        acc[2] = vmlal_s32(acc[2], vget_low_s32(w[1]), vget_low_s32(h[1]));
        acc[3] = vmlal_high_s32(acc[3], w[1], h[1]);
    }
}

/// Eight values widened and shifted up: `x << bits` as four `int64x2_t`.
#[inline(always)]
fn widen_shifted(x: [int32x4_t; 2], up: int64x2_t) -> [int64x2_t; 4] {
    // SAFETY: register operations only.
    unsafe {
        [
            vshlq_s64(vmovl_s32(vget_low_s32(x[0])), up),
            vshlq_s64(vmovl_high_s32(x[0]), up),
            vshlq_s64(vmovl_s32(vget_low_s32(x[1])), up),
            vshlq_s64(vmovl_high_s32(x[1]), up),
        ]
    }
}

/// Four `int64x2_t` rounded, shifted down by `bits` and narrowed to eight
/// 32-bit values: `(sum + 2^(bits - 1)) >> bits`, low 32 bits.
#[inline(always)]
fn narrow8(acc: [int64x2_t; 4], round: int64x2_t, down: int64x2_t) -> [int32x4_t; 2] {
    // SAFETY: register operations only.
    unsafe {
        let n = |x: int64x2_t| vmovn_s64(vshlq_s64(vaddq_s64(x, round), down));
        [
            vcombine_s32(n(acc[0]), n(acc[1])),
            vcombine_s32(n(acc[2]), n(acc[3])),
        ]
    }
}

/// The window of `synth_filter` / `synth_filter_64` for half-size `HN`
/// (16 or 32): `window` the bank's `32 * HN` coefficients, `hist` the
/// contiguous run of the delay line (`32 * HN` values), `hist2` the overlap
/// of the previous block (first `2 * HN` values used), `out` receives `2 *
/// HN` samples. The rounding shift is 21 for 16, 20 for 32, as the scalar
/// bank's. Eight outputs of each of the four sums (a, b, c, d) at a time,
/// 16 accumulators.
pub(super) fn window<const HN: usize>(
    window: &[i32],
    hist: &[i32],
    hist2: &mut [i32; 64],
    out: &mut [i32],
) {
    assert!(HN == 16 || HN == 32);
    assert!(window.len() == 32 * HN && hist.len() == 32 * HN && out.len() == 2 * HN);
    let bits: i64 = if HN == 16 { 21 } else { 20 };
    // SAFETY: register operations only.
    unsafe {
        let up = vdupq_n_s64(bits);
        let down = vdupq_n_s64(-bits);
        let round = vdupq_n_s64(1 << (bits - 1));
        for i0 in (0..HN).step_by(8) {
            // a[i] = hist2[i] << bits, b[i] = hist2[i + HN] << bits, c = d = 0.
            let mut a = widen_shifted(ld8(hist2, i0), up);
            let mut b = widen_shifted(ld8(hist2, HN + i0), up);
            let mut c = [vdupq_n_s64(0); 4];
            let mut d = [vdupq_n_s64(0); 4];
            for j in 0..8 {
                let base = j * 4 * HN;
                // a[i] += w[i] h[i]; b[i] += w[i + HN] h[HN - 1 - i];
                // c[i] += w[i + 2HN] h[HN + i]; d[i] += w[i + 3HN] h[2HN - 1 - i]
                mac8(&mut a, ld8(window, base + i0), ld8(hist, base + i0));
                mac8(&mut b, ld8(window, base + HN + i0), ld8_rev(hist, base + HN - 8 - i0));
                mac8(&mut c, ld8(window, base + 2 * HN + i0), ld8(hist, base + HN + i0));
                mac8(&mut d, ld8(window, base + 3 * HN + i0), ld8_rev(hist, base + 2 * HN - 8 - i0));
            }
            let a = narrow8(a, round, down);
            let b = narrow8(b, round, down);
            let c = narrow8(c, round, down);
            let d = narrow8(d, round, down);
            for k in 0..2 {
                st(out, i0 + 4 * k, clip23(a[k]));
                st(out, HN + i0 + 4 * k, clip23(b[k]));
                st(hist2, i0 + 4 * k, c[k]);
                st(hist2, HN + i0 + 4 * k, d[k]);
            }
        }
    }
}

// ───────────────────────────────── the LFE ───────────────────────────────

/// The LFE interpolation filter by tap: `[half][k][j]` is the weight sample
/// `k` (counted back from the newest) carries into output `j` of the first
/// or second half of the 64 outputs an LFE sample expands to.
struct LfeTaps<T>([[[T; 32]; 8]; 2]);

static LFE_TAPS_FIXED: LfeTaps<i32> = {
    let mut taps = [[[0i32; 32]; 8]; 2];
    let mut k = 0;
    while k < 8 {
        let mut j = 0;
        while j < 32 {
            taps[0][k][j] = LFE_FIR_64_FIXED[j * 8 + k];
            taps[1][k][j] = LFE_FIR_64_FIXED[255 - j * 8 - k];
            j += 1;
        }
        k += 1;
    }
    LfeTaps(taps)
};

static LFE_TAPS_FLOAT: LfeTaps<f32> = {
    let mut taps = [[[0f32; 32]; 8]; 2];
    let mut k = 0;
    while k < 8 {
        let mut j = 0;
        while j < 32 {
            taps[0][k][j] = LFE_FIR_64_FLOAT[j * 8 + k];
            taps[1][k][j] = LFE_FIR_64_FLOAT[255 - j * 8 - k];
            j += 1;
        }
        k += 1;
    }
    LfeTaps(taps)
};

/// `lfe_fir_fixed`: `lfe` holds `DCA_LFE_HISTORY` samples of history then one
/// sample per 64 of `pcm`; each expands to 64 outputs, a weighted sum of it
/// and the 7 before it.
pub(super) fn lfe_fixed(lfe: &[i32], pcm: &mut [i32]) {
    assert!(pcm.len() % 64 == 0 && lfe.len() >= DCA_LFE_HISTORY + pcm.len() / 64);
    for (i, out) in pcm.chunks_exact_mut(64).enumerate() {
        let center = DCA_LFE_HISTORY + i;
        // SAFETY: register operations and loads of four taps within a row.
        unsafe {
            for (half, taps) in LFE_TAPS_FIXED.0.iter().enumerate() {
                for j in (0..32).step_by(8) {
                    let mut acc = [vdupq_n_s64(0); 4];
                    for (k, row) in taps.iter().enumerate() {
                        let s = vdupq_n_s32(lfe[center - k]);
                        let w0 = vld1q_s32(row.as_ptr().add(j));
                        let w1 = vld1q_s32(row.as_ptr().add(j + 4));
                        acc[0] = vmlal_s32(acc[0], vget_low_s32(w0), vget_low_s32(s));
                        acc[1] = vmlal_high_s32(acc[1], w0, s);
                        acc[2] = vmlal_s32(acc[2], vget_low_s32(w1), vget_low_s32(s));
                        acc[3] = vmlal_high_s32(acc[3], w1, s);
                    }
                    st(out, half * 32 + j, clip23(norm23_pack(acc[0], acc[1])));
                    st(out, half * 32 + j + 4, clip23(norm23_pack(acc[2], acc[3])));
                }
            }
        }
    }
}

/// `lfe_fir_float`, as [`lfe_fixed`] but in single precision: each output is
/// summed tap by tap in the scalar order, from zero, with a separate
/// multiply and add (no fused multiply-add), so the samples are the same
/// bits.
pub(super) fn lfe_float(lfe: &[i32], pcm: &mut [f32]) {
    assert!(pcm.len() % 64 == 0 && lfe.len() >= DCA_LFE_HISTORY + pcm.len() / 64);
    for (i, out) in pcm.chunks_exact_mut(64).enumerate() {
        let center = DCA_LFE_HISTORY + i;
        // SAFETY: register operations, loads of four taps within a row and
        // stores of four values within `out`.
        unsafe {
            for (half, taps) in LFE_TAPS_FLOAT.0.iter().enumerate() {
                for j in (0..32).step_by(4) {
                    let mut sum = vdupq_n_f32(0.0);
                    for (k, row) in taps.iter().enumerate() {
                        let s = vdupq_n_f32(lfe[center - k] as f32);
                        let w = vld1q_f32(row.as_ptr().add(j));
                        sum = vaddq_f32(sum, vmulq_f32(w, s));
                    }
                    vst1q_f32(out.as_mut_ptr().add(half * 32 + j), sum);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcg(state: &mut u32, bits: u32) -> i32 {
        *state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        ((*state >> 4) & ((1 << bits) - 1)) as i32 - (1 << (bits - 1))
    }

    /// Both transforms against the scalar ones, on quiet input (no
    /// prescale), loud input (prescale), input past the 24-bit range, zeros,
    /// and full scale, with every band of the 64-band transform driven.
    #[test]
    fn transforms_match_the_scalar_ones() {
        let mut state = 4242u32;
        for round in 0..600 {
            let bits = [10, 16, 21, 24, 26][round % 5];
            let mut input: [i32; 64] = std::array::from_fn(|_| lcg(&mut state, bits));
            match round % 7 {
                5 => input = [0; 64],
                6 => input = std::array::from_fn(|i| if i % 2 == 0 { (1 << 23) - 1 } else { -(1 << 23) }),
                _ => {}
            }
            let mut expected = [0i32; 64];
            let mut out = [0i32; 64];
            super::super::synth::imdct_half_64(&mut expected, &input);
            imdct_half_64(&mut out, &input);
            assert_eq!(out, expected, "64-point, round {round}");

            let input: [i32; 32] = input[..32].try_into().unwrap();
            let mut expected = [0i32; 32];
            let mut out = [0i32; 32];
            super::super::synth::imdct_half_32(&mut expected, &input);
            imdct_half_32(&mut out, &input);
            assert_eq!(out, expected, "32-point, round {round}");
        }
    }

    /// The LFE filters against the scalar ones: same samples, in fixed point
    /// and, summed in the same order, in single precision.
    #[test]
    fn lfe_filters_match_the_scalar_ones() {
        let mut state = 31u32;
        let lfe: Vec<i32> = (0..DCA_LFE_HISTORY + 40)
            .map(|i| {
                let x = lcg(&mut state, 24);
                match i % 5 {
                    0 => x >> 9,
                    1 => (1 << 23) - 1,
                    2 => -(1 << 23),
                    _ => x,
                }
            })
            .collect();
        let mut expected = vec![0i32; 40 * 64];
        let mut out = vec![0i32; 40 * 64];
        super::super::synth::lfe_fir_fixed(&lfe, &mut expected);
        lfe_fixed(&lfe, &mut out);
        assert!(out == expected);

        let mut expected = vec![0f32; 40 * 64];
        let mut out = vec![0f32; 40 * 64];
        super::super::synth::lfe_fir_float(&lfe, &mut expected);
        lfe_float(&lfe, &mut out);
        assert!(
            out.iter().map(|x| x.to_bits()).eq(expected.iter().map(|x| x.to_bits())),
            "single-precision LFE differs"
        );
    }
}
