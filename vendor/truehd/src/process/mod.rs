// Modified 2026-10 by the bitstream-decoders contributors: see VENDORED.md.

use anyhow::{Result, bail};
use std::fmt::Display;

/// Frame extraction from audio bitstreams.
///
/// Provides the [`Extractor`](extract::Extractor) for finding sync patterns and
/// extracting individual [`Frame`](extract::Frame) objects from continuous bitstream data.
pub mod extract;

/// Frame parsing into structured access units.
///
/// Provides the [`Parser`](parse::Parser) for converting raw frames into
/// [`AccessUnit`](crate::structs::access_unit::AccessUnit) objects with parsed metadata.
pub mod parse;

/// Audio decoding to PCM samples.
///
/// Provides the [`Decoder`](decode::Decoder) for converting access units into
/// [`DecodedAccessUnit`](decode::DecodedAccessUnit) objects containing PCM audio data.
pub mod decode;

pub const EXAMPLE_DATA: &[u8] = &[
    0x01, 0x10, 0x00, 0x01, 0x00, 0x23, 0x00, 0x45, 0x00, 0x16, 0x00, 0x19, 0x00, 0x11, 0x80, 0x00,
    0xF0, 0x2A, 0xFF, 0xAC, 0xF8, 0x72, 0x6F, 0xBA, 0x00, 0x00, 0x80, 0x01, 0xB7, 0x52, 0x00, 0x00,
    0x00, 0x00, 0x80, 0x80, 0x10, 0x14, 0x03, 0x80, 0x3F, 0x1F, 0xE3, 0x07, 0xE3, 0x00, 0x52, 0x98,
    0xB0, 0x18, 0x03, 0xF0, 0xF1, 0xEA, 0x00, 0x00, 0x01, 0x10, 0x00, 0x00, 0x02, 0x09, 0x52, 0x80,
    0x00, 0x00, 0x00, 0x02, 0xB4, 0x44, 0x01, 0xE8, 0xC4, 0x40, 0x88, 0xD1, 0xFE, 0x91, 0x00, 0x63,
    0x03, 0xE9, 0x18, 0x33, 0x86, 0x20, 0x68, 0xFF, 0xCB, 0x6E, 0xDB, 0x6D, 0xB6, 0xDB, 0x6D, 0xB7,
    0x80, 0x00, 0x64, 0xF9, 0x50, 0x0A, 0x00, 0x00, 0x70, 0x07, 0x91, 0x40, 0x48, 0x00, 0x11, 0x3D,
    0xDB, 0xEF, 0xF3, 0xDE, 0xD0, 0x00, 0xD5, 0x04,
];

