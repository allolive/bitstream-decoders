// SPDX-License-Identifier: LGPL-3.0-or-later
//! TrueHD (MLP) access unit by access unit: the extractor finds units in the bytes pushed,
//! the parser and decoder give a presentation of each (the object presentation, 3, when the
//! stream has one), and the unit's object metadata is read apart (`meta`), so a payload the
//! reader rejects (or panics on) costs the metadata, never the sound; a panic in the parser
//! or decoder is a unit that did not decode.
//!
//! What a unit is in time (its input and output timing, the FIFO delay a stream declares) is
//! the caller's to read from the unit's bytes; where the units came from (MAT frames of
//! IEC 61937-9) is too.

use crate::meta::Meta;
use truehd::process::MAX_PRESENTATIONS;
use truehd::process::decode::{DecodedAccessUnit, Decoder};
use truehd::process::extract::{Extractor, Unit};
use truehd::process::parse::Parser;
use truehd::structs::access_unit::AccessUnit;
use truehd::structs::oamd::ObjectAudioMetadataPayload;
use truehd::utils::errors::ExtractError;

pub use truehd::process::MAX_PRESENTATIONS as PRESENTATIONS;

/// What starts a unit that carries a major sync, after its 4 bytes of header.
pub const MAJOR_SYNC: [u8; 4] = [0xf8, 0x72, 0x6f, 0xba];

/// What the decoder is asked for while an object presentation's metadata is awaited: the
/// objects, and the same programme as 7.1 to play without it.
const LOOKING: [bool; MAX_PRESENTATIONS] = [false, false, true, true];
/// Once the objects play: their presentation alone.
const OBJECTS: [bool; MAX_PRESENTATIONS] = [false, false, false, true];

/// Which presentations to decode from the next major sync (where parser and decoder can start
/// over without a sample changing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Want {
    /// The objects and the 7.1 beside them (the objects' metadata awaited).
    Looking,
    /// The objects alone.
    Objects,
}

/// What `Decoding::next` found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// No whole unit in what was pushed: push more.
    More,
    /// A candidate the extractor rejected and moved past; a unit may still follow.
    Rejected,
    /// A unit decoded: presentation `p` (`Decoding::output`).
    Decoded(usize),
    /// A unit that did not decode (its time is the caller's to keep); the decoding restarts
    /// at the next major sync.
    Failed,
}

/// Dolby's dialogue level where dialogue normalisation brings a programme's dialogue, dBFS:
/// the lowest `dialnorm` (ETSI TS 102 366 4.4.2.8, ATSC A/52 5.4.1.4: dialogue at -1 to -31
/// dBFS Leq(A), the decoder bringing it to -31).
pub const DIALOGUE_DBFS: f32 = -31.0;

/// The gain that brings dialogue at `norm` (dBFS, -1 to -31; 0 and anything below -31 count
/// as -31) to `DIALOGUE_DBFS`: never a boost.
pub fn dialnorm_gain_db(norm: u8) -> f32 {
    if norm == 0 { 0.0 } else { norm.min(31) as f32 + DIALOGUE_DBFS }
}

/// The dialogue normalisation the major sync gives presentation `p` (0: two channels ... 3:
/// sixteen), if it carries one.
fn dialnorm(a: &AccessUnit, p: usize) -> Option<u8> {
    let cm = a.major_sync_info.as_ref()?.channel_meaning.fba()?;
    Some(match p {
        0 => cm.twoch_dialogue_norm,
        1 => cm.sixch_dialogue_norm,
        2 => cm.eightch_dialogue_norm,
        _ => cm.extra_channel_meaning.as_ref().map_or(cm.eightch_dialogue_norm, |e| e.sixteench_dialogue_norm),
    })
}

/// TrueHD's samples in 75 ms at `fs` (the decoder's buffer model).
pub fn samples_per_75ms(fs: u32) -> u32 {
    truehd::structs::sync::samples_per_75ms(fs)
}

