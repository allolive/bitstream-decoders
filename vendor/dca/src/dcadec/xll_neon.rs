// SPDX-License-Identifier: LGPL-2.1-or-later
// Added 2026-11 by the bitstream-decoders contributors: see VENDORED.md.
//
// XLL inverse adaptive prediction over four channels at once, with NEON.
//
// The AVX2 build (`xll_avx2.rs`) is the specification: a channel's
// prediction is serial (each sample needs the one before it), so four
// channels advance together, one per lane, each step's products carrying
// four channels. Here a step is two `smlal` per lag (lanes 0-1 and 2-3, the
// 32-bit samples widened to 64-bit sums as the scalar `i64` sums are) and
// the arithmetic is the scalar one, value for value: `xll.rs` holds the
// reference (`inverse_adaptive_prediction`) and the test that both produce
// identical samples.
//
// Unlike the AVX2 build this one keeps no per-frame scratch on the heap: the
// four channels are interleaved a chunk of `CHUNK` steps at a time into a
// stack buffer (with the `highest` samples before the chunk as history), run,
// and written back. A frame of 16384 samples therefore costs 4 KiB of stack,
// not 512 KiB of heap.

use std::arch::aarch64::*;

use super::xll::Group;

/// Mirrors `DCA_XLL_PRED_ORDER_MAX`.
const ORDER_MAX: usize = 16;

/// Steps run between the interleave and the write-back.
const CHUNK: usize = 256;

/// One step of the four channels: the 32-bit samples of channels 0..4.
type Step = [i32; 4];

/// `inverse_adaptive_prediction` on the two to four channels of a group:
/// all of the same length, each of an order from 1 to 16 that its samples
/// outnumber.
///
/// `prelude` is the scalar prediction: it runs each channel up to the highest
/// order of the group, from where every channel has a full history.
pub(super) fn predict_group(
    group: Group<'_, 4>,
    prelude: fn(&mut [i32], &[i32; ORDER_MAX], usize),
) {
    let Group {
        mut samples,
        coeff,
        order,
        count,
    } = group;
    assert!((2..=4).contains(&count));
    let len = samples[0].len();
    let highest = order[..count].iter().copied().max().unwrap();
    assert!(samples[..count].iter().all(|s| s.len() == len));
    assert!(order[..count].iter().all(|&order| order >= 1));
    assert!(highest <= ORDER_MAX && highest < len);

    for lane in 0..count {
        prelude(&mut samples[lane][..highest], coeff[lane], order[lane]);
    }

    // Lag `l + 1` weighs `coeff[l]`; a channel has none past its order, nor
    // has an unused lane.
    let mut taps = [[0i32; 4]; ORDER_MAX];
    for lane in 0..count {
        for (tap, &coeff) in taps.iter_mut().zip(&coeff[lane][..order[lane]]) {
            tap[lane] = coeff;
        }
    }

    // `highest` samples of history, then up to CHUNK steps.
    let mut buffer = [[0i32; 4]; ORDER_MAX + CHUNK];
    let mut at = highest;
    while at < len {
        let steps = (len - at).min(CHUNK);
        let from = at - highest;
        let total = highest + steps;
        // SAFETY: `from + total == at + steps <= len` samples of every
        // channel, and `total <= ORDER_MAX + CHUNK` steps of `buffer`.
        unsafe {
            interleave(&samples, count, from, &mut buffer[..total]);
        }
        run(highest, &mut buffer[..total], &taps);
        // SAFETY: as above; the steps written back are `highest..total`.
        unsafe {
            deinterleave(&buffer[..total], highest, &mut samples, count, from);
        }
        at += steps;
    }
}

/// `buffer[t]` takes sample `from + t` of each of the `count` channels (zero
/// for the others).
///
/// # Safety
/// Every channel holds `from + buffer.len()` samples.
unsafe fn interleave(samples: &[&mut [i32]; 4], count: usize, from: usize, buffer: &mut [Step]) {
    let len = buffer.len();
    let out = buffer.as_mut_ptr().cast::<i32>();
    let mut t = 0;
    // SAFETY: `t + 4 <= len` steps of `buffer` (4 i32 each) and samples of
    // every channel from `from`.
    unsafe {
        while t + 4 <= len {
            let load = |lane: usize| {
                if lane < count {
                    vld1q_s32(samples[lane].as_ptr().add(from + t))
                } else {
                    vdupq_n_s32(0)
                }
            };
            // Four channels' four samples each, stored as 4 steps of 4
            // channels: `vst4q` interleaves its four vectors.
            vst4q_s32(out.add(4 * t), int32x4x4_t(load(0), load(1), load(2), load(3)));
            t += 4;
        }
        while t < len {
            for lane in 0..4 {
                buffer[t][lane] = if lane < count {
                    *samples[lane].as_ptr().add(from + t)
                } else {
                    0
                };
            }
            t += 1;
        }
    }
}