/// One access unit of an FBB (Meridian / DVD-Audio) stream, six-channel independent with a
/// two-channel downmix. Regression fixture for reading FBB at all, which bailed with
/// `unimplemented!` until 0.6.4.
pub const EXAMPLE_DATA_FBB: &[u8] = &[
    0xF0, 0xF1, 0xF1, 0xFD, 0xF8, 0x72, 0x6F, 0xBB, 0x22, 0x00, 0x00, 0x11, 0xB7, 0x52, 0x40, 0x00,
    0x00, 0x00, 0x82, 0xA1, 0x20, 0x0D, 0x56, 0x3F, 0x00, 0x00, 0x80, 0x80, 0x00, 0x00, 0xA7, 0x63,
    0x30, 0x45, 0x20, 0xDF, 0xF1, 0xEA, 0x00, 0x00, 0x01, 0x10, 0x00, 0x00, 0x02, 0x12, 0xB5, 0x80,
    0x00, 0x00, 0x00, 0x02, 0x16, 0x48, 0x79, 0xD3, 0xC4, 0xDE, 0x6F, 0x81, 0xCE, 0x17, 0xE4, 0x11,
    0x44, 0x21, 0x84, 0x80, 0x09, 0x25, 0x80, 0x00, 0x1F, 0xFF, 0x7A, 0xB9, 0xAE, 0xDB, 0xB2, 0xCB,
    0x9D, 0xE5, 0xBB, 0xDA, 0x0B, 0xA2, 0x24, 0xDA, 0x45, 0xD4, 0xE8, 0xDF, 0x1A, 0x1D, 0x3E, 0xF2,
    0x5F, 0xCC, 0x4C, 0xE4, 0xC5, 0x18, 0x30, 0xCA, 0x2A, 0x81, 0x7D, 0x89, 0x10, 0x0C, 0xF6, 0x01,
    0x7F, 0xC6, 0x80, 0x50, 0x7F, 0xED, 0x1D, 0x3F, 0x85, 0x30, 0x5F, 0xFE, 0xA1, 0x73, 0xD8, 0x05,
    0xFE, 0xDA, 0x01, 0xB1, 0xFF, 0x80, 0x13, 0x73, 0x7E, 0xAD, 0xDE, 0x21, 0xD2, 0x87, 0x64, 0x65,
    0xB4, 0xAA, 0x55, 0xA2, 0x14, 0xA4, 0xF5, 0x31, 0x60, 0xD2, 0x68, 0x33, 0x96, 0x09, 0x07, 0x52,
    0xB9, 0x90, 0xAE, 0x95, 0x31, 0x1D, 0xD4, 0x48, 0x56, 0x8A, 0xD6, 0x00, 0xE6, 0xC4, 0xF1, 0xEA,
    0x00, 0x00, 0x25, 0x50, 0x00, 0x00, 0x04, 0x14, 0xB5, 0x80, 0x00, 0x00, 0x00, 0x02, 0x10, 0x62,
    0x0A, 0xCE, 0x58, 0xD9, 0x10, 0x88, 0xFF, 0xB8, 0x10, 0x38, 0x08, 0xAA, 0x92, 0x87, 0xF9, 0x38,
    0x04, 0x67, 0xBA, 0x03, 0x04, 0x8D, 0xF0, 0x20, 0xE1, 0x33, 0xF7, 0xE7, 0xE0, 0x77, 0x7E, 0xD0,
    0x30, 0x2D, 0xC0, 0x07, 0xED, 0xE1, 0x00, 0x47, 0xFF, 0x03, 0x89, 0x61, 0xFC, 0x00, 0x02, 0x00,
    0x84, 0x01, 0x02, 0x7F, 0xCF, 0x94, 0x82, 0x70, 0xC2, 0x18, 0xC0, 0x03, 0x0C, 0x00, 0x00, 0xC0,
    0x00, 0x18, 0x00, 0x00, 0xE3, 0x93, 0x8E, 0x16, 0xEA, 0xAC, 0x88, 0x55, 0x59, 0xE3, 0x1C, 0x9D,
    0xB0, 0xB9, 0x39, 0x65, 0x51, 0x2A, 0xEE, 0x8A, 0xAD, 0x3E, 0xA4, 0x6A, 0x60, 0x6A, 0x8C, 0x02,
    0xD4, 0x23, 0xA9, 0x6A, 0x18, 0x1C, 0x2D, 0x31, 0xE5, 0x6D, 0xA0, 0x72, 0xA8, 0xE6, 0x7C, 0x28,
    0x71, 0xFA, 0xC6, 0xD7, 0xCC, 0x56, 0xE9, 0x84, 0x9A, 0x40, 0x4A, 0x3A, 0x44, 0x4B, 0xBE, 0x3B,
    0x73, 0xE2, 0xBB, 0x34, 0x31, 0xA1, 0x41, 0x72, 0xD6, 0xA4, 0x40, 0x33, 0xD8, 0x05, 0xFF, 0x0A,
    0x01, 0x11, 0xFF, 0xF4, 0x74, 0xFE, 0x15, 0x01, 0x82, 0x33, 0xD8, 0x05, 0xFF, 0x4A, 0x01, 0x11,
    0xFF, 0xB0, 0x87, 0x3C, 0x78, 0x5F, 0xE9, 0x40, 0x34, 0x7F, 0xF9, 0x00, 0x2E, 0x13, 0x3C, 0x78,
    0x5F, 0xE1, 0x40, 0x4C, 0x7F, 0xEA, 0x38, 0x6F, 0x15, 0x81, 0x7F, 0xF9, 0x01, 0x1C, 0x0D, 0x3E,
    0x1A, 0xFF, 0x1B, 0x5A, 0x0A, 0x7C, 0x5C, 0xCE, 0x5B, 0x6C, 0x2E, 0xCA, 0x0B, 0xD7, 0x59, 0x4B,
    0x8D, 0xA8, 0x2B, 0x06, 0x67, 0x8A, 0x9E, 0x86, 0xCA, 0x5B, 0xA5, 0xB9, 0xF6, 0x85, 0x69, 0x5B,
    0x94, 0x99, 0x4C, 0x64, 0x38, 0xBD, 0xC3, 0xB8, 0x4B, 0x43, 0x48, 0x2D, 0xC2, 0xE7, 0x82, 0x92,
    0x97, 0x5E, 0x72, 0x26, 0xC2, 0xB2, 0x06, 0xAC, 0x81, 0x96, 0x13, 0x91, 0x75, 0xD3, 0x91, 0x85,
    0x69, 0x81, 0x35, 0x31, 0xD8, 0x8A, 0x49, 0xB0, 0x82, 0x29, 0xD0, 0x8A, 0x08, 0x72, 0x22, 0x70,
    0x2C, 0x10, 0x33, 0x26, 0x13, 0x2D, 0x0E, 0x84, 0xC9, 0x82, 0x91, 0x62, 0x00, 0xE4, 0x62, 0x00,
    0xA4, 0x88,
];

