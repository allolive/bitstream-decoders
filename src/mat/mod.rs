// SPDX-License-Identifier: LGPL-3.0-or-later
//! TrueHD over MAT (IEC 61937 data type 22), as Kodi passes it through: the 16-bit carrier
//! unwrapped into access units, and the timeline Kodi's MAT packer gave those units.
//!
//! - `carrier`: the bursts in the carrier, the MAT frames in them, and the access units in
//!   the frames' bodies, each with its place on the MAT timeline and whether units were lost
//!   before it.
//! - `timing`: what a unit's major sync says of its output timing and FIFO delay, and where a
//!   body position lies in Kodi's frame buffers.
//! - `packer`: a reference model of where Kodi's packer places each unit (what a test needs
//!   to build a capture exactly as Kodi lays it out), and the transforms tests use on units.
//! - `tracker`: from the units and a player's pause, stop and reset events, the timeline
//!   actions a player takes before decoding each unit (silence for lost units, seamless
//!   branches, the FIFO delay to wait out, where a unit's sound starts, the old units a
//!   packer carries over after a seek).
//!
//! The MAT codes are treated as opaque bytes: only their positions and their first bytes are
//! checked.

pub mod carrier;
pub mod packer;
pub mod timing;
pub mod tracker;

#[cfg(any(test, feature = "test-support"))]
pub mod testing;

pub use carrier::{Counts, Unit, Unwrapper};
pub use packer::Placement;
pub use tracker::{Host, Tracker};

/// The burst data type of a MAT frame.
pub const TYPE_MAT: u16 = 22;
/// A MAT frame's payload, bytes (Pd of its burst).
pub const MAT_LEN: usize = 61424;
/// The bursts' repetition period, bytes and 16-bit words (3840 frames of 8 channels).
pub const PERIOD_BYTES: usize = 61440;
pub const PERIOD_WORDS: usize = 30720;
/// The codes inside a MAT payload: where they are and how long.
pub const START_LEN: usize = 20;
pub const MID_POS: usize = 30708;
pub const MID_LEN: usize = 12;
pub const END_POS: usize = 61408;
pub const END_LEN: usize = 16;
/// Payload bytes left for access units once the three codes are out.
pub const BODY: usize = MAT_LEN - START_LEN - MID_LEN - END_LEN;
/// Body bytes in each half (before and after the middle code).
pub const HALF: usize = MID_POS - START_LEN;
/// Body bytes per access unit's time (24 units fill a frame), as a real.
pub const SLOT_BODY: f64 = BODY as f64 / 24.0;
/// Bytes of Kodi's frame buffer per access unit's time.
pub const SLOT_BUF: i64 = 2560;
/// Kodi's frame buffer: where the body starts (8 header + 20 start code), where the middle
/// code is, and where its 24-byte end block begins.
pub const BUF_HEAD: i64 = 28;
pub const BUF_MID: i64 = 30716;
pub const BUF_LIMIT: i64 = 61416;
/// Carrier words per access unit's time.
pub const WORDS_PER_UNIT: f64 = 1280.0;
/// What a major sync unit carries at its bytes 4..7.
pub const MAJOR_SIG: [u8; 4] = [0xf8, 0x72, 0x6f, 0xba];
/// Unconsumed body beyond this is not TrueHD: it is let go.
pub const BODY_HOLD_MAX: usize = 4 * MAT_LEN;
/// How far a unit's input timing may run ahead of its placement before units count as
/// removed, in units.
pub const LEAD_MAX: f64 = 8.0;
/// After a pause, a lead greater than this (units) is a seek.
pub const SEEK_AFTER_PAUSE: f64 = 48.0;
/// The longest gap filled with silence, units (2 s).
pub const FILL_MAX: i64 = 2400;
/// The furthest output timing may be from placement and still count units (75 ms).
pub const FIFO_UNITS_MAX: f64 = 75.0 * 1.2;
/// Units after a pause or stop that may belong to the frame Kodi was filling.
pub const CARRY_UNITS: u32 = 25;

/// The MAT codes as Kodi and FFmpeg write them.
pub const START_CODE: [u8; 20] =
    [0x07, 0x9e, 0x00, 0x03, 0x84, 0x01, 0x01, 0x01, 0x80, 0x00, 0x56, 0xa5, 0x3b, 0xf4, 0x81, 0x83, 0x49, 0x80, 0x77, 0xe0];
pub const MID_CODE: [u8; 12] = [0xc3, 0xc1, 0x42, 0x49, 0x3b, 0xfa, 0x82, 0x83, 0x49, 0x80, 0x77, 0xe0];
pub const END_CODE: [u8; 16] = [0xc3, 0xc2, 0xc0, 0xc4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x97, 0x11];

/// Bytes `at..at+2` of `b`, big-endian.
#[inline]
pub(crate) fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

/// Whether `u` carries a major sync (its bytes 4..7).
#[inline]
pub fn is_major(u: &[u8]) -> bool {
    u.get(4..8) == Some(&MAJOR_SIG[..])
}