/// Steps `first..buffer.len()` of the buffer go back to samples `from +
/// first..` of each of the `count` channels.
///
/// # Safety
/// Every channel holds `from + buffer.len()` samples.
unsafe fn deinterleave(
    buffer: &[Step],
    first: usize,
    samples: &mut [&mut [i32]; 4],
    count: usize,
    from: usize,
) {
    let len = buffer.len();
    let at = buffer.as_ptr().cast::<i32>();
    let mut t = first;
    // SAFETY: `t + 4 <= len` steps of `buffer` and samples of every channel.
    unsafe {
        while t + 4 <= len {
            let rows = vld4q_s32(at.add(4 * t));
            if count > 0 {
                vst1q_s32(samples[0].as_mut_ptr().add(from + t), rows.0);
            }
            if count > 1 {
                vst1q_s32(samples[1].as_mut_ptr().add(from + t), rows.1);
            }
            if count > 2 {
                vst1q_s32(samples[2].as_mut_ptr().add(from + t), rows.2);
            }
            if count > 3 {
                vst1q_s32(samples[3].as_mut_ptr().add(from + t), rows.3);
            }
            t += 4;
        }
        while t < len {
            for lane in 0..count {
                *samples[lane].as_mut_ptr().add(from + t) = buffer[t][lane];
            }
            t += 1;
        }
    }
}

/// The prediction of every order from `first` on: the buffer holds `first`
/// samples of history, then residuals.
fn run(first: usize, buffer: &mut [Step], taps: &[Step; ORDER_MAX]) {
    match first {
        1 => predict_1(buffer, taps),
        2 => predict_2(buffer, taps),
        3 => predict_3(buffer, taps),
        4 => predict_4(buffer, taps),
        5 => predict_5(buffer, taps),
        6 => predict_6(buffer, taps),
        7 => predict_7(buffer, taps),
        8 => predict_8(buffer, taps),
        9 => predict_9(buffer, taps),
        10 => predict_10(buffer, taps),
        11 => predict_11(buffer, taps),
        12 => predict_12(buffer, taps),
        13 => predict_13(buffer, taps),
        14 => predict_14(buffer, taps),
        15 => predict_15(buffer, taps),
        16 => predict_16(buffer, taps),
        _ => unreachable!("asserted by the caller"),
    }
}

/// The prediction of one order: from step `$order` on, subtract from each
/// sample the clipped prediction made from the `$order` before it, in all
/// four lanes. `$lag` lists the lags past the second: written out one by
/// one, since a loop over them is not unrolled.
macro_rules! predict {
    ($name:ident, $order:literal, [$($lag:literal)*]) => {
        fn $name(buffer: &mut [Step], taps: &[Step; ORDER_MAX]) {
            const M: usize = $order;
            let len = buffer.len();
            if len <= M {
                return;
            }
            // SAFETY: NEON is baseline on aarch64. Every `at.add(4 * i)`
            // below has `i < len`: `t - lag` with `lag <= M <= t`, and
            // `t < len`; a step is four i32.
            unsafe {
                let low = vdupq_n_s32(-(1 << 23));
                let high = vdupq_n_s32((1 << 23) - 1);
                let round = vdupq_n_s64(1 << 15);
                // `weights[lag - 1]` weighs the sample `lag` before.
                let mut weights = [vdupq_n_s32(0); ORDER_MAX];
                for (weight, tap) in weights.iter_mut().zip(taps) {
                    *weight = vld1q_s32(tap.as_ptr());
                }
                let at = buffer.as_mut_ptr().cast::<i32>();
                // The two samples before the current one stay in registers.
                let mut newest = vld1q_s32(at.add(4 * (M - 1)));
                let mut second = vld1q_s32(at.add(4 * M.saturating_sub(2)));
                for t in M..len {
                    let mut lo = round;
                    let mut hi = round;
                    $(
                        {
                            let h = vld1q_s32(at.add(4 * (t - $lag)));
                            let w = weights[$lag - 1];
                            lo = vmlal_s32(lo, vget_low_s32(w), vget_low_s32(h));
                            hi = vmlal_high_s32(hi, w, h);
                        }
                    )*
                    if M >= 2 {
                        let w = weights[1];
                        lo = vmlal_s32(lo, vget_low_s32(w), vget_low_s32(second));
                        hi = vmlal_high_s32(hi, w, second);
                    }
                    {
                        let w = weights[0];
                        lo = vmlal_s32(lo, vget_low_s32(w), vget_low_s32(newest));
                        hi = vmlal_high_s32(hi, w, newest);
                    }
                    // `norm16` keeps bits 16..48 of the rounded sum: the
                    // narrowing shift takes them as the low half of each
                    // 64-bit lane, as the scalar `as i32` does.
                    let narrow = vshrn_high_n_s64::<16>(vshrn_n_s64::<16>(lo), hi);
                    let prediction = vminq_s32(vmaxq_s32(narrow, low), high);
                    second = newest;
                    newest = vsubq_s32(vld1q_s32(at.add(4 * t)), prediction);
                    vst1q_s32(at.add(4 * t), newest);
                }
            }
        }
    };
}