/// One access unit of another FBB stream, six-channel copy-of two-channel. It sets
/// extra_channel_meaning_present and carries substream_info 0x05, both of which used to be
/// judged by FBA-only rules, so no frame came out. Regression fixture for FBB-specific
/// major sync info.
pub const EXAMPLE_DATA_FBB_UNEXTRACTABLE: &[u8] = &[
    0xA0, 0x4B, 0xF3, 0x48, 0xF8, 0x72, 0x6F, 0xBB, 0x2F, 0x0F, 0x00, 0x01, 0xB7, 0x52, 0x40, 0x00,
    0x00, 0x00, 0x80, 0xC2, 0x10, 0x05, 0x56, 0x03, 0x00, 0x00, 0x80, 0x80, 0x00, 0x1B, 0x65, 0x38,
    0x30, 0x3A, 0xF1, 0xEA, 0x00, 0x00, 0x01, 0x10, 0x00, 0x00, 0x02, 0x12, 0xB5, 0x80, 0x00, 0x00,
    0x00, 0x02, 0x16, 0x44, 0x51, 0x2F, 0x80, 0x43, 0x09, 0x00, 0x14, 0x4B, 0x00, 0x00, 0x3F, 0xFE,
    0xDA, 0xA1, 0x31, 0xB6, 0xC6, 0xEA, 0x0C, 0xCB, 0x6D, 0xD7, 0xF8, 0x1B, 0x49, 0x3E, 0x1C, 0xF9,
    0xC9, 0xB9, 0x48, 0xA8, 0xB1, 0xA4, 0xA7, 0x0A, 0xF5, 0x73, 0x09, 0xBA, 0xC9, 0x8F, 0x12, 0x01,
    0xE9, 0x52, 0x20, 0x19, 0xE3, 0xC2, 0xFF, 0x7A, 0x01, 0xA3, 0xFF, 0x02, 0x0C, 0xF6, 0x01, 0x7F,
    0xB6, 0x80, 0x6C, 0x7F, 0xE0, 0x04, 0x72, 0xB6, 0xF3, 0x22, 0x7D, 0xBF, 0xA7, 0x0E, 0xFB, 0xBB,
    0xEB, 0xA5, 0x37, 0x51, 0xD3, 0x7C, 0xDE, 0x3B, 0xF4, 0xCF, 0x99, 0xA5, 0x4C, 0x7D, 0x71, 0x44,
    0x67, 0x0B, 0x84, 0x00, 0xE3, 0x66,
];

pub const MAX_PRESENTATIONS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationMap {
    pub masks: [u8; MAX_PRESENTATIONS],
}

impl PresentationMap {
    /// The map a major sync declares, derived by the rules of its own syntax.
    pub fn for_format_sync(
        format_sync: u32,
        substream_info: u8,
        extended_substream_info: u8,
    ) -> Self {
        if format_sync == crate::structs::sync::MAJOR_SYNC_FBB {
            Self::with_fbb_substream_info(substream_info)
        } else {
            Self::with_substream_info(substream_info, extended_substream_info)
        }
    }

    /// The FBA derivation: `substream_info` bits 2-7 and `extended_substream_info` select
    /// the 2-, 6-, 8- and 16-channel presentations.
    pub fn with_substream_info(substream_info: u8, extended_substream_info: u8) -> Self {
        Self {
            masks: [
                1,
                (substream_info >> 2) & 3,
                (substream_info >> 4) & 7,
                ((substream_info >> 4) & 8) | (7 ^ (7 >> (extended_substream_info & 3))),
            ],
        }
    }