/// The extractor, parser and decoder, which must start over together.
pub struct Decoding {
    extractor: Extractor,
    /// The unit the extractor gives, its room kept unit after unit.
    unit: Unit,
    parser: Parser,
    decoder: Decoder,
    /// The last unit's object metadata, read here rather than by the decoder.
    oamd: Vec<ObjectAudioMetadataPayload>,
    /// The objects' block lists of payloads played, read into again (`read_reusing`).
    oamd_spare: Vec<truehd::structs::oamd::ObjectData>,
    /// The same metadata as plain values (`meta`).
    pub meta: Meta,
    /// Payloads the metadata reader rejected (the unit still plays).
    pub oamd_errors: u64,
    /// The stream's dialogue normalisation, from the last major sync.
    pub dialnorm: Option<u8>,
    /// Latest TrueHD bitstream DRC gains in dB (`line` and `heavy`/RF), updated per access unit.
    drc_line_db: f32,
    drc_rf_db: f32,
    /// True once DRC gains have been seeded from a major sync after start or restart.
    drc_initialized: bool,
    /// The last major sync's substreams (4: an object presentation), and the object metadata
    /// payloads read.
    pub substreams: usize,
    pub payloads: u64,
    /// The presentation the last unit decoded (3: objects).
    pub presentation: usize,
    /// The presentations asked for, of the parser and the decoder alike, and those to ask for
    /// from the next major sync.
    want: [bool; MAX_PRESENTATIONS],
    next: Option<[bool; MAX_PRESENTATIONS]>,
    /// What the decoder decodes into, reused unit after unit.
    out: Box<[Option<DecodedAccessUnit>; MAX_PRESENTATIONS]>,
}

impl Default for Decoding {
    fn default() -> Self {
        let mut d = Self {
            extractor: Extractor::default(),
            unit: Unit::with_room(),
            parser: Parser::default(),
            decoder: Decoder::default(),
            oamd: Vec::new(),
            oamd_spare: Vec::new(),
            meta: Meta::default(),
            oamd_errors: 0,
            dialnorm: None,
            drc_line_db: 0.0,
            drc_rf_db: 0.0,
            drc_initialized: false,
            substreams: 0,
            payloads: 0,
            presentation: 0,
            want: LOOKING,
            next: None,
            out: Box::new(std::array::from_fn(|_| None)),
        };
        d.configure();
        d
    }
}

impl Decoding {
    /// A new parser reads the substreams of the presentations asked for only (a fault in
    /// another one would cost the unit), and skips the buffer model, a conformance check.
    fn configure(&mut self) {
        self.parser.set_required_presentations(&self.want);
        self.parser.set_check_fifo(false);
    }

    /// Bytes of the stream: whole access units, or any part of them.
    pub fn push_bytes(&mut self, bytes: &[u8]) {
        self.extractor.push_bytes(bytes);
    }

    /// After a lost unit or a resync: the state is not safe to go on from. What the
    /// extractor holds goes, and parsing restarts at the next major sync.
    pub fn restart(&mut self) {
        self.extractor.reset();
        self.parser.reset_for_next_major_sync();
        self.decoder.reset_for_next_major_sync();
        // the timing branches the parser keeps for a conformance report, never read here
        self.parser.clear_branches();
        self.drc_line_db = 0.0;
        self.drc_rf_db = 0.0;
        self.drc_initialized = false;
    }

    /// From the next major sync, `want` (now, after a restart: that is the next unit found).
    pub fn ask(&mut self, want: Want) {
        let want = if want == Want::Looking { LOOKING } else { OBJECTS };
        self.next = (want != self.want).then_some(want);
    }

    /// The parser and decoder from nothing, the extractor where it is.
    fn restart_decoder(&mut self) {
        self.parser.reset_for_next_major_sync();
        self.parser.clear_branches();
        self.decoder.reset_for_next_major_sync();
        self.drc_line_db = 0.0;
        self.drc_rf_db = 0.0;
        self.drc_initialized = false;
        self.configure();
    }

    /// Latest TrueHD bitstream DRC gain in dB for `mode` (`0` = off, `1` = line, `2` = RF/heavy).
    pub fn drc_db(&self, mode: u8) -> f32 {
        match mode {
            1 => self.drc_line_db,
            2 => self.drc_rf_db,
            _ => 0.0,
        }
    }

    /// The next unit, decoded. `waited`: the object presentation's first metadata is
    /// overdue, so without metadata in this unit the 7.1 is what is given (when there is one).
    /// A unit that fails on the state before it and carries a major sync (another stream after
    /// this one) is tried again from nothing.
    pub fn next(&mut self, waited: bool) -> Step {
        match self.extractor.next_into(&mut self.unit) {
            None | Some(Err(ExtractError::InsufficientData)) => return Step::More,
            Some(Err(_)) => return Step::Rejected,
            Some(Ok(())) => {}
        }
        let decoded = self.decode(waited).or_else(|| {
            let major = self.unit.data.get(4..8) == Some(&MAJOR_SYNC[..]);
            major.then(|| self.restart_decoder()).and_then(|_| self.decode(waited))
        });
        decoded.map_or(Step::Failed, Step::Decoded)
    }

    /// The last unit decoded: its presentation `presentation`.
    pub fn output(&self) -> Option<&DecodedAccessUnit> {
        self.out[self.presentation].as_ref()
    }

    /// The last unit's object metadata payloads, as the stream has them.
    pub fn oamd(&self) -> &[ObjectAudioMetadataPayload] {
        &self.oamd
    }