predict!(predict_1, 1, []);
predict!(predict_2, 2, []);
predict!(predict_3, 3, [3]);
predict!(predict_4, 4, [4 3]);
predict!(predict_5, 5, [5 4 3]);
predict!(predict_6, 6, [6 5 4 3]);
predict!(predict_7, 7, [7 6 5 4 3]);
predict!(predict_8, 8, [8 7 6 5 4 3]);
predict!(predict_9, 9, [9 8 7 6 5 4 3]);
predict!(predict_10, 10, [10 9 8 7 6 5 4 3]);
predict!(predict_11, 11, [11 10 9 8 7 6 5 4 3]);
predict!(predict_12, 12, [12 11 10 9 8 7 6 5 4 3]);
predict!(predict_13, 13, [13 12 11 10 9 8 7 6 5 4 3]);
predict!(predict_14, 14, [14 13 12 11 10 9 8 7 6 5 4 3]);
predict!(predict_15, 15, [15 14 13 12 11 10 9 8 7 6 5 4 3]);
predict!(predict_16, 16, [16 15 14 13 12 11 10 9 8 7 6 5 4 3]);

#[cfg(test)]
mod tests {
    use super::super::xll::inverse_adaptive_prediction;
    use super::*;

    /// Groups of two to four channels of every order against the scalar
    /// prediction of each channel, on frames whose length is and is not a
    /// multiple of four or of the chunk, with residuals and coefficients
    /// large enough for the prediction to clip, and with full-scale and
    /// zero input.
    #[test]
    fn groups_match_the_scalar_prediction() {
        let mut state = 99u32;
        let mut next = |bits: u32| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            ((state >> 4) & ((1 << bits) - 1)) as i32 - (1 << (bits - 1))
        };
        for round in 0..600 {
            let count = 2 + round % 3;
            let len = [17, 64, 255, 256, 257, 512, 1030, 1999][round % 8];
            let sample_bits = [8, 16, 24, 28][(round / 8) % 4];
            let coeff_bits = [12, 17, 22][(round / 32) % 3];
            let mut orders = [0usize; 4];
            let mut coeffs = [[0i32; ORDER_MAX]; 4];
            let mut channels: [Vec<i32>; 4] = Default::default();
            for lane in 0..count {
                orders[lane] = 1 + (next(8).unsigned_abs() as usize + round + lane * 5) % 16;
                for c in &mut coeffs[lane][..orders[lane]] {
                    *c = next(coeff_bits);
                }
                channels[lane] = match (round / 7) % 6 {
                    // full scale 24-bit, alternating sign
                    4 => (0..len).map(|i| if i % 2 == 0 { (1 << 23) - 1 } else { -(1 << 23) }).collect(),
                    // silence
                    5 => vec![0; len],
                    _ => (0..len).map(|_| next(sample_bits)).collect(),
                };
            }
            let mut expected = channels.clone();
            for lane in 0..count {
                inverse_adaptive_prediction(&mut expected[lane], &coeffs[lane], orders[lane]);
            }
            let mut group = Group {
                samples: Default::default(),
                coeff: [&coeffs[0]; 4],
                order: orders,
                count,
            };
            for (lane, channel) in channels.iter_mut().enumerate().take(count) {
                group.samples[lane] = channel;
                group.coeff[lane] = &coeffs[lane];
            }
            predict_group(group, inverse_adaptive_prediction);
            assert!(channels == expected, "round {round}");
        }
    }
}