    /// The FBB derivation, which shares nothing with the FBA one.
    ///
    /// Only the low nibble of `substream_info` is defined, and within it only bit 3 says
    /// anything about presentations: set, substream 1 is also to be decoded and there is a
    /// second presentation over substreams 0 and 1; clear, substream 0 alone is decodable
    /// and the stream declares exactly one presentation. There is no `extended_substream_info`
    /// and no 8- or 16-channel presentation.
    pub fn with_fbb_substream_info(substream_info: u8) -> Self {
        Self {
            masks: [1, if substream_info & 8 != 0 { 3 } else { 0 }, 0, 0],
        }
    }

    pub fn presentation_type_by_index(&self, index: usize) -> PresentationType {
        if index >= self.masks.len() {
            return PresentationType::Invalid;
        }
        let this_mask = self.masks[index];

        if this_mask >> index != 0 {
            if let Some(down_i) = (index + 1..self.masks.len())
                .find(|&i| self.masks[i] >> i != 0 && (self.masks[i] >> index) & 1 != 0)
            {
                return PresentationType::DownmixOf(down_i);
            }
            return PresentationType::Independent;
        }

        if let Some(copy_i) = (0..index).rev().find(|&i| this_mask >> i != 0) {
            return PresentationType::CopyOf(copy_i);
        }

        PresentationType::Invalid
    }

    pub fn max_independent_presentation(&self) -> Option<usize> {
        self.masks
            .iter()
            .enumerate()
            .rev()
            .find(|&(i, &mask)| mask >> i != 0)
            .map(|(i, _)| i)
    }

    pub fn substream_mask_by_index(&self, index: usize) -> u8 {
        if index >= MAX_PRESENTATIONS {
            0
        } else {
            self.masks[index]
        }
    }

    pub fn substream_mask_by_required_presentations(
        &self,
        required_presentations: &[bool; MAX_PRESENTATIONS],
    ) -> u8 {
        required_presentations
            .iter()
            .enumerate()
            .fold(0, |mask, (i, &required)| {
                if required {
                    // A presentation the stream does not carry resolves to the highest
                    // one it does, so those substreams are still needed
                    let index = match self.presentation_type_by_index(i) {
                        PresentationType::Invalid => self.max_independent_presentation(),
                        _ => Some(i),
                    };
                    mask | index.map_or(0, |i| self.substream_mask_by_index(i))
                } else {
                    mask
                }
            })
    }

    pub fn effective_presentations(
        &self,
        required_presentations: &[bool; MAX_PRESENTATIONS],
    ) -> Result<[bool; MAX_PRESENTATIONS]> {
        let mut presentations = [false; MAX_PRESENTATIONS];

        for (i, _) in required_presentations
            .iter()
            .enumerate()
            .filter(|&(_, &required)| required)
        {
            match self.presentation_type_by_index(i) {
                // A stream need not carry four presentations. Asking for one it does
                // not have decodes the highest available rather than nothing
                PresentationType::Invalid => {
                    let Some(max_independent) = self.max_independent_presentation() else {
                        bail!("No presentation is available");
                    };
                    presentations[max_independent] = true;
                }
                PresentationType::CopyOf(copy_i) => presentations[copy_i] = true,
                _ => presentations[i] = true,
            }
        }

        Ok(presentations)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentationType {
    Invalid,
    CopyOf(usize),
    DownmixOf(usize),
    Independent,
}

impl Display for PresentationType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PresentationType::Invalid => write!(f, "Invalid"),
            PresentationType::CopyOf(i) => write!(f, "Copy of presentation {i}"),
            PresentationType::DownmixOf(i) => write!(f, "Downmix of presentation {i}"),
            PresentationType::Independent => write!(f, "Independent"),
        }
    }
}

#[test]
fn test_presentation_map() {
    let map = PresentationMap::with_substream_info(0b11001100, 0b00000001);
    assert_eq!(map.max_independent_presentation().unwrap(), 3);
    assert_eq!(map.masks, [1, 3, 4, 12]);

    assert_eq!(
        map.presentation_type_by_index(0),
        PresentationType::DownmixOf(1)
    );
    assert_eq!(
        map.presentation_type_by_index(1),
        PresentationType::Independent
    );
    assert_eq!(
        map.presentation_type_by_index(2),
        PresentationType::DownmixOf(3)
    );

    let map = PresentationMap::with_substream_info(0b01011000, 0b00000000);
    assert_eq!(map.max_independent_presentation().unwrap(), 2);
    assert_eq!(map.masks, [1, 2, 5, 0]);

    assert_eq!(
        map.presentation_type_by_index(0),
        PresentationType::DownmixOf(2)
    );
    assert_eq!(
        map.presentation_type_by_index(1),
        PresentationType::Independent
    );
}

