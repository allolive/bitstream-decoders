// SPDX-License-Identifier: LGPL-3.0-or-later
//! Our names for what the DTS decoder gives: its speaker indices (the
//! decoder's `HdFrame::samples` are indexed by them, as ffmpeg's `dca.h`
//! numbers them; 0 to 10 are the ones its own tables name: `dca`'s
//! `REFERENCE_SPEAKERS` and the core's `DCA_SPEAKER_*`; 11 to 27 are
//! ffmpeg's and are not named anywhere in `dca`), and the core's bed
//! channels. The spellings are the library's labels (`label::LABELS`), which a renderer
//! places by name; "?" is a speaker this places nowhere (the three low front ones).
//!
//! The extension waveforms of DTS:X (`SpatialChannel`) are named by
//! `x::spatial` and play from their own elements once the bed has the fold
//! taken out (`x::Unfold`).

use dca::BedChannel;

/// The most speakers a frame can have (`dca`'s `DCA_SPEAKER_COUNT`).
pub const SPEAKERS: usize = 32;

/// Our name for DCA speaker `index`. `side_pairs` says the frame codes
/// both a surround pair (indices 3 and 4) and a side pair (9 and 10): `dca`
/// normalises a lone side pair into 3 and 4, so these are then the pair
/// behind the sides, "Lrs" and "Rrs", and 9 and 10 are the sides.
pub fn speaker(index: usize, side_pairs: bool) -> &'static str {
    match index {
        0 => "C",
        1 => "L",
        2 => "R",
        3 if side_pairs => "Lrs",
        3 => "Ls",
        4 if side_pairs => "Rrs",
        4 => "Rs",
        5 => "LFE",
        6 => "Cb",
        7 => "Lb",
        8 => "Rb",
        9 => "Ls",
        10 => "Rs",
        11 => "Lc",
        12 => "Rc",
        13 => "Tfl",
        14 => "Tfc",
        15 => "Tfr",
        16 => "LFE2",
        17 => "Lw",
        18 => "Rw",
        19 => "Tc",
        20 => "Tml",
        21 => "Tmr",
        22 => "Trc",
        23 => "Trl",
        24 => "Trr",
        _ => "?",
    }
}

/// Our name for a core bed channel (the core alone, no extension).
pub fn bed(channel: BedChannel) -> &'static str {
    match channel {
        BedChannel::FrontLeft => "L",
        BedChannel::FrontRight => "R",
        BedChannel::Center => "C",
        BedChannel::LowFrequencyEffects => "LFE",
        BedChannel::SurroundLeft => "Ls",
        BedChannel::SurroundRight => "Rs",
        BedChannel::RearCenter => "Cb",
        BedChannel::RearLeft => "Lb",
        BedChannel::RearRight => "Rb",
        BedChannel::WideLeft => "Lw",
        BedChannel::WideRight => "Rw",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every name is one `names::SPEAKERS` knows (so the renderer places it),
    /// bar the "?" ones and the second LFE (the renderer's own), and the 7.1 bed's names are the ones Dolby's are.
    #[test]
    fn every_name_is_a_speaker_we_place() {
        for side_pairs in [false, true] {
            for i in 0..SPEAKERS {
                let n = speaker(i, side_pairs);
                assert!(n == "?" || n == "LFE2" || crate::label::code(n) != 0, "{i}: {n}");
            }
        }
        for c in [BedChannel::FrontLeft, BedChannel::RearCenter, BedChannel::WideRight, BedChannel::LowFrequencyEffects] {
            assert!(crate::label::code(bed(c)) != 0);
        }
        // the 7.1 bed: C L R Ls Rs LFE Lsr Rsr, dca's reference speakers
        let seven_one: Vec<&str> = dca::REFERENCE_SPEAKERS.iter().map(|i| speaker(*i, false)).collect();
        assert_eq!(seven_one, ["C", "L", "R", "LFE", "Lb", "Rb", "Ls", "Rs"]);
        assert_eq!(["?"; 3], [speaker(25, false), speaker(26, false), speaker(27, true)]);
        assert_eq!((speaker(3, true), speaker(9, true), speaker(3, false)), ("Lrs", "Ls", "Ls"));
    }
}
