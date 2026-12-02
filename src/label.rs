// SPDX-License-Identifier: LGPL-3.0-or-later
//! What an element is called: a stable code per channel label, the same across the C ABI as
//! in Rust. The spellings are the usual short speaker names (L, R, C, LFE, Ls, Rs, Lb, Rb,
//! the heights T..., wides Lw and Rw); "Obj" is an object element of E-AC-3 JOC, whose place
//! comes from its metadata; "?" is a channel the stream gives that no layout names.
//!
//! The table is append-only: a code, once given, keeps its spelling (`LABELS[code]`).

use truehd::structs::channel::ChannelLabel;

/// Every label, by code.
pub const LABELS: [&str; 33] = [
    "?", "L", "R", "C", "LFE", "Ls", "Rs", "Lb", "Rb", "Cb", "Lc", "Rc", "Lw", "Rw", "Tfl", "Tfc", "Tfr", "Tc", "Tml", "Tmr", "Trl", "Trr",
    "Trc", "Tbl", "Tbr", "LFE2", "Lrs", "Rrs", "Obj", "Lh", "Rh", "Ch", "Ts",
];

/// The code of a label spelt `name`; 0 ("?") for a spelling the table has not.
pub fn code(name: &str) -> u16 {
    LABELS.iter().position(|l| *l == name).unwrap_or(0) as u16
}

/// The spelling of label `code`, "?" for a code past the table.
pub fn name(code: u16) -> &'static str {
    LABELS.get(code as usize).copied().unwrap_or("?")
}

/// The name of a TrueHD channel of a presentation without objects (the side pair of a
/// 7.1 is the surround pair; the top side and back pairs are Tml/Tmr and Trl/Trr).
pub fn truehd(label: &ChannelLabel) -> &'static str {
    use ChannelLabel::*;
    match label {
        L => "L",
        R => "R",
        Lsc => "Lc",
        Rsc => "Rc",
        C => "C",
        LFE => "LFE",
        LFE2 => "LFE2",
        Ls | Lsd => "Ls",
        Rs | Rsd => "Rs",
        Lb => "Lb",
        Rb => "Rb",
        Cb => "Cb",
        Lw => "Lw",
        Rw => "Rw",
        Tfl => "Tfl",
        Tfr => "Tfr",
        Tfc => "Tfc",
        Tc => "Tc",
        Tsl => "Tml",
        Tsr => "Tmr",
        Tbl => "Trl",
        Tbr => "Trr",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every name a decoder here gives has a code of its own, read back the same.
    #[test]
    fn every_name_the_decoders_give_has_a_code() {
        let mut names: Vec<&str> = (0..64).map(crate::eac3::av_channel_name).collect();
        names.extend((0..32).map(|i| crate::dts::names::speaker(i, i % 2 == 0)));
        names.extend((0..32).map(|i| crate::dts::names::speaker(i, false)));
        use dca::BedChannel as B;
        for b in [B::FrontLeft, B::FrontRight, B::Center, B::LowFrequencyEffects, B::SurroundLeft, B::SurroundRight, B::RearCenter, B::RearLeft, B::RearRight, B::WideLeft, B::WideRight] {
            names.push(crate::dts::names::bed(b));
        }
        use dca::SpatialChannel as S;
        for s in [S::TopFrontLeft, S::TopFrontRight, S::TopFrontCenter, S::TopSideLeft, S::TopSideRight, S::TopBackLeft, S::TopBackRight, S::WideLeft, S::WideRight] {
            names.push(crate::dts::x::spatial(s));
        }
        names.extend(crate::meta::BED);
        names.push("Obj");
        for n in names {
            assert!(n == "?" || code(n) != 0, "{n} has no code");
            assert_eq!(name(code(n)), n);
        }
        let mut sorted = LABELS.to_vec();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), LABELS.len(), "one code per spelling");
    }
}