/// The two derived presentation kinds point in opposite directions: a presentation can only
/// be a copy of one with fewer channels, so a `CopyOf` names a LOWER index and a `DownmixOf`
/// a HIGHER one.
#[test]
fn copy_of_points_down_and_downmix_of_points_up() {
    // EXAMPLE_DATA: substream_info 0b00010100, one substream shared by three presentations
    let fba = PresentationMap::with_substream_info(0b00010100, 0);
    assert_eq!(fba.masks, [1, 1, 1, 0]);
    assert_eq!(fba.max_independent_presentation().unwrap(), 0);
    assert_eq!(
        fba.presentation_type_by_index(0),
        PresentationType::Independent
    );
    for i in [1, 2] {
        match fba.presentation_type_by_index(i) {
            PresentationType::CopyOf(j) => {
                assert!(
                    j < i,
                    "a copy must name a lower presentation, got {j} for {i}"
                )
            }
            other => panic!("presentation {i} should be a copy, got {other:?}"),
        }
    }
    assert_eq!(fba.presentation_type_by_index(3), PresentationType::Invalid);

    // EXAMPLE_DATA_FBB: substream_info 0b00001101, a two-channel downmix of the six-channel
    let fbb = PresentationMap::with_fbb_substream_info(0b00001101);
    assert_eq!(fbb.masks, [1, 3, 0, 0]);
    assert_eq!(fbb.max_independent_presentation().unwrap(), 1);
    match fbb.presentation_type_by_index(0) {
        PresentationType::DownmixOf(j) => {
            assert!(j > 0, "a downmix must name a higher presentation, got {j}")
        }
        other => panic!("presentation 0 should be a downmix, got {other:?}"),
    }
    assert_eq!(
        fbb.presentation_type_by_index(1),
        PresentationType::Independent
    );
}

/// FBB derives its presentations from bit 3 of `substream_info` alone: set, substream 1 is
/// also to be decoded and there is a second presentation; clear, the stream declares
/// exactly one. The FBA derivation would instead read `substream_info & 0x0C` as a second
/// presentation that is a copy of the first, and 0x05 is a value only FBB has.
#[test]
fn the_fbb_presentation_map_is_not_the_fba_one() {
    let one = PresentationMap::with_fbb_substream_info(0x05);
    assert_eq!(one.masks, [1, 0, 0, 0]);
    assert_eq!(one.max_independent_presentation(), Some(0));
    assert_eq!(
        one.presentation_type_by_index(0),
        PresentationType::Independent
    );
    assert_eq!(one.presentation_type_by_index(1), PresentationType::Invalid);

    // so a decode that asks for the highest presentation gets the only one there is
    assert_eq!(
        one.effective_presentations(&[false, false, false, true])
            .unwrap(),
        [true, false, false, false]
    );

    let two = PresentationMap::with_fbb_substream_info(0x0D);
    assert_eq!(two.masks, [1, 3, 0, 0]);
    assert_eq!(two.max_independent_presentation(), Some(1));

    // the FBA derivation of the same value, which is what used to be applied
    assert_eq!(
        PresentationMap::with_substream_info(0x05, 0).masks,
        [1, 1, 0, 0]
    );
    assert_eq!(
        PresentationMap::for_format_sync(crate::structs::sync::MAJOR_SYNC_FBB, 0x05, 0).masks,
        one.masks
    );
}

/// Presentation masks are NOT nested. It is tempting to assume presentation *n* reads
/// substreams 0..=n, but `substream_info = 0b11001100` with extended bit 0 gives masks
/// `[1, 3, 4, 12]`, where `3 & 4 == 0`: presentation 2 uses substream 2 alone and shares
/// nothing with presentation 1.
#[test]
fn masks_need_not_be_nested() {
    let m = PresentationMap::with_substream_info(0b11001100, 0b00000001);
    assert_eq!(m.masks, [1, 3, 4, 12]);
    assert_eq!(m.masks[1] & m.masks[2], 0, "disjoint, not nested");

    // where they do overlap it is genuine containment, so neither rule holds universally
    assert_eq!(m.masks[0] & m.masks[1], m.masks[0]);
}

