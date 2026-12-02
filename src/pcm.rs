// SPDX-License-Identifier: LGPL-3.0-or-later
//! Sample conversions the decoders share.

/// The rate object streams (TrueHD objects, E-AC-3 JOC) run at, and the one units of time
/// are counted in where a format gives none of its own.
pub const RATE: u32 = 48_000;

/// A 24-bit sample (in the low bits of an `i32`, sign-extended from bit 23) as full scale 1.0.
pub fn s24_to_f32(v: i32) -> f32 {
    ((v << 8) >> 8) as f32 / 8_388_608.0
}