    fn decode(&mut self, waited: bool) -> Option<usize> {
        if self.unit.data.get(4..8) == Some(&MAJOR_SYNC[..])
            && let Some(want) = self.next.take()
        {
            self.parser.reset_for_next_major_sync();
            self.decoder.reset_for_next_major_sync();
            self.want = want;
            self.configure();
        }
        let (parser, decoder, unit) = (&mut self.parser, &mut self.decoder, &self.unit);
        let mut a = crate::panics::quietly(|| parser.parse_unit(unit)).ok()?.ok()?;
        if let Some(m) = a.major_sync_info.as_ref() {
            self.substreams = m.substreams;
        }
        for o in self.oamd.drain(..) {
            o.give_back(&mut self.oamd_spare);
        }
        self.meta.clear();
        if let Some((evo, parity_ok)) = a.extra_data.take().and_then(|x| Some((x.evo_frame?, x.parity_ok))) {
            for p in evo.evo_payloads.iter().filter(|p| p.evo_payload_id == 11) {
                // a payload whose parity failed may still read, wrongly
                if !parity_ok {
                    self.oamd_errors += 1;
                    continue;
                }
                match crate::eac3::oamd::parse_reusing(&p.evo_payload_byte, &mut self.oamd_spare) {
                    Some(mut o) => {
                        o.evo_sample_offset = p.evo_payload_config.smploffst.unwrap_or_default() as u64;
                        self.oamd.push(o);
                        self.payloads += 1;
                    }
                    None => self.oamd_errors += 1,
                }
            }
        }
        let (want, out) = (&self.want, &mut self.out);
        crate::panics::quietly(|| decoder.decode_presentations_into(&a, want, out)).ok()?.ok()?;
        let p = match out[3] {
            Some(_) if !waited || !self.oamd.is_empty() || out[2].is_none() => 3,
            _ => out.iter().position(Option::is_some)?,
        };
        if let Some(n) = dialnorm(&a, p) {
            self.dialnorm = Some(n);
        }
        // Extract latest TrueHD line & heavy (RF) DRC gain updates from the decoded substream.
        // Scale factors per MLP/TrueHD spec (matching truehd::structs::channel):
        //   line startup:  2^(drc_start_up_gain / 16)       -> step = 20*log10(2)/16
        //   heavy startup: 2^(heavy_drc_start_up_gain / 4)  -> step = 20*log10(2)/4
        //   line update:   2^(drc_gain_update / 64)         -> step = 20*log10(2)/64
        //   heavy update:  2^(heavy_drc_gain_update / 32)   -> step = 20*log10(2)/32
        const DB_PER_OCTAVE: f32 = 6.020_599_9;
        if !self.drc_initialized
            && let Some(cm) = a.major_sync_info.as_ref().and_then(|m| m.channel_meaning.fba())
        {
            self.drc_line_db = (cm.drc_start_up_gain as f32 * (DB_PER_OCTAVE / 16.0)).clamp(-24.0, 12.0);
            self.drc_rf_db = (cm.heavy_drc_start_up_gain as f32 * (DB_PER_OCTAVE / 4.0)).clamp(-24.0, 12.0);
            self.drc_initialized = true;
        }
        let idx = p.min(a.substream_directory.len().saturating_sub(1));
        let sd = &a.substream_directory[idx];
        if sd.extra_substream_word {
            self.drc_line_db = (sd.drc_gain_update as f32 * (DB_PER_OCTAVE / 64.0)).clamp(-24.0, 12.0);
        }
        if let Some(ss) = a.substream_segment.get(p).or_else(|| a.substream_segment.first()) {
            for blk in &ss.block {
                if let Some(rh) = blk.restart_header.as_ref()
                    && rh.heavy_drc_present
                {
                    self.drc_rf_db = (rh.heavy_drc_gain_update as f32 * (DB_PER_OCTAVE / 32.0)).clamp(-24.0, 12.0);
                }
            }
        }
        self.presentation = p;
        for o in &self.oamd {
            self.meta.push(o);
        }
        // its blocks' buffers for the next unit's
        self.parser.recycle(a);
        Some(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(name: &str) -> Vec<u8> {
        std::fs::read(format!("{}/tests/data/truehd/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    fn units(stream: &[u8]) -> Vec<Vec<u8>> {
        let mut x = Extractor::default();
        x.push_bytes(stream);
        x.filter_map(|f| f.ok()).map(|f| f.data.to_vec()).collect()
    }

    /// Every unit through `d`: what each step was.
    fn run(d: &mut Decoding, units: &[Vec<u8>]) -> Vec<Step> {
        let mut steps = Vec::new();
        for u in units {
            d.push_bytes(u);
            loop {
                match d.next(false) {
                    Step::More => break,
                    Step::Failed => {
                        d.restart();
                        steps.push(Step::Failed);
                        break;
                    }
                    s => steps.push(s),
                }
            }
        }
        steps
    }

    /// A major sync that fails on the state before it is tried again from nothing: the
    /// parser and decoder start afresh in place, nothing made or freed, and decode as new
    /// ones do.
    #[test]
    fn a_decoder_restarted_from_nothing_allocates_nothing() {
        let one = units(&data("fba_atmos_obj.mlp"));
        let mut d = Decoding::default();
        assert!(run(&mut d, &one).len() > 100);
        assert_eq!(crate::alloc_count::count(|| d.restart_decoder()), 0, "allocations and frees");
        // and decodes on as a new parser and decoder would
        let mut fresh = Decoding { want: d.want, ..Decoding::default() };
        fresh.configure();
        let mut x = Extractor::default();
        let mut n = 0;
        for u in &one {
            x.push_bytes(u);
            while let Some(Ok(f)) = x.next() {
                for d in [&mut d, &mut fresh] {
                    d.unit.data.clear();
                    d.unit.data.extend_from_slice(&f.data);
                }
                let (a, b) = (d.decode(false), fresh.decode(false));
                assert_eq!(a, b);
                let pcm = |d: &Decoding| a.and_then(|p| d.out[p].as_ref().map(|o| o.pcm_data.clone()));
                assert_eq!(pcm(&d), pcm(&fresh), "unit {n}");
                n += 1;
            }
        }
        assert!(n > 100);
    }

    /// The timing branches the parser records (each copy's start here) are let go at a
    /// restart, not kept for the life of the stream.
    #[test]
    fn a_restart_lets_the_parser_branches_go() {
        let one = units(&data("fba_2ch.mlp"));
        let mut u: Vec<Vec<u8>> = one.iter().cycle().take(3 * one.len()).cloned().collect();
        let k = u.len() - 10;
        let len = u[k].len();
        u[k][len / 2..].iter_mut().for_each(|b| *b ^= 0x5a);
        let mut whole = Decoding::default();
        run(&mut whole, &u[..k]);
        assert!(!whole.parser.branches().is_empty(), "the copies' starts are branches");
        let mut d = Decoding::default();
        assert!(run(&mut d, &u).contains(&Step::Failed));
        assert!(d.parser.branches().is_empty(), "{} branches kept", d.parser.branches().len());
    }

    /// Bug 2 regression test: subsequent major syncs must NOT overwrite running `drc_line_db` /
    /// `drc_rf_db` back to start-up gain; only `restart()` / `restart_decoder()` re-arms startup.
    #[test]
    fn truehd_drc_survives_subsequent_major_sync() {
        let one = units(&data("fba_2ch.mlp"));
        let mut d = Decoding::default();
        // Decode first copy (which starts with a major sync) so `drc_initialized` becomes true.
        for u in &one {
            d.push_bytes(u);
            while !matches!(d.next(false), Step::More) {}
        }
        assert!(d.drc_initialized);
        // Simulate a running DRC gain update that differs from the major sync's startup gain.
        d.drc_line_db = -7.5;
        d.drc_rf_db = -11.25;
        // Feed another major sync unit (start of second copy): running gains must not be clobbered
        // back to startup gain (0.0 dB in this fixture).
        d.push_bytes(&one[0]);
        assert!(matches!(d.next(false), Step::Decoded(_)));
        assert!((d.drc_db(1) - (-7.5)).abs() < 1e-4, "major sync clobbered line DRC: {}", d.drc_db(1));
        assert!((d.drc_db(2) - (-11.25)).abs() < 1e-4, "major sync clobbered RF DRC: {}", d.drc_db(2));
        // After restart(), startup seeding is re-armed.
        d.restart();
        assert!(!d.drc_initialized);
        assert_eq!(d.drc_db(1), 0.0);
        assert_eq!(d.drc_db(2), 0.0);
        assert_eq!(d.drc_db(0), 0.0);
        assert_eq!(d.drc_db(99), 0.0);
        // Also cover dialnorm_gain_db, samples_per_75ms, ask(Want::Objects/Looking), output/oamd.
        assert_eq!(dialnorm_gain_db(0), 0.0);
        assert!((dialnorm_gain_db(27) - (-4.0)).abs() < 1e-4);
        assert_eq!(dialnorm_gain_db(40), 0.0);
        assert_eq!(samples_per_75ms(48_000), 3600);
        d.ask(Want::Objects);
        d.ask(Want::Looking);
        d.push_bytes(&one[0]);
        assert!(matches!(d.next(true), Step::Decoded(_)));
        assert!(d.output().is_some());
        assert!(d.oamd().is_empty());
    }
}