/// A stream need not carry four presentations. Asking for one it does not have
/// resolved to nothing between 0.5.0 and 0.6.2, so the caller received no audio
/// while the log claimed a fallback had been applied.
#[test]
fn absent_presentation_resolves_to_the_highest_available() {
    // masks [1, 2, 5, 0]: presentation 3 is absent, 2 is the highest available.
    let map = PresentationMap::with_substream_info(0b01011000, 0b00000000);
    assert_eq!(map.presentation_type_by_index(3), PresentationType::Invalid);

    let required = [false, false, false, true];
    assert_eq!(
        map.effective_presentations(&required).unwrap(),
        [false, false, true, false]
    );
    assert_eq!(
        map.substream_mask_by_required_presentations(&required),
        map.substream_mask_by_index(2)
    );
}

#[test]
fn every_presentation_of_the_example_stream_decodes() {
    use decode::Decoder;
    use extract::Extractor;
    use parse::Parser;

    for presentation in 0..MAX_PRESENTATIONS {
        let mut extractor = Extractor::default();
        extractor.push_bytes(EXAMPLE_DATA);

        let mut parser = Parser::default();
        let mut decoder = Decoder::default();
        let mut frames = 0;

        for frame in extractor.flatten() {
            let access_unit = parser.parse(&frame).expect("example data must parse");
            let decoded = decoder
                .decode_presentation(&access_unit, presentation)
                .unwrap_or_else(|e| panic!("presentation {presentation}: {e}"));
            assert!(decoded.sample_length > 0, "presentation {presentation}");
            frames += 1;
        }

        assert_eq!(frames, 2, "presentation {presentation}");
    }
}

/// Each accumulator sums the substreams its own presentation is made of. This stream
/// carries one substream and declares presentations 1 and 2 as copies of presentation 0,
/// so all three decoders buffer the same substream and reach the same depth. The
/// 16-channel presentation does not exist and stays empty.
#[test]
fn fifo_depth_follows_the_presentation_masks() {
    use extract::Extractor;
    use parse::Parser;

    let mut extractor = Extractor::default();
    extractor.push_bytes(EXAMPLE_DATA);

    let mut parser = Parser::default();
    for frame in extractor.flatten() {
        parser.parse(&frame).expect("example data must parse");
    }

    assert_eq!(parser.fifo_depth_peaks(), [104, 104, 104, 0, 104]);
}

/// FBB never computes the 8-channel accumulator. The 6-channel one still gates on bit 3 of
/// `substream_info` (0b00001101 here, so it counts substreams 0 and 1), and the 16-channel
/// one needs a fourth substream FBB cannot have.
#[test]
fn fbb_skips_the_eightch_accumulator_rather_than_capping_it() {
    use extract::Extractor;
    use parse::Parser;

    let mut extractor = Extractor::default();
    extractor.push_bytes(EXAMPLE_DATA_FBB);

    let mut parser = Parser::default();
    for frame in extractor.flatten() {
        parser.parse(&frame).expect("FBB example data must parse");
    }

    let peaks = parser.fifo_depth_peaks();
    assert_eq!(peaks, [172, 482, 0, 0, 482]);
    assert_eq!(peaks[2], 0, "FBB must never accumulate an 8-channel depth");
}

/// A major sync that changes the channel arrangement while the substream count stays
/// the same relabels the output, rather than the labels of the first major sync
/// staying with it for the life of the decoder.
#[test]
fn a_new_arrangement_at_a_major_sync_relabels_the_output() {
    use crate::structs::access_unit::MEASURED_ARRANGEMENT_SURROUND_FIRST;
    use decode::Decoder;
    use extract::Extractor;
    use parse::Parser;

    let mut extractor = Extractor::default();
    extractor.push_bytes(EXAMPLE_DATA_FBB);
    let frame = extractor.next().unwrap().unwrap();
    let mut access_unit = Parser::default().parse(&frame).unwrap();
    let mut decoder = Decoder::default();

    let before = decoder.decode_presentation(&access_unit, 1).unwrap();
    let info = access_unit.major_sync_info.as_mut().unwrap();
    assert_ne!(
        info.format_info.fbb_channel_assignment,
        MEASURED_ARRANGEMENT_SURROUND_FIRST
    );
    info.format_info.fbb_channel_assignment = MEASURED_ARRANGEMENT_SURROUND_FIRST;
    let labels = access_unit.get_channel_labels(1).unwrap();
    assert_ne!(before.channel_labels, labels);

    let after = decoder.decode_presentation(&access_unit, 1).unwrap();
    assert_eq!(after.channel_labels, labels);
}

/// Object metadata the decoder cannot read costs the metadata: the audio of the unit,
/// in every presentation, still decodes.
#[test]
fn unreadable_object_metadata_does_not_fail_the_audio() {
    use crate::structs::evolution::{EvoFrame, EvoPayload};
    use crate::structs::extra_data::ExtraData;
    use decode::Decoder;
    use extract::Extractor;
    use parse::Parser;

    let mut extractor = Extractor::default();
    extractor.push_bytes(EXAMPLE_DATA);
    let frame = extractor.next().unwrap().unwrap();
    let mut access_unit = Parser::default().parse(&frame).unwrap();
    access_unit.extra_data = Some(ExtraData {
        evo_frame: Some(EvoFrame {
            evo_payloads: vec![EvoPayload {
                evo_payload_id: 11,
                // oamd_version 1, which the payload syntax does not define
                evo_payload_byte: vec![0x40],
                ..Default::default()
            }],
            ..Default::default()
        }),
        ..Default::default()
    });

    let decoded = Decoder::default().decode_presentation(&access_unit, 0);
    assert!(decoded.is_ok(), "{:?}", decoded.err());
}

/// A restart header whose lossless check does not match what was decoded before it is
/// counted, with no logger to see the warning.
#[test]
fn a_lossless_check_mismatch_is_counted_without_a_logger() {
    use decode::Decoder;
    use extract::Extractor;
    use parse::Parser;

    let mut extractor = Extractor::default();
    extractor.push_bytes(EXAMPLE_DATA);
    let frame = extractor.next().unwrap().unwrap();
    let mut access_unit = Parser::default().parse(&frame).unwrap();
    let mut decoder = Decoder::default();
    decoder.decode_presentation(&access_unit, 0).unwrap();

    // the same unit again: its restart header checks what the first decode gave, under
    // one of two values that differ in every bit
    let check = &mut access_unit.substream_segment[0].block[0]
        .restart_header
        .as_mut()
        .unwrap()
        .lossless_check;
    *check = !*check;
    decoder.decode_presentation(&access_unit, 0).unwrap();
    let check = &mut access_unit.substream_segment[0].block[0]
        .restart_header
        .as_mut()
        .unwrap()
        .lossless_check;
    *check = !*check;
    decoder.decode_presentation(&access_unit, 0).unwrap();

    assert!(decoder.lossless_check_failures() >= 1);
    assert!(decoder.nonfatal_checks() >= decoder.lossless_check_failures());
}

/// Decoding into a result that is reused gives what a fresh result does, unit after unit.
#[test]
fn decoding_into_a_reused_result_matches_a_fresh_one() {
    use decode::Decoder;
    use extract::Extractor;
    use parse::Parser;

    for data in [EXAMPLE_DATA, EXAMPLE_DATA_FBB] {
        let mut extractor = Extractor::default();
        extractor.push_bytes(data);
        let mut parser = Parser::default();
        let (mut fresh, mut reused) = (Decoder::default(), Decoder::default());
        let mut result = core::array::from_fn(|_| None);
        let required = [true, true, false, true];

        for frame in extractor.flatten() {
            let access_unit = parser.parse(&frame).unwrap();
            let want = fresh.decode_presentations(&access_unit, &required).unwrap();
            reused
                .decode_presentations_into(&access_unit, &required, &mut result)
                .unwrap();
            for (a, b) in want.iter().zip(&result) {
                assert_eq!(a.is_some(), b.is_some());
                if let (Some(a), Some(b)) = (a, b) {
                    assert_eq!(a.pcm_data, b.pcm_data);
                    assert_eq!(a.channel_labels, b.channel_labels);
                    assert_eq!(
                        (a.sample_length, a.channel_count, a.sampling_frequency),
                        (b.sample_length, b.channel_count, b.sampling_frequency)
                    );
                }
            }
        }
    }
}

/// A substream that is skipped, not parsed, and whose end pointer lies before where the
/// one before it ended (a directory that passes its parity but makes no sense) is an
/// error of the access unit, not an underflow.
#[test]
fn a_skipped_substream_ending_before_it_starts_is_an_error() {
    use extract::{Extractor, Frame};
    use parse::Parser;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let mut extractor = Extractor::default();
    extractor.push_bytes(EXAMPLE_DATA_FBB);
    let mut data = extractor.next().unwrap().unwrap().data.to_vec();

    // the directory follows the header, the 26-byte FBB major sync and its CRC
    let first = 32 + if data[32] & 0x80 != 0 { 4 } else { 2 };
    let (old, new) = ([data[first], data[first + 1]], [data[first] & 0xf0, 0]);
    data[first..first + 2].copy_from_slice(&new);
    // the check nibble keeps the header and directory parity
    let delta = old[0] ^ new[0] ^ old[1] ^ new[1];
    data[0] ^= ((delta ^ (delta >> 4)) & 0xf) << 4;

    let frame = Frame { timestamp: None, data: data.into(), index: 0, offset: 0 };
    let mut parser = Parser::default();
    parser.set_required_presentations(&[true, false, false, false]);
    let parsed = catch_unwind(AssertUnwindSafe(|| parser.parse(&frame).map(|_| ())));
    assert!(matches!(parsed, Ok(Err(_))), "{parsed:?}");
}

/// The example's first unit with its major sync changed by `edit` (bytes of
/// the frame), the major sync's CRC made good again.
#[cfg(test)]
fn fbb_unit_with_major_sync(edit: impl Fn(&mut [u8])) -> extract::Frame {
    use crate::utils::crc::{CRC_MAJOR_SYNC_INFO_ALG, Crc16};
    let mut extractor = extract::Extractor::default();
    extractor.push_bytes(EXAMPLE_DATA_FBB);
    let mut data = extractor.next().unwrap().unwrap().data.to_vec();
    let crc = Crc16::new(&CRC_MAJOR_SYNC_INFO_ALG);
    // the 26-byte FBB major sync after the unit's header, then its CRC
    assert_eq!(crc.update(0, &data[4..30]), u16::from_be_bytes([data[30], data[31]]));
    edit(&mut data);
    let c = crc.update(0, &data[4..30]).to_be_bytes();
    data[30..32].copy_from_slice(&c);
    extract::Frame { timestamp: None, data: data.into(), index: 0, offset: 0 }
}

/// A major sync claiming more substreams than an access unit has room for
/// (four: the substream directory and state are four long) is an error.
#[test]
fn more_than_four_substreams_is_an_error() {
    use crate::structs::sync::MajorSyncInfo;
    use crate::utils::bitstream_io::BsIoSliceReader;
    for n in 1..16u8 {
        let frame = fbb_unit_with_major_sync(|d| d[20] = (d[20] & 0x0f) | n << 4);
        let mut state = parse::ParserState::default();
        let read = MajorSyncInfo::read(&mut state, &mut BsIoSliceReader::from_slice(&frame.data[4..]));
        assert_eq!(read.is_ok(), n <= 4, "{n} substreams: {:?}", read.map(|m| m.substreams));
    }
}

/// Unwrapping a unit's 16-bit input timing after the last one's costs the
/// same however long the stream has run: here as if it had run 2^46 ticks
/// (some 46 years at 48 kHz), a loop of one step per wrap would take 2^30.
#[test]
fn unwrapping_the_input_timing_does_not_grow_with_the_stream() {
    let mut extractor = extract::Extractor::default();
    extractor.push_bytes(EXAMPLE_DATA_FBB);
    let frame = extractor.next().unwrap().unwrap();
    let mut parser = parse::Parser::default();
    parser.parse(&frame).unwrap();
    let far = 1usize << 46;
    parser.state.unwrapped_input_timing += far;
    let start = std::time::Instant::now();
    // the same unit again: its timing is behind, so it unwraps one wrap on
    let _ = parser.parse(&frame);
    let took = start.elapsed();
    assert!(took < std::time::Duration::from_millis(50), "{took:?}");
    // and it is the step-by-step unwrap's value
    for prev in [0usize, 5, 0xFFFF, 0x10000, 0x1_2345, 0x7_FFFF] {
        for timing in [0usize, 4, 0x2345, 0xFFFF] {
            let mut stepped = timing;
            while prev > stepped {
                stepped += 0x10000;
            }
            assert_eq!(crate::utils::timing::unwrap_after(prev, timing), stepped, "{prev:#x} {timing:#x}");
        }
    }
}
