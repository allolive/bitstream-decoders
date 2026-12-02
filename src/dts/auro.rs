// SPDX-License-Identifier: LGPL-3.0-or-later
//! The block delay of every DTS stream, and Auro-3D on a Master Audio carrier.
//!
//! An Auro-3D disc hides its height layer in the low bits of an ordinary
//! lossless 5.1 or 7.1 track: the encoder folds the heights into the carrier
//! and replaces the lowest 3 to 14 bits of every sample, block by block, with
//! a side channel that says how and carries the residuals a decoder needs to
//! undo the fold (the vendored `auro` crate reads it). The carrier plays as
//! plain surround anywhere, so only a bit-exact decode of it carries the
//! heights: the lossless frame of `dca`, never the core standing in for it.
//!
//! A block decodes once its last sample is in, and a block is at most
//! `DELAY` samples, so every stream of DTS frames with an extension substream (no objects;
//! the core alone has no lossless samples and starts no stream) leaves this
//! stage `DELAY` samples late, Auro-3D or not, from its first frame to its
//! last: the delay never changes while a stream plays, and `delay_frames`
//! says it from the first frame (the latency told Kodi counts it, so the
//! picture is placed to match). Each frame leaves with as many samples as
//! came in; the first `DELAY` of a stream are silence, as before it.
//!
//! The stage sits after the decode, before any gain. A stream is the
//! channels and the rate of the frame that starts it. It watches its lossless
//! frames for an Auro block (a sync, a CRC-16, a configuration naming the
//! layout the encoder was fed); three agreeing blocks latch it. From then on
//! the carrier goes through the `auro` unfolder and the frame leaves as the
//! original layout (the bed with the heights taken out of it, then the
//! heights): the front, back and LFE channels under their names, the
//! surrounds, the heights and the top as directions at Auro's own positions,
//! panned over whatever speakers the set has. The sound is the carrier's
//! throughout; the heights come in over it.
//!
//! # Inputs
//!
//! | input                                                 | output                                    | state after |
//! |-------------------------------------------------------|-------------------------------------------|-------------|
//! | the stream is DTS:X (`x_declared`)                    | as it comes, not delayed (its objects move from frame to frame) | no stream |
//! | no stream, a frame with no extension substream (the core alone: `holds`) | as it comes, not delayed (no lossless samples, so no Auro-3D) | no stream, the core alone |
//! | the core alone, a frame with an extension substream (`core_alone`) | decoded as its core, not delayed: a DEFECT, counted and said (the delay cannot start without a gap) | the same, until a seek |
//! | first frame, another rate, other channels, or a lossless frame of other channels (`New`) | a stream starts: the frame delayed, silence first | searching |
//! | lossless, the stream's channels and rate (`Carrier`)  | delayed, as the original layout once latched | same |
//! | core or lossy, same rate, channels among the stream's (`StandIn`) | delayed, fed by channel name (a channel it lacks is silent, as the router plays a 5.1 source: its surrounds on the one speaker nearest, the backs silent); latched: its block fails and plays as authored, the heights fading out | same; quiet counts |
//! | lost frame (`lost`)                                   | as a stand-in of silence: the hole is heard once, `DELAY` later | same |
//! | gap or pause (`gap`)                                  | the stream goes on: the delay's sound plays out, what follows at its level (never faded in); the unfolder and the search start again | same |
//! | seek (`forget`)                                       | the next frame starts a stream            | no stream   |
//! | no block validates for two seconds, latched           | the heights have faded out: the carrier, as its own layout | searching |
//!
//! A stream is searched for two seconds (ten once a block has validated), then
//! left alone until it ends. A latch is a layout change only (the sound is the
//! carrier before and after), so there is no blend and no step in the delay.
//!
//! The heights and the bed with them taken out take over from the carrier as
//! authored, over BLEND samples, from the first sample a decoded block gives
//! (after a latch or a stand-in); where blocks stop, the difference is held
//! and faded out over the same ramp.

use super::{Class, Decoded};
use crate::pcm::RATE;
use auro::{Detection, Detector, StreamId, Unfolder, block::MAX_BLOCK, unfold::MAX_PUSH};

/// A 24-bit sample as `dca` gives it: full scale 1.0 is 2^23.
const SCALE: f32 = 8_388_608.0;

/// A frame channel as the 24-bit integers `auro` reads.
fn to_ints(p: &[f32], into: &mut Vec<i32>) {
    into.clear();
    into.extend(p.iter().map(|&x| (x * SCALE).round() as i32));
}

/// The `auro` stream a bed channel of ours is, by name.
fn stream_of(label: &str) -> Option<StreamId> {
    Some(StreamId(match label {
        "L" => 0,
        "R" => 1,
        "C" => 2,
        "LFE" => 3,
        "Ls" => 4,
        "Rs" => 5,
        "Cb" => 6,
        "Lb" => 7,
        "Rb" => 8,
        // the rear pair of a 7.1 bed that has its sides too
        "Lrs" => 7,
        "Rrs" => 8,
        _ => return None,
    }))
}

/// Where an `auro` stream plays: a channel of ours by its name (the ones
/// every layout names the same: the front three, the back, the LFE), or a
/// direction, azimuth (negative left) and elevation in degrees, Auro's own
/// nominal positions (Home Theater Setup Guidelines, Table 3). A direction is
/// panned over the speakers the set has (by the renderer, the way
/// DTS:X's objects are): nothing here depends on which speakers that is.
enum Seat {
    Named(&'static str),
    At(f64, f64),
}

fn place_of(id: StreamId) -> Option<Seat> {
    use Seat::{At, Named};
    Some(match id.0 {
        0 => Named("L"),
        1 => Named("R"),
        2 => Named("C"),
        3 => Named("LFE"),
        4 => At(-110.0, 0.0),
        5 => At(110.0, 0.0),
        6 => Named("Cb"),
        7 => Named("Lb"),
        8 => Named("Rb"),
        9 => At(-30.0, 30.0),
        10 => At(30.0, 30.0),
        11 => At(0.0, 30.0),
        12 => At(0.0, 90.0),
        13 => At(-110.0, 30.0),
        14 => At(110.0, 30.0),
        _ => return None,
    })
}

/// Samples of a stream's sound the stage delays it by: the longest block.
pub const DELAY: usize = MAX_BLOCK;
/// Samples over which a decoded block's sound takes over from the carrier as
/// authored (and back), and a source change is bridged: 5.3 ms at 48 kHz.
const BLEND: usize = 256;
/// Seconds of a stream searched for an Auro-3D block before it is taken for
/// plain, and the seconds it is searched once a block has validated.
const GIVE_UP_S: usize = 2;
const SEARCH_S: usize = 10;
/// Seconds without a block that validates before a latched stream is taken
/// for another one (a later item of a playlist with the same channels, or a
/// lossy one).
const STARVED_S: usize = 2;

/// The delay as the latency told Kodi counts it: frames at 48 kHz, whatever
/// the stream's rate.
fn told(rate: u32) -> f64 {
    DELAY as f64 * 48_000.0 / f64::from(rate.max(1))
}

/// The recent samples of each carrier channel, in a ring each: what the
/// delayed sound is made of while it starts (the sound of a block earlier).
#[derive(Default)]
struct Tail {
    ch: Vec<Ring>,
}

#[derive(Default)]
struct Ring {
    buf: Vec<f32>,
    /// Samples pushed since the last `clear`: the next goes at `count % buf.len()`.
    count: u64,
}

impl Tail {
    /// What it keeps behind the frame it was given: the delay.
    const HISTORY: usize = DELAY;

    fn clear(&mut self) {
        self.ch.iter_mut().for_each(|r| r.count = 0);
    }

    fn ring(&mut self, c: usize, n: usize) -> &mut Ring {
        if self.ch.len() <= c {
            self.ch.resize_with(c + 1, Ring::default);
        }
        let r = &mut self.ch[c];
        let want = Self::HISTORY + n;
        if r.buf.len() < want {
            // a longer frame than any before: what is kept moves to a longer ring
            let old = std::mem::replace(&mut r.buf, vec![0.0; want]);
            let keep = old.len().min(r.count as usize);
            for k in 0..keep {
                let a = r.count - keep as u64 + k as u64;
                r.buf[(a % want as u64) as usize] = old[(a % old.len() as u64) as usize];
            }
        }
        r
    }

    fn push(&mut self, c: usize, samples: &[f32]) {
        let r = self.ring(c, samples.len());
        let cap = r.buf.len();
        let mut at = (r.count % cap as u64) as usize;
        let mut rest = samples;
        while !rest.is_empty() {
            let k = rest.len().min(cap - at);
            r.buf[at..at + k].copy_from_slice(&rest[..k]);
            rest = &rest[k..];
            at = (at + k) % cap;
        }
        r.count += samples.len() as u64;
    }

    /// Sample `i` of the last `n` pushed to channel `c`, `delay` samples
    /// earlier (silence where nothing is kept: the start of a stream).
    #[cfg(test)]
    fn delayed(&self, c: usize, n: usize, i: usize, delay: usize) -> f32 {
        let mut v = Vec::new();
        self.extend_delayed(c, n, delay, i, 1, &mut v);
        v[0]
    }

    /// Appends `len` samples of the last `n` pushed to channel `c`, from sample
    /// `from` of them, `delay` samples earlier: at most two slices of the ring
    /// (silence where nothing is kept: the start of a stream).
    fn extend_delayed(&self, c: usize, n: usize, delay: usize, from: usize, len: usize, out: &mut Vec<f32>) {
        let Some(r) = self.ch.get(c).filter(|r| !r.buf.is_empty()) else {
            out.resize(out.len() + len, 0.0);
            return;
        };
        let cap = r.buf.len() as i64;
        let count = r.count as i64;
        // absolute position of the first sample wanted; before `oldest` nothing is kept
        let mut a = count + from as i64 - (n + delay) as i64;
        let end = a + len as i64;
        let oldest = (count - cap).max(0);
        let silent = (oldest - a).clamp(0, len as i64);
        out.resize(out.len() + silent as usize, 0.0);
        a += silent;
        while a < end {
            let at = (a % cap) as usize;
            let k = ((end - a) as usize).min(r.buf.len() - at);
            out.extend_from_slice(&r.buf[at..at + k]);
            a += k as i64;
        }
    }

    /// The channels as `map` says: new channel `j` is the old one `map[j]`, or
    /// nothing kept where it says none.
    fn remap(&mut self, map: &[Option<usize>]) {
        let mut old = std::mem::take(&mut self.ch);
        self.ch = map.iter().map(|m| m.and_then(|i| old.get_mut(i)).map(std::mem::take).unwrap_or_default()).collect();
    }

    /// Samples kept of channel `c`.
    #[cfg(test)]
    fn len(&self, c: usize) -> usize {
        self.ch.get(c).map_or(0, |r| (r.count as usize).min(r.buf.len()))
    }
}

/// A latched Auro-3D carrier: what the unfolder gives and where each of its
/// outputs plays.
struct Latched {
    /// The carrier's channels as `auro` numbers them (what an unfolder is made for).
    ids: Vec<StreamId>,
    /// The layout it was authored in.
    #[cfg_attr(not(test), allow(dead_code))]
    layout: Option<&'static str>,
    unfolder: Unfolder,
    /// The streams that play, the named ones first, then the directions.
    outputs: Vec<StreamId>,
    /// Where each output is among the carrier's channels (the heights are in
    /// none: they are the unfolder's alone).
    src: Vec<Option<usize>>,
    labels: Vec<&'static str>,
    objects: Vec<crate::Polar>,
    /// Samples of the unfolder's delay still to come, in which the sound is
    /// the carrier from `DELAY` earlier.
    owed: usize,
    taken: Vec<i32>,
    /// Blocks that validated, as of the last frame, and the samples since
    /// that number last grew.
    valid: u64,
    quiet: usize,
    /// How far the unfolder's sound has taken over from the carrier as
    /// authored: up from the first sample a decoded block gives, down from
    /// the first one it does not (a stand-in, a damaged block), a block's
    /// BLEND samples each way.
    w: Vec<f32>,
    /// Each output's last difference of the unfolder from the carrier as
    /// authored (the heights, and the bed with them taken out), which the
    /// weight takes down when the blocks stop.
    held: Vec<f32>,
    /// Per sample and output of a frame: given by a decoded block.
    decoded: Vec<bool>,
    /// The delayed carrier of a frame, one output's worth.
    scratch: Vec<f32>,
}

impl Latched {
    /// As made: the unfolder starts again (its storage kept), the delay is owed, nothing is
    /// held of the sound before.
    fn restart(&mut self) {
        self.unfolder.reset();
        self.owed = DELAY;
        self.valid = 0;
        self.quiet = 0;
        self.w.fill(0.0);
        self.held.fill(0.0);
        self.decoded.clear();
    }
}

/// Where a carrier channel's samples come from in a frame.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Feed {
    Own,
    /// The frame has none (a 5.1 stand-in has no backs: the router plays its
    /// surrounds on the one speaker nearest and the backs silent).
    Silence,
}

/// The frames of one stream: its channels, rate, what it is searched for and
/// what it has latched.
struct Stream {
    /// Frames of it are still coming (not since a seek): its allocations are
    /// kept for the next stream.
    live: bool,
    labels: Vec<&'static str>,
    rate: u32,
    /// Elements its frames have at a rate the engine resamples (0: its own): a stream
    /// that was Auro-3D keeps the width it had, so the resampler is not made again
    /// where it latches again after a seek.
    pad: usize,
    /// Seconds searched, and whether that was long enough: it is not Auro-3D.
    seen: usize,
    plain: bool,
    latched: Option<Latched>,
    /// Per carrier channel: what it was fed from last frame (its own, silence),
    /// its last sample, and the samples of the bridge from the old source to
    /// the new one done so far.
    kinds: Vec<Feed>,
    last: Vec<f32>,
    bridged: Vec<usize>,
}

impl Stream {
    fn new(out: &Decoded) -> Self {
        let mut s = Self { live: false, labels: Vec::new(), rate: 0, pad: 0, seen: 0, plain: false, latched: None, kinds: Vec::new(), last: Vec::new(), bridged: Vec::new() };
        s.restart(out);
        s
    }

    /// The stream a frame starts, in the room of the last.
    fn restart(&mut self, out: &Decoded) {
        self.live = true;
        self.pad = 0;
        self.labels.clear();
        self.labels.extend_from_slice(&out.labels);
        self.rate = out.rate;
        self.seen = 0;
        self.plain = false;
        self.latched = None;
        self.kinds.clear();
        self.last.clear();
        self.bridged.clear();
    }
}

/// What a frame is to the stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// A lossless frame of the stream's channels and rate.
    Carrier,
    /// What stands in for one: a core or lossy frame at the stream's rate whose
    /// channels are among its.
    StandIn,
    /// The stream has more channels than it had (the lossless frames after the core that
    /// played while they were buffering): the same stream, the new channels from silence.
    Grow,
    /// Another stream: a frame that starts one, another rate, other channels.
    New,
}

pub struct Auro {
    detector: Option<Detector>,
    stream: Option<Stream>,
    tail: Tail,
    /// The unfolder of the last latch, kept for the next of the same carrier: a seek
    /// or a stream's end does not free (and a latch allocate) its storage.
    spare: Option<Latched>,
    /// Where each stream started with its own channels and rate it was Auro-3D, and how
    /// wide its frames were then (`Stream::pad`).
    width: Option<(Vec<&'static str>, u32, usize)>,
    ints: Vec<i32>,
    /// A channel's samples as fed (`run`).
    feed: Vec<f32>,
    /// Where `run` stood when it began (each ring's count, each channel's last sample), while
    /// it runs: a panic inside it puts the stage back there.
    marked: bool,
    mark: Vec<u64>,
    mark_last: Vec<f32>,
    /// A stream of the core alone plays (undelayed: `core_alone`), until a seek.
    alone: bool,
    /// Frames with an extension substream that came inside a stream of the core alone and
    /// were played as their core (`core_alone`: a DEFECT, said once a stream).
    pub late_substreams: u64,
    said: bool,
}

impl Default for Auro {
    fn default() -> Self {
        Self::new()
    }
}

impl Auro {
    pub fn new() -> Self {
        Self { detector: None, stream: None, tail: Tail::default(), spare: None, width: None, ints: Vec::new(), feed: Vec::new(), marked: false, mark: Vec::new(), mark_last: Vec::new(), alone: false, late_substreams: 0, said: false }
    }

    #[cfg(test)]
    fn latched(&self) -> Option<&Latched> {
        self.stream.as_ref().filter(|s| s.live).and_then(|s| s.latched.as_ref())
    }

    /// The layout the stream was authored in, once the stage has latched
    /// (`7.1_5H_1T`, `5.1_4H`...).
    #[cfg(test)]
    pub fn layout(&self) -> Option<&'static str> {
        self.latched().and_then(|l| l.layout)
    }

    /// Blocks the unfolder could not decode (their carrier played as authored).
    #[cfg(test)]
    pub fn decode_errors(&self) -> u64 {
        self.latched().map_or(0, |l| l.unfolder.decode_errors())
    }

    /// The latch of the stream, if any, kept for the next.
    fn stash(&mut self) {
        if let Some(l) = self.stream.as_mut().and_then(|s| s.latched.take()) {
            self.spare = Some(l);
        }
    }

    /// Whether a stream is held (delayed): a frame of the core alone, with no extension
    /// substream, starts none (`DcaCore`: it has no lossless samples to carry Auro-3D), and
    /// plays as it comes; within a stream held it stands in, as ever.
    pub fn holds(&self) -> bool {
        self.stream.as_ref().is_some_and(|s| s.live)
    }

    /// Whether a frame (`extended`: it has an extension substream) is to be decoded as the
    /// core it carries. A stream that began with the core alone plays undelayed; the block
    /// delay could only start in it with a gap (silence under a playing stream), so a frame
    /// with a substream that comes in it is played as its core, undelayed, not searched for
    /// Auro-3D: a DEFECT, counted (`late_substreams`) and said once a stream, until a seek
    /// (`forget`) starts a stream again. No source sends it: Kodi's core passthrough never
    /// carries a substream, and its DTS-HD passthrough sends one in every frame.
    pub fn core_alone(&mut self, extended: bool) -> bool {
        if self.holds() {
            return false;
        }
        if !extended {
            self.alone = true;
            return false;
        }
        if !self.alone {
            return false;
        }
        self.late_substreams += 1;
        if !std::mem::replace(&mut self.said, true) {
            crate::log::say(format_args!(
                "DTS: DEFECT: an extension substream in a stream that began as the core alone: its frames play as their core, undelayed, no Auro-3D, until a seek"
            ));
        }
        true
    }

    /// After a gap in the capture or a pause: the stream goes on, what it held of the
    /// sound before (the delay) still plays, and what comes after the gap plays at its
    /// level from its first sample (never faded in). What is not continuous over a gap starts again: the unfolder (its
    /// blocks), the search.
    pub fn gap(&mut self) {
        if let Some(d) = self.detector.as_mut() {
            d.reset();
        }
        let Some(s) = self.stream.as_mut().filter(|s| s.live) else { return };
        if let Some(l) = s.latched.as_mut() {
            l.restart();
        }
    }

    /// Back from a seek: what the stage holds of the place before is gone and the next
    /// frame starts a stream (its delay starts again, with silence first; the latch is
    /// found again within a few frames).
    pub fn forget(&mut self) {
        (self.alone, self.said) = (false, false);
        self.stash();
        if let Some(s) = self.stream.as_mut() {
            s.live = false;
        }
        self.tail.clear();
        if let Some(d) = self.detector.as_mut() {
            d.reset();
        }
    }

    /// A frame was lost and `out` is its silence (the last good frame's rate and
    /// channels): it takes the place of the frame in the stream, as a stand-in that has
    /// none of the channels (they ramp to silence and back, as the chain does for a
    /// hole), so the slot plays what the delay owes it and the hole is heard once,
    /// `DELAY` later, where it belongs. The unfolder keeps its time (the same number of
    /// samples went in), the blocks over the hole play as authored.
    pub fn lost(&mut self, out: &mut Decoded) {
        if !self.stream.as_ref().is_some_and(|s| s.live && s.rate == out.rate) {
            return;
        }
        out.labels.clear();
        out.objects.clear();
        // it carries sound now: no ramp down for a hole
        out.lost = false;
        self.run(out, false);
    }

    /// The latched stage of a detection: the layout was checked, the named
    /// channels come first, then the directions. The last latch's storage is used again
    /// if it was of the same carrier and layout.
    fn latch(spare: &mut Option<Latched>, detection: &Detection, ids: &[StreamId]) -> Latched {
        let all = detection.original.streams().map(|s| s.as_slice().to_vec()).unwrap_or_default();
        let (mut outputs, mut labels, mut tail, mut objects) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for id in all.into_iter().map(StreamId) {
            match place_of(id) {
                Some(Seat::Named(n)) => {
                    outputs.push(id);
                    labels.push(n);
                }
                Some(Seat::At(az, el)) => {
                    tail.push(id);
                    objects.push(crate::Polar::new(az, el));
                }
                None => {}
            }
        }
        outputs.extend(tail);
        if let Some(mut l) = spare.take().filter(|l| l.ids == ids && l.outputs == outputs) {
            l.restart();
            return l;
        }
        let src = outputs.iter().map(|o| ids.iter().position(|i| i == o)).collect();
        Latched {
            ids: ids.to_vec(),
            layout: detection.original.name(),
            unfolder: Unfolder::new(ids, &outputs),
            w: vec![0.0; outputs.len()],
            held: vec![0.0; outputs.len()],
            outputs,
            src,
            labels,
            objects,
            owed: DELAY,
            taken: Vec::new(),
            valid: 0,
            quiet: 0,
            decoded: Vec::new(),
            scratch: Vec::new(),
        }
    }

    /// What a frame is to the stream it comes in.
    fn kind(s: Option<&Stream>, out: &Decoded, exact: bool) -> Kind {
        let Some(s) = s.filter(|s| s.live) else { return Kind::New };
        if s.rate != out.rate {
            return Kind::New;
        }
        let within = out.labels.iter().all(|x| s.labels.contains(x));
        let covers = s.labels.iter().all(|x| out.labels.contains(x));
        match (exact, within, covers) {
            (true, true, true) if s.labels == out.labels => Kind::Carrier,
            (false, true, _) => Kind::StandIn,
            (_, false, true) => Kind::Grow,
            _ => Kind::New,
        }
    }

    /// The stream has the channels of `out` too: the ones it had keep their sound, the
    /// new ones come in from silence. A lossless frame gives the carrier's own order.
    fn grow(&mut self, out: &Decoded, exact: bool) {
        self.stash();
        let Some(s) = self.stream.as_mut() else { return };
        let mut labels: Vec<&'static str> = if exact { out.labels.clone() } else { s.labels.clone() };
        for l in &out.labels {
            if !labels.contains(l) {
                labels.push(l);
            }
        }
        let map: Vec<Option<usize>> = labels.iter().map(|n| s.labels.iter().position(|x| x == n)).collect();
        self.tail.remap(&map);
        let (kinds, last, bridged) = (std::mem::take(&mut s.kinds), std::mem::take(&mut s.last), std::mem::take(&mut s.bridged));
        for m in &map {
            // a channel that is new plays at its level from its first sample: never faded in
            let old = m.filter(|&i| i < kinds.len());
            s.kinds.push(old.map_or(Feed::Silence, |i| kinds[i]));
            s.last.push(old.map_or(0.0, |i| last[i]));
            s.bridged.push(old.map_or(BLEND, |i| bridged[i]));
        }
        s.labels = labels;
        s.seen = 0;
        s.plain = false;
        if let Some(d) = self.detector.as_mut() {
            d.reset();
        }
    }

    /// A stream at a rate the engine resamples that was Auro-3D keeps the width it had (a
    /// core, or the carrier of a 7.1 as 5.1, is within the channels it had).
    fn pad(&mut self, out: &Decoded) {
        let w = self.width.as_ref().filter(|(l, r, _)| *r == out.rate && out.labels.iter().all(|x| l.contains(x))).map(|w| w.2);
        if let (Some(s), Some(w)) = (self.stream.as_mut(), w) {
            s.pad = s.pad.max(w);
        }
    }

    /// One frame of DTS: delayed by `DELAY`, and in an Auro-3D stream the
    /// original layout in its place (same samples, same rate). What it does
    /// with each frame is the module doc's table.
    pub fn process(&mut self, out: &mut Decoded, x_declared: bool) {
        self.frame(out, false, x_declared);
    }

    /// A lossless frame that was silenced (the first after a seek, decoded without its
    /// history): it is a hole in the stream, which ramps to silence and back, as a lost
    /// frame's does, not a step.
    pub fn muted(&mut self, out: &mut Decoded, x_declared: bool) {
        self.frame(out, true, x_declared);
    }

    /// A frame's decode panicked: the channels it pushed before it did are one frame ahead
    /// of the others. They go back to the lowest count (the frame's place is then taken by
    /// its silence, `lost`), what is kept of the sound before stays.
    pub fn panicked(&mut self) {
        // a panic inside `run`: every channel back to where the frame found it (the frame's
        // place is then taken by its silence, `lost`, so the delay is what it is told)
        if std::mem::take(&mut self.marked) {
            for (r, &c) in self.tail.ch.iter_mut().zip(&self.mark) {
                r.count = c;
            }
            if let Some(s) = self.stream.as_mut() {
                let k = s.last.len().min(self.mark_last.len());
                s.last[..k].copy_from_slice(&self.mark_last[..k]);
            }
        }
        let m = self.stream.as_ref().filter(|s| s.live).map_or(0, |s| s.labels.len());
        if let Some(low) = self.tail.ch.iter().take(m).map(|r| r.count).min() {
            self.tail.ch.iter_mut().take(m).for_each(|r| r.count = low);
        }
        self.gap();
    }

    /// `x_declared`: the stream is DTS:X (`DcaCore` decides: from its asset descriptor, the
    /// objects or the class its frames carry); it is not delayed and holds no stream here.
    fn frame(&mut self, out: &mut Decoded, muted: bool, x_declared: bool) {
        let (n, ch) = (out.samples, out.labels.len());
        if n == 0 || ch == 0 {
            return;
        }
        // only a lossless frame is the carrier bit for bit
        let lossless = out.class == Class::Ma && !out.fallback && !out.lost;
        let exact = lossless && !muted;
        // DTS:X is not delayed: its objects move from frame to frame
        if x_declared {
            self.forget();
            return;
        }
        let kind = Self::kind(self.stream.as_ref(), out, exact);
        match kind {
            Kind::New => {
                self.stash();
                self.tail.clear();
                if let Some(d) = self.detector.as_mut() {
                    d.reset();
                }
                match self.stream.as_mut() {
                    Some(s) => s.restart(out),
                    None => self.stream = Some(Stream::new(out)),
                }
                self.pad(out);
            }
            Kind::Grow => {
                self.grow(out, lossless);
                self.pad(out);
            }
            Kind::Carrier | Kind::StandIn => {}
        }
        if kind == Kind::StandIn {
            // not the carrier's bits: the detector's blocks are not continuous over it
            if let Some(d) = self.detector.as_mut() {
                d.reset();
            }
        } else if exact {
            self.search(out);
        }
        if muted {
            out.labels.clear();
            out.objects.clear();
        }
        self.run(out, exact);
    }

    /// Looks for an Auro block in a lossless frame of a stream that is not
    /// latched; a stream searched long enough with none is left alone.
    fn search(&mut self, out: &Decoded) {
        let Self { detector, stream, ints, spare, width, .. } = self;
        let Some(s) = stream.as_mut().filter(|s| s.latched.is_none() && !s.plain) else { return };
        let (n, ch) = (out.samples, out.labels.len());
        let det = match detector {
            Some(d) if d.channel_count() == ch => d,
            slot => slot.insert(Detector::new(ch)),
        };
        let mut found = None;
        for (k, p) in out.pcm.iter().take(ch).enumerate() {
            to_ints(&p[..n], ints);
            if let Some(d) = det.push(k, ints) {
                found = Some(d);
            }
        }
        s.seen += n;
        // searched and not Auro-3D: its carrier is not padded for the next
        let give_up = |s: &mut Stream, det: &mut Detector, width: &mut Option<(Vec<&'static str>, u32, usize)>| {
            s.plain = true;
            det.reset();
            *width = None;
        };
        let Some(detection) = found else {
            let sighted = (0..ch).any(|k| det.stats(k).valid_blocks > 0);
            let limit = out.rate as usize * if sighted { SEARCH_S } else { GIVE_UP_S };
            if s.seen >= limit {
                give_up(s, det, width);
            }
            return;
        };
        let ids: Option<Vec<StreamId>> = s.labels.iter().map(|l| stream_of(l)).collect();
        let (Some(ids), Some(carrier), Some(original)) = (ids, detection.carrier.streams(), detection.original.streams()) else {
            return give_up(s, det, width);
        };
        // the carrier the stream says it is is the channels the frame has
        let mask = |it: &mut dyn Iterator<Item = u8>| it.fold(0u16, |m, i| m | 1 << i);
        if mask(&mut ids.iter().map(|i| i.0)) != mask(&mut carrier.as_slice().iter().copied()) || original.as_slice().iter().any(|&i| place_of(StreamId(i)).is_none()) {
            return give_up(s, det, width);
        }
        // latched: the detector is not needed until the stream ends
        det.reset();
        let l = Self::latch(spare, &detection, &ids);
        if out.rate != RATE {
            // the width it has from now on, also after a seek (`Stream::pad`)
            s.pad = l.labels.len() + l.objects.len();
            *width = Some((s.labels.clone(), s.rate, s.pad));
        }
        s.latched = Some(l);
    }

    /// A frame of the stream: its channels by name (the carrier's, or what
    /// stands in for it; a channel it has not is silent) go into the delay and
    /// the unfolder, and the frame leaves delayed. The unfolder is fed all of
    /// them, so its time goes on: a span that is not the carrier fails its
    /// blocks and plays as it is.
    fn run(&mut self, out: &mut Decoded, exact: bool) {
        self.mark();
        self.run_frame(out, exact);
        self.marked = false;
    }

    fn mark(&mut self) {
        let Some(s) = self.stream.as_ref() else { return };
        self.mark.clear();
        self.mark.extend((0..s.labels.len()).map(|c| self.tail.ch.get(c).map_or(0, |r| r.count)));
        self.mark_last.clear();
        self.mark_last.extend_from_slice(&s.last);
        self.marked = true;
    }

    fn run_frame(&mut self, out: &mut Decoded, exact: bool) {
        let n = out.samples;
        let Self { detector, stream, tail, ints, feed, spare, .. } = self;
        let Some(s) = stream.as_mut() else { return };
        for c in 0..s.labels.len() {
            // a channel the frame has not is silent (a 5.1 core in a 7.1 carrier has no
            // backs, a lost frame none; the bridge below ramps them, no step)
            let from = out.labels.iter().position(|x| *x == s.labels[c]);
            let kind = if from.is_some() { Feed::Own } else { Feed::Silence };
            feed.clear();
            match from {
                Some(k) => feed.extend_from_slice(&out.pcm[k][..n]),
                None => feed.resize(n, 0.0),
            }
            if s.kinds.len() <= c {
                s.kinds.resize(c + 1, kind);
                s.last.resize(c + 1, 0.0);
                s.bridged.resize(c + 1, BLEND);
            }
            // the source goes silent (a stand-in that lacks the channel, a lost frame): from the
            // last sample fed down to silence over BLEND samples, no step; sound coming back
            // plays at its level from its first sample, never faded in
            if s.kinds[c] != kind {
                s.bridged[c] = if kind == Feed::Silence { 0 } else { BLEND };
            }
            s.kinds[c] = kind;
            // the unfolder is fed the samples as they are (its blocks are the carrier's bits)
            if let Some(l) = s.latched.as_mut() {
                to_ints(feed, ints);
                for chunk in ints.chunks(MAX_PUSH) {
                    l.unfolder.push(c, chunk);
                }
            }
            // only what is kept for the delayed sound is ramped
            let from_value = s.last[c];
            for (i, x) in feed.iter_mut().enumerate() {
                let d = s.bridged[c] + i;
                if d >= BLEND {
                    break;
                }
                let t = (d + 1) as f32 / BLEND as f32;
                *x = from_value * (1.0 - t) + *x * t;
            }
            s.bridged[c] = (s.bridged[c] + n).min(BLEND);
            s.last[c] = feed.last().copied().unwrap_or(0.0);
            tail.push(c, feed);
        }
        out.delay_frames = told(s.rate);
        let Some(l) = s.latched.as_mut() else {
            Self::plain(s, tail, out);
            return;
        };
        // blocks stopped validating (a stand-in is not the carrier): another
        // stream of the same channels, or a lossy one
        let valid: u64 = (0..l.unfolder.carrier_count()).map(|k| l.unfolder.stats(k).valid_blocks).sum();
        if exact && valid != l.valid {
            (l.valid, l.quiet) = (valid, 0);
        } else {
            l.quiet += n;
        }
        if l.quiet > STARVED_S * s.rate as usize {
            // the heights have faded out by now: the carrier, under its own layout
            (s.seen, s.plain) = (0, false);
            if let Some(d) = detector.as_mut() {
                d.reset();
            }
            Self::plain(s, tail, out);
            *spare = s.latched.take();
            return;
        }
        Self::unfold(l, tail, out);
    }

    /// The frame as the stream's own layout, as many samples out as in: the carrier from
    /// `DELAY` earlier.
    fn plain(s: &Stream, tail: &Tail, out: &mut Decoded) {
        let (n, m) = (out.samples, s.labels.len());
        let width = if s.rate == RATE { m } else { m.max(s.pad) };
        out.pcm.resize_with(width.max(out.pcm.len()), Vec::new);
        for (c, p) in out.pcm.iter_mut().take(m).enumerate() {
            p.clear();
            tail.extend_delayed(c, n, DELAY, 0, n, p);
        }
        // a width that stays what it was: silent elements nowhere
        for p in out.pcm.iter_mut().take(width).skip(m) {
            p.clear();
            p.resize(n, 0.0);
        }
        out.labels.clear();
        out.labels.extend_from_slice(&s.labels);
        out.objects.clear();
        out.objects.resize(width - m, None);
    }

    /// The frame as the original layout, as many samples out as in: the
    /// unfolder's sound after the delay, before it the carrier from `DELAY`
    /// earlier. Where decoded blocks begin the heights fade in, the bed with
    /// them, and where they stop they fade out (`crossfade`): the bed is the
    /// carrier as authored without them, and neither side steps.
    fn unfold(e: &mut Latched, tail: &Tail, out: &mut Decoded) {
        let n = out.samples;
        let pad = e.owed.min(n);
        e.owed -= pad;
        let want = n - pad;
        let m = e.outputs.len();
        e.taken.resize(want * m, 0);
        let got = if want == 0 { 0 } else { e.unfolder.take_decoded(&e.outputs, &mut e.taken, &mut e.decoded).min(want) };
        out.pcm.resize_with(m.max(out.pcm.len()), Vec::new);
        let mut scratch = std::mem::take(&mut e.scratch);
        for (j, p) in out.pcm.iter_mut().take(m).enumerate() {
            p.clear();
            scratch.clear();
            match e.src[j] {
                Some(c) => {
                    tail.extend_delayed(c, n, DELAY, 0, pad, p);
                    tail.extend_delayed(c, n, DELAY, pad, got, &mut scratch);
                }
                None => {
                    p.resize(pad, 0.0);
                    scratch.resize(got, 0.0);
                }
            }
            p.extend((0..got).map(|i| {
                let decoded = e.decoded[i * m + j];
                e.w[j] = slew(e.w[j], decoded);
                crossfade(clamped(e.taken[i * m + j]), scratch[i], &mut e.held[j], e.w[j], decoded)
            }));
            p.resize(n, 0.0);
        }
        e.scratch = scratch;
        out.class = Class::Auro;
        out.labels.clear();
        out.labels.extend_from_slice(&e.labels);
        out.objects.clear();
        out.objects.extend(e.objects.iter().map(|&p| Some(p)));
    }
}

/// The weight of the unfolder's sound a sample later: up while a decoded
/// block gives the samples, down while none does, BLEND samples from one end
/// to the other.
fn slew(w: f32, decoded: bool) -> f32 {
    let step = 1.0 / BLEND as f32;
    if decoded { (w + step).min(1.0) } else { (w - step).max(0.0) }
}

/// One sample out: `v` is the unfolder's (the bed with the heights taken out
/// of it, or a height), `a` the carrier as authored (the heights folded into
/// the bed, none of them for a height). Where a decoded block gives `v` it
/// takes over from `a` as `w` rises, and where it stops (a stand-in, a damaged
/// frame) its last difference from `a` is held and faded out as `w` falls, so
/// the sound neither steps nor clicks at either end. `held` is that difference.
/// (Blocks are longer than BLEND, so a ramp finishes before the next turn.)
fn crossfade(v: f32, a: f32, held: &mut f32, w: f32, decoded: bool) -> f32 {
    if decoded {
        *held = v - a;
        if w >= 1.0 {
            return v;
        }
    }
    a + *held * w
}

/// An unfolder's sample as a float: a fold taken out of a loud bed can
/// leave the 24 bits, and clips there.
fn clamped(v: i32) -> f32 {
    crate::pcm::s24_to_f32(v.clamp(-(1 << 23), (1 << 23) - 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use auro::block::{MAX_BLOCK, SYNC_SAMPLES, bit_location, block_crc};

    struct Lcg(u32);

    impl Lcg {
        fn next(&mut self) -> i32 {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((self.0 >> 8) as i32) << 8 >> 8
        }
    }

    fn set_bit(samples: &mut [i32], idx: usize, bit: u32, value: u32) {
        let mask = 1i32 << bit;
        if value & 1 != 0 {
            samples[idx] |= mask;
        } else {
            samples[idx] &= !mask;
        }
    }

    struct Writer<'a> {
        samples: &'a mut [i32],
        m: usize,
        pos: usize,
    }

    impl Writer<'_> {
        fn put(&mut self, bits: u32, value: u32) {
            for i in (0..bits).rev() {
                let (idx, b) = bit_location(self.pos, self.m, true);
                set_bit(self.samples, idx, b, (value >> i) & 1);
                self.pos += 1;
            }
        }
    }

    /// One block of 1000 samples borrowing 3 bits that announces `config`
    /// and no stream: what a decoder sees at the start of a carrier before it
    /// has anything to unfold (the writer mirrors the reader's bit map, as
    /// the crate's own tests do).
    fn block(seed: u32, config: u8) -> Vec<i32> {
        block_sized(seed, config, 1000)
    }

    /// The same block at another size (a multiple of sixteen; the test header needs 3 bits a sample for at least 96 of them).
    fn block_sized(seed: u32, config: u8, size: usize) -> Vec<i32> {
        let m = 3usize;
        assert!(size <= MAX_BLOCK);
        let mut lcg = Lcg(seed);
        let mut s: Vec<i32> = (0..size).map(|_| lcg.next()).collect();
        for v in s.iter_mut().take(SYNC_SAMPLES) {
            *v &= !0b111;
            *v |= 1;
        }
        let size_code = if size == 1000 { 0x3D } else { ((size - 16) >> 4) as u32 };
        for i in 0..8 {
            set_bit(&mut s, i, 2, (size_code >> (7 - i)) & 1);
        }
        for i in 8..12 {
            set_bit(&mut s, i, 2, 0);
        }
        let width_code = 14 - m as u32;
        for i in 12..16 {
            set_bit(&mut s, i, 2, (width_code >> (15 - i)) & 1);
        }
        let mut w = Writer { samples: &mut s, m, pos: 48 };
        w.put(8, 1);
        w.put(8, 10);
        w.put(1, 0);
        w.put(1, 0);
        w.put(2, 0);
        w.put(4, 0);
        w.put(8, 3);
        w.put(8, 1);
        w.put(8, 5);
        w.put(8, 0);
        w.put(8, 0xFF);
        w.put(8, 0xFF);
        w.put(8, 0xFF);
        for _ in 0..4 {
            w.put(8, 0);
        }
        w.put(8, 1);
        w.put(8, 0x1E);
        w.put(8, u32::from(config));
        w.put(8, 0);
        let mut pos = 17 * m - 1;
        while pos < m * size {
            let (idx, b) = bit_location(pos, m, false);
            set_bit(&mut s, idx, b, 0);
            pos += SYNC_SAMPLES * m;
        }
        let crc = block_crc(&s);
        for i in 0..16 {
            set_bit(&mut s, i, 1, u32::from((crc >> (15 - i)) & 1));
        }
        s
    }

    const SEVEN_ONE: [&str; 8] = ["L", "R", "C", "LFE", "Ls", "Rs", "Lb", "Rb"];

    /// Frames of 512 samples of an 8 channel carrier: channel 0 holds the
    /// blocks (config 62: 7.1 carrying 7.1 and five heights and a top), the
    /// others are noise, as ints.
    fn carrier(frames: usize) -> Vec<Vec<i32>> {
        carrier_sized(frames, 1000)
    }

    fn carrier_sized(frames: usize, size: usize) -> Vec<Vec<i32>> {
        let mut ch0 = Vec::new();
        for seed in 0..(frames * 512 / size + 2) as u32 {
            ch0.extend(block_sized(100 + seed, 62, size));
        }
        let mut lcg = Lcg(5);
        (0..8).map(|c| if c == 0 { ch0.clone() } else { (0..ch0.len()).map(|_| lcg.next()).collect() }).collect()
    }

    fn frame(carrier: &[Vec<i32>], at: usize, class: Class) -> Decoded {
        let mut d = Decoded { samples: 512, rate: 48_000, class, labels: SEVEN_ONE.to_vec(), ..Default::default() };
        d.pcm = carrier.iter().map(|c| c[at..at + 512].iter().map(|&x| crate::pcm::s24_to_f32(x)).collect()).collect();
        d
    }

    /// What the stage leaves of carrier `ch` at `pos` (samples since the stream began).
    fn delayed_of(c: &[Vec<i32>], ch: usize, pos: usize) -> f32 {
        if pos < DELAY { 0.0 } else { crate::pcm::s24_to_f32(c[ch][pos - DELAY]) }
    }

    /// Every stream is delayed by one block (silence first), Auro-3D or not, the
    /// same from its first frame, the told delay with it; an Auro-3D one comes
    /// out as its original layout, the bed as authored (no stream was folded
    /// here, so the heights are silent) and no step where the layout changes.
    #[test]
    fn every_stream_is_delayed_and_an_auro_one_comes_out_as_its_original_layout() {
        let frames = 12;
        let c = carrier(frames);
        let mut plain = Auro::new();
        let mut lcg = Lcg(9);
        let noise: Vec<Vec<i32>> = (0..8).map(|_| (0..frames * 512).map(|_| lcg.next()).collect()).collect();
        let mut heard: Vec<Vec<f32>> = vec![Vec::new(); 8];
        for f in 0..frames {
            let mut d = frame(&noise, f * 512, Class::Ma);
            plain.process(&mut d, false);
            assert_eq!((d.labels.clone(), d.objects.len(), d.samples, d.delay_frames), (SEVEN_ONE.to_vec(), 0, 512, 4096.0), "frame {f}");
            for (k, p) in d.pcm.iter().take(8).enumerate() {
                heard[k].extend_from_slice(p);
            }
        }
        assert_eq!(plain.layout(), None);
        for (k, h) in heard.iter().enumerate() {
            assert!(h.iter().enumerate().all(|(i, &x)| x == delayed_of(&noise, k, i)), "plain channel {k}: its own samples, a block late, silence before");
        }

        let mut a = Auro::new();
        let mut heard: Vec<Vec<Vec<f32>>> = Vec::new();
        let mut shapes = Vec::new();
        let mut first = None;
        for f in 0..frames {
            let mut d = frame(&c, f * 512, Class::Ma);
            a.process(&mut d, false);
            assert_eq!((d.samples, d.delay_frames), (512, 4096.0), "frame {f}: the same delay told before and after the latch");
            shapes.push((d.labels.clone(), d.objects.clone()));
            if d.objects.len() == 8 && first.is_none() {
                first = Some(f);
            }
            heard.push(d.pcm.iter().take(d.labels.len() + d.objects.len()).cloned().collect());
        }
        let first = first.expect("latched");
        assert!((1..=6).contains(&first), "latched at frame {first}");
        assert_eq!(a.layout(), Some("7.1_5H_1T"));
        // the named channels (the layout's own order, the LFE last), then the
        // directions: the surrounds, the heights, the top
        let (names, objects) = &shapes[frames - 1];
        assert_eq!(names, &["L", "R", "C", "Lb", "Rb", "LFE"]);
        assert_eq!(objects.len(), 8);
        use crate::Polar;
        assert_eq!(objects[0], Some(Polar::new(-110.0, 0.0)));
        // left is negative x in the cube, as the renderer's own L is
        assert!(objects[0].unwrap().azimuth < 0.0 && objects[6].unwrap().azimuth > 0.0, "left and right");
        assert_eq!(objects[6], Some(Polar::new(110.0, 30.0)));
        assert_eq!(objects[7], Some(Polar::new(0.0, 90.0)));
        for f in 0..first {
            assert_eq!(shapes[f].0, SEVEN_ONE.to_vec(), "frame {f}: its own layout before the latch");
        }
        // the sound is the carrier throughout, a block late, whichever layout carries it
        // (a channel other than the one holding the blocks)
        for f in 0..frames {
            for i in 0..512 {
                let pos = f * 512 + i;
                if f < first {
                    for k in 1..8 {
                        assert_eq!(heard[f][k][i], delayed_of(&c, k, pos), "frame {f}, channel {k}");
                    }
                } else {
                    for (j, name) in names.iter().enumerate() {
                        let ch = SEVEN_ONE.iter().position(|n| n == name).unwrap();
                        if ch != 0 {
                            assert_eq!(heard[f][j][i], delayed_of(&c, ch, pos), "frame {f}, {name}");
                        }
                    }
                    for (j, ch) in [(0usize, 4usize), (1, 5)] {
                        // the surrounds, as directions
                        assert_eq!(heard[f][names.len() + j][i], delayed_of(&c, ch, pos), "frame {f}, direction {j}");
                    }
                    assert!(heard[f][names.len() + 2..].iter().all(|p| p[i] == 0.0), "no stream was folded: heights silent");
                }
            }
        }
    }

    /// Blocks the format allows are far shorter than BLEND (the size code reaches down to 32 samples; the 3-bit test header here needs 96): the
    /// stream still latches, the sound is the carrier a delay late with no step
    /// beyond the first frames, and the told delay never changes.
    #[test]
    fn blocks_shorter_than_the_blend_latch_and_play_the_carrier_delayed() {
        for size in [96usize, 128, 208, 240, 256, 272] {
            let frames = 40;
            let c = carrier_sized(frames, size);
            let mut a = Auro::new();
            let mut first = None;
            for f in 0..frames {
                let mut d = frame(&c, f * 512, Class::Ma);
                a.process(&mut d, false);
                assert_eq!((d.samples, d.delay_frames), (512, 4096.0), "size {size}, frame {f}");
                if d.objects.len() == 8 && first.is_none() {
                    first = Some(f);
                }
                if let Some(l) = first {
                    if f > l + 2 {
                        for (j, name) in d.labels.iter().enumerate() {
                            let ch = SEVEN_ONE.iter().position(|n| n == name).unwrap();
                            if ch != 0 {
                                for i in 0..512 {
                                    assert_eq!(d.pcm[j][i], delayed_of(&c, ch, f * 512 + i), "size {size}, frame {f}, {name}");
                                }
                            }
                        }
                    }
                }
            }
            assert!(first.is_some(), "size {size}: latched");
            assert_eq!(a.layout(), Some("7.1_5H_1T"), "size {size}");
        }
    }

    fn noise_frame(lcg: &mut Lcg, labels: &[&'static str]) -> Decoded {
        let n: Vec<Vec<i32>> = (0..labels.len()).map(|_| (0..512).map(|_| lcg.next()).collect()).collect();
        let mut d = frame(&n, 0, Class::Ma);
        d.labels = labels.to_vec();
        d
    }

    /// Where blocks stop for two seconds the stream is searched again and the
    /// heights are gone: its own layout again, the sound the carrier throughout,
    /// the delay told the same all along.
    #[test]
    fn a_stream_whose_blocks_stop_is_its_own_layout_again_with_the_same_delay() {
        let frames = 12;
        let c = carrier(frames);
        let mut a = Auro::new();
        let mut lcg = Lcg(31);
        let mut fed: Vec<Vec<f32>> = vec![Vec::new(); 8];
        let mut left_at = None;
        for f in 0..frames + 220 {
            let mut d = if f < frames { frame(&c, f * 512, Class::Ma) } else { noise_frame(&mut lcg, &SEVEN_ONE) };
            fed.iter_mut().zip(&d.pcm).for_each(|(h, p)| h.extend_from_slice(p));
            a.process(&mut d, false);
            assert_eq!(d.delay_frames, 4096.0, "frame {f}");
            if f >= frames && a.layout().is_none() {
                if left_at.is_none() {
                    left_at = Some(f - frames);
                }
                // its own layout, the carrier from a block earlier, every sample
                assert_eq!((d.labels.clone(), d.objects.len()), (SEVEN_ONE.to_vec(), 0));
                let end = fed[0].len();
                for k in 1..8 {
                    for i in 0..512 {
                        let t = (end - 512 + i) as i64 - 4096;
                        assert_eq!(d.pcm[k][i], if t < 0 { 0.0 } else { fed[k][t as usize] }, "frame {f}, channel {k}");
                    }
                }
            }
        }
        assert!(left_at.is_some_and(|f| (180..=200).contains(&f)), "left at {left_at:?}");
    }

    /// A lossy item (a core, or a High Resolution one) after an Auro-3D one
    /// leaves the latch the same way, under the same delay.
    #[test]
    fn a_lossy_item_after_an_auro_one_goes_on_under_the_same_delay() {
        let c = carrier(12);
        let mut a = Auro::new();
        for f in 0..12 {
            a.process(&mut frame(&c, f * 512, Class::Ma), false);
        }
        assert_eq!(a.layout(), Some("7.1_5H_1T"));
        let core = ["C", "L", "R", "Ls", "Rs", "LFE"];
        let mut lcg = Lcg(8);
        let mut ended = None;
        for f in 0..220 {
            let mut d = noise_frame(&mut lcg, &core);
            d.class = Class::Core;
            a.process(&mut d, false);
            assert_eq!(d.delay_frames, 4096.0, "frame {f}");
            if a.layout().is_none() && ended.is_none() {
                ended = Some(f);
                assert_eq!((d.labels.len(), d.objects.len()), (8, 0), "the stream's own layout, the backs silent");
            } else if ended.is_none() {
                assert_eq!((d.labels.len(), d.objects.len()), (6, 8), "frame {f}");
            }
        }
        assert!(ended.is_some_and(|f| (180..=200).contains(&f)), "ended at {ended:?}");
    }

    /// What the tail keeps behind a frame holds the block's delay and a blend,
    /// whatever the frame's length, and what it says of the past is right
    /// across the ring's wrap.
    #[test]
    fn the_tail_holds_a_block_and_a_blend_behind_any_frame() {
        for n in [512usize, 1000, 1024, 2048, 4096, 8192] {
            let mut t = Tail::default();
            // frame k holds the value k + 1 + i / 100000, so any sample says where it was
            let value = |k: usize, i: usize| (k + 1) as f32 + i as f32 / 100_000.0;
            for k in 0..30 {
                t.push(0, &(0..n).map(|i| value(k, i)).collect::<Vec<_>>());
            }
            let delay = MAX_BLOCK;
            for i in [0, n / 2, n - 1] {
                let from = 29 * n + i - delay;
                assert_eq!(t.delayed(0, n, i, delay), value(from / n, from % n), "frame of {n}, sample {i}");
            }
            // a run of samples, over the ring's wrap, as one
            let mut run = Vec::new();
            t.extend_delayed(0, n, delay, n / 3, n / 2, &mut run);
            for (k, &x) in run.iter().enumerate() {
                let from = 29 * n + n / 3 + k - delay;
                assert_eq!(x, value(from / n, from % n), "frame of {n}, run sample {k}");
            }
            assert!(t.len(0) <= Tail::HISTORY + n);
            // before anything was pushed, or past what is kept, it is silence
            assert_eq!(t.delayed(0, n, 0, Tail::HISTORY + n + 1), 0.0);
            t.clear();
            assert_eq!(t.delayed(0, n, 0, 1), 0.0);
        }
    }

    /// The unfolder's sound takes over from the carrier as authored over a
    /// ramp where decoded blocks begin and gives back over the same one where
    /// they stop: no step at either end, and none when the heights are silent.
    #[test]
    fn the_unfolders_sound_crosses_over_both_ways_with_no_step() {
        let (mut w, mut held) = (0.0f32, 0.0f32);
        let (a, v) = (0.30f32, 0.50f32);
        let mut heard = Vec::new();
        // decoded for a while, then not for a while, then again
        for decoded in std::iter::repeat_n(true, 2 * BLEND).chain(std::iter::repeat_n(false, 2 * BLEND)).chain(std::iter::repeat_n(true, 2 * BLEND)) {
            w = slew(w, decoded);
            heard.push(crossfade(if decoded { v } else { a }, a, &mut held, w, decoded));
        }
        // in: from the carrier, a step of 1/BLEND of the difference at most
        assert!((heard[0] - a).abs() <= (v - a) / BLEND as f32 + 1e-6);
        assert_eq!(heard[BLEND - 1], v);
        assert_eq!(heard[2 * BLEND - 1], v);
        // out: from the unfolder's sound, to the carrier as authored
        assert!((heard[2 * BLEND] - v).abs() <= (v - a) / BLEND as f32 + 1e-6);
        assert_eq!(heard[4 * BLEND - 1], a);
        // every step small, including the ones at the turns
        let most = (v - a) / BLEND as f32 * 1.01;
        assert!(heard.windows(2).all(|p| (p[1] - p[0]).abs() <= most), "no step");
        // with moving signals: no step beyond what the signals themselves make, at any turn
        let (mut w, mut held) = (0.0f32, 0.0f32);
        let sig = |t: usize, f: f32| (t as f32 * f).sin() * 0.5;
        let mut out = Vec::new();
        let mut steps = Vec::new();
        let mut lcg = 7u32;
        let mut decoded = false;
        let mut next = 1500;
        for t in 0..60_000 {
            // blocks come and go in stretches of whole blocks (1000 samples at the least)
            if t == next {
                decoded = !decoded;
                lcg = lcg.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                next += 1000 + (lcg >> 20) as usize % 3000;
            }
            let (a, v) = (sig(t, 0.05), sig(t, 0.05) * 0.6 + 0.2 * sig(t, 0.31));
            w = slew(w, decoded);
            out.push(crossfade(if decoded { v } else { a }, a, &mut held, w, decoded));
            let (a0, v0) = (sig(t.saturating_sub(1), 0.05), sig(t.saturating_sub(1), 0.05) * 0.6 + 0.2 * sig(t.saturating_sub(1), 0.31));
            steps.push(((a - a0).abs().max((v - v0).abs()), (v - a).abs()));
        }
        // each step is the signals' own slope there and no more than a BLEND-th of their gap
        let gap = steps.iter().map(|s| s.1).fold(0.0f32, f32::max);
        for (t, w) in out.windows(2).enumerate() {
            let (slope, _) = steps[t + 1];
            assert!((w[1] - w[0]).abs() <= slope + gap / BLEND as f32 * 1.01 + 1e-6, "step at {t}");
        }
        // heights (authored 0) fade the same way
        let mut held = 0.0;
        assert_eq!(crossfade(0.4, 0.0, &mut held, 1.0, true), 0.4);
        let half = crossfade(0.0, 0.0, &mut held, 0.5, false);
        assert_eq!(half, 0.2);
    }

    /// Another rate, other channels, or a lossless frame of other channels
    /// start a stream: its first block is silence, its delay told for its
    /// rate. Objects are not delayed (they move from frame to frame).
    #[test]
    fn another_stream_starts_with_its_own_delay_and_objects_are_not_delayed() {
        let c = carrier(12);
        for what in ["rate", "channels", "objects"] {
            let mut a = Auro::new();
            for f in 0..12 {
                a.process(&mut frame(&c, f * 512, Class::Ma), false);
            }
            assert_eq!(a.layout(), Some("7.1_5H_1T"));
            let mut lcg = Lcg(2);
            let mut d = noise_frame(&mut lcg, &["C", "L", "R", "LFE"]);
            match what {
                "rate" => {
                    d.class = Class::Core;
                    d.rate = 96_000;
                }
                "objects" => {
                    d.class = Class::X;
                    d.objects = vec![Some(crate::Polar::new(0.0, 90.0))];
                }
                _ => d.labels = vec!["C", "L", "R", "Lh"],
            }
            let before = (d.labels.clone(), d.pcm.clone(), d.objects.len());
            a.process(&mut d, what == "objects");
            assert!(a.layout().is_none(), "{what}");
            assert_eq!((d.labels.clone(), d.objects.len()), (before.0.clone(), before.2), "{what}: its own channels");
            if what == "objects" {
                assert!(d.pcm == before.1 && d.delay_frames == 0.0, "{what}: as it came");
            } else {
                // the delay starts with silence, and says so
                let told = if what == "rate" { 2048.0 } else { 4096.0 };
                assert_eq!(d.delay_frames, told, "{what}");
                assert!(d.pcm.iter().take(4).all(|p| p.len() == 512 && p.iter().all(|&x| x == 0.0)), "{what}: a block of silence first");
            }
        }
    }

    /// What the stage does with each input of a stream, walked in one stream:
    /// a lossless frame, a core in its place, a 5.1 core for a 7.1 carrier, a
    /// lost frame, a seek. Every sample of every channel the frames carry is
    /// checked: it is the programme fed `DELAY` samples earlier (a lost frame's
    /// hole, the core's own samples, nothing before a seek included), whether
    /// the stream is latched or not, so the delay never skips or repeats sound
    /// and the told delay is the real one.
    #[test]
    fn every_input_of_a_stream_keeps_the_programme_continuous() {
        #[derive(Clone, Copy, Debug)]
        enum Ev {
            Carrier,
            StandIn,
            /// A core of 5.1 for a 7.1 carrier: no backs.
            StandIn51,
            Lost,
            Seek,
        }
        use Ev::*;
        let script = [
            (Carrier, 12),
            (Lost, 1),
            (Carrier, 3),
            (StandIn, 2),
            (Carrier, 3),
            (StandIn51, 2),
            (Carrier, 2),
            (Lost, 2),
            (StandIn, 1),
            (Carrier, 2),
            (Seek, 1),
            (Carrier, 9),
            (Seek, 1),
            (Carrier, 2),
            (StandIn51, 3),
            (Carrier, 5),
        ];
        let total: usize = script.iter().map(|(_, k)| k).sum();
        let c = carrier(total);
        let mut a = Auro::new();
        // what was fed since the stream's timeline began, per carrier channel
        let mut fed: Vec<Vec<f32>> = vec![Vec::new(); 8];
        // the stage's bridge from a channel's own sound down to the silence of a stand-in
        // that lacks it: from the last sample fed over BLEND samples; back from silence at
        // its level from its first sample (never faded in); per channel, whether it is
        // silent, the samples since it changed, the last sample
        let mut model: Vec<(bool, usize, f32)> = vec![(false, BLEND, 0.0); 8];
        // per output of a latched frame: the unfolder's sound was off (not given by a
        // block) in this frame and the one before
        let mut was_off: Vec<bool> = Vec::new();
        let (mut unit, mut checked, mut latched_frames) = (0, 0, 0);
        for (ev, times) in script {
            for _ in 0..times {
                let at = unit * 512;
                unit += 1;
                if let Seek = ev {
                    a.forget();
                    fed.iter_mut().for_each(Vec::clear);
                    model.iter_mut().for_each(|m| *m = (false, BLEND, 0.0));
                    was_off.clear();
                    assert!(a.layout().is_none());
                    continue;
                }
                let mut d = frame(&c, at, Class::Ma);
                match ev {
                    Carrier => {}
                    StandIn => {
                        // the core's: not the carrier's bits
                        d.class = Class::Core;
                        d.pcm = c.iter().map(|ch| ch[at..at + 512].iter().map(|&x| crate::pcm::s24_to_f32(x & !0xff)).collect()).collect();
                    }
                    StandIn51 => {
                        d.class = Class::Core;
                        d.labels.truncate(6);
                        d.pcm = c[..6].iter().map(|ch| ch[at..at + 512].iter().map(|&x| crate::pcm::s24_to_f32(x & !0xff)).collect()).collect();
                    }
                    Lost => {
                        // as Frames::silence builds it: the stream's channels, zeros
                        d = Decoded { samples: 512, rate: 48_000, class: Class::Ma, lost: true, labels: SEVEN_ONE.to_vec(), ..Default::default() };
                        d.pcm = vec![vec![0.0; 512]; 8];
                    }
                    Seek => unreachable!("handled above"),
                }
                let before = d.pcm.clone();
                if let Lost = ev {
                    a.lost(&mut d);
                } else {
                    a.process(&mut d, false);
                }
                for (k, f) in fed.iter_mut().enumerate() {
                    // a lost frame has none of the channels, the backs a 5.1 core lacks are
                    // silent (as the router plays it): ramped to silence, back at its level
                    let silent = matches!(ev, Lost) || (matches!(ev, StandIn51) && k >= 6);
                    let m = &mut model[k];
                    if m.0 != silent && !f.is_empty() {
                        (m.0, m.1) = (silent, if silent { 0 } else { BLEND });
                    }
                    for i in 0..512 {
                        let x = if silent { 0.0 } else { before[k][i] };
                        let t = (m.1 + i + 1) as f32 / BLEND as f32;
                        f.push(if m.1 + i < BLEND { m.2 * (1.0 - t) + x * t } else { x });
                    }
                    m.1 = (m.1 + 512).min(BLEND);
                    m.2 = *f.last().unwrap();
                }
                assert_eq!((d.samples, d.lost, d.delay_frames), (512, false, 4096.0), "{ev:?} at unit {unit}");
                let end = fed[0].len();
                let want = |ch: usize, i: usize| {
                    let t = (end - 512 + i) as i64 - 4096;
                    if t < 0 { 0.0 } else { fed[ch][t as usize] }
                };
                let Some(l) = a.latched() else {
                    // its own layout: every channel is the programme a block late
                    assert_eq!((d.labels.len(), d.objects.len()), (8, 0), "{ev:?} at unit {unit}");
                    for k in 0..8 {
                        for i in 0..512 {
                            assert_eq!(d.pcm[k][i], want(k, i), "{ev:?} at unit {unit}, channel {k}, sample {i}");
                        }
                    }
                    checked += 1;
                    was_off.clear();
                    continue;
                };
                latched_frames += 1;
                assert_eq!((d.labels.len(), d.objects.len()), (6, 8), "{ev:?} at unit {unit}");
                let off: Vec<bool> = (0..l.outputs.len()).map(|j| l.w[j] == 0.0 && l.decoded.iter().skip(j).step_by(l.outputs.len()).all(|&d| !d)).collect();
                for (j, src) in l.src.iter().enumerate() {
                    let Some(ch) = *src else {
                        // a height: no stream is folded in this carrier
                        assert!(d.pcm[j].iter().all(|&x| x == 0.0), "{ev:?} at unit {unit}, height {j}");
                        checked += 1;
                        continue;
                    };
                    // the channel the blocks are in is the unfolder's, not the carrier's: it is
                    // the carrier as authored only where no block gave its samples this frame
                    // or the one before
                    if ch == 0 && !(off[j] && was_off.get(j).copied().unwrap_or(false)) {
                        continue;
                    }
                    for i in 0..512 {
                        assert_eq!(d.pcm[j][i], want(ch, i), "{ev:?} at unit {unit}, output {j}, sample {i}");
                    }
                    checked += 1;
                }
                was_off = off;
            }
        }
        assert!(checked > 100 && latched_frames > 20, "{checked} {latched_frames}");
    }

    /// DTS:X is not delayed, and that is a property of the stream, which its asset descriptor
    /// declares from its first frame: a frame of it without objects (a metadata error, the
    /// core after a seek, a lossless frame without the extension) is not delayed either, and
    /// the next item (no descriptor) is a stream of its own.
    #[test]
    fn a_dts_x_stream_is_not_delayed_whatever_a_frame_of_it_carries() {
        let mut a = Auro::new();
        let mut lcg = Lcg(4);
        let mut x = noise_frame(&mut lcg, &SEVEN_ONE);
        x.class = Class::X;
        x.objects = vec![Some(crate::Polar::new(0.0, 90.0))];
        x.pcm.push(vec![0.1; 512]);
        a.process(&mut x, true);
        // a frame without objects or extension: as authored, the descriptor says X
        let mut bare = noise_frame(&mut lcg, &SEVEN_ONE);
        let before = bare.pcm.clone();
        a.process(&mut bare, true);
        assert!(bare.pcm == before && bare.delay_frames == 0.0, "as it came");
        // the core after a seek
        a.forget();
        let mut core = noise_frame(&mut lcg, &["L", "R", "C", "LFE", "Ls", "Rs"]);
        core.class = Class::Core;
        core.fallback = true;
        let before = core.pcm.clone();
        a.process(&mut core, true);
        assert!(core.pcm == before && core.delay_frames == 0.0, "as it came");
        // the next item has none: delayed from its first frame
        let mut ma = noise_frame(&mut lcg, &SEVEN_ONE);
        a.process(&mut ma, false);
        assert_eq!(ma.delay_frames, 4096.0);
    }

    /// The first lossless frame after a seek is silenced: inside the stream it ramps down to
    /// silence, and the sound after it plays at its level from its first sample (never faded
    /// in): one step up out of the silence, none down.
    #[test]
    fn a_silenced_frame_inside_a_stream_ramps_down_and_comes_back_at_its_level() {
        let mut lcg = Lcg(5);
        let labels = ["L", "R", "C", "LFE", "Ls", "Rs"];
        let mut b = Auro::new();
        let mut out: Vec<f32> = Vec::new();
        for k in 0..24 {
            let mut d = noise_frame(&mut lcg, &labels);
            d.pcm.iter_mut().for_each(|p| p.fill(0.5));
            if k == 12 {
                d.pcm.iter_mut().for_each(|p| p.fill(0.0));
                b.muted(&mut d, false);
            } else {
                b.process(&mut d, false);
            }
            out.extend_from_slice(&d.pcm[0][..512]);
        }
        // (the stream's own start, silence to the first sample, is not what is measured)
        let steps: Vec<(usize, f32, f32)> = out.windows(2).enumerate().skip(512 * 9).filter(|(_, w)| (w[1] - w[0]).abs() >= 0.5 * 2.0 / BLEND as f32 + 1e-3).map(|(i, w)| (i, w[0], w[1])).collect();
        assert!(steps.len() == 1 && steps[0].1 == 0.0 && steps[0].2 == 0.5, "{steps:?}");
    }

    /// The lossless frames after a core, the silenced first among them, give the carrier's
    /// own channel order: the next exact frame is the same stream, nothing is dropped.
    #[test]
    fn a_silenced_first_lossless_frame_sets_the_carriers_order() {
        let mut a = Auro::new();
        let mut lcg = Lcg(6);
        for _ in 0..3 {
            let mut core = noise_frame(&mut lcg, &["L", "R", "C", "LFE", "Ls", "Rs"]);
            core.class = Class::Core;
            a.process(&mut core, false);
        }
        let mut m = noise_frame(&mut lcg, &SEVEN_ONE);
        a.muted(&mut m, false);
        let mut e = noise_frame(&mut lcg, &SEVEN_ONE);
        a.process(&mut e, false);
        assert!(a.tail.len(0) >= 4 * 512, "the tail was kept: {}", a.tail.len(0));
    }

    /// A panic after every channel took the frame: all go back to where it found them.
    #[test]
    fn a_panic_after_the_whole_frame_was_pushed_puts_it_back() {
        let mut a = Auro::new();
        let mut lcg = Lcg(8);
        for _ in 0..10 {
            let mut d = noise_frame(&mut lcg, &SEVEN_ONE);
            a.process(&mut d, false);
        }
        a.mark();
        let junk = vec![0.3; 512];
        for c in 0..8 {
            a.tail.push(c, &junk);
        }
        a.panicked();
        assert!(a.tail.ch.iter().all(|r| r.count == 10 * 512));
    }

    /// A panic mid-frame: the channels that took it are brought back to the others, what
    /// they hold stays.
    #[test]
    fn a_panic_equalises_the_channels_and_keeps_the_sound() {
        let mut a = Auro::new();
        let mut lcg = Lcg(7);
        for _ in 0..10 {
            let mut d = noise_frame(&mut lcg, &SEVEN_ONE);
            a.process(&mut d, false);
        }
        let junk = vec![0.3; 512];
        a.tail.push(0, &junk);
        a.tail.push(1, &junk);
        a.panicked();
        let counts: Vec<u64> = a.tail.ch.iter().map(|r| r.count).collect();
        assert!(counts.iter().all(|&c| c == counts[0]) && counts[0] == 10 * 512, "{counts:?}");
        assert!(a.stream.as_ref().is_some_and(|s| s.live));
    }

    /// The lossless frames after the core that played while they were buffering are
    /// the same stream: nothing of what the delay holds is dropped, nothing silent
    /// is added.
    #[test]
    fn lossless_frames_after_a_core_go_on_from_it() {
        let c = carrier(24);
        let core_labels = ["L", "R", "C", "LFE", "Ls", "Rs"];
        let mut lcg = Lcg(21);
        let mut a = Auro::new();
        let (mut fed_l, mut heard_l) = (Vec::new(), Vec::new());
        for f in 0..24 {
            let mut d = if f < 10 {
                let mut d = noise_frame(&mut lcg, &core_labels);
                d.class = Class::Core;
                d
            } else {
                frame(&c, f * 512, Class::Ma)
            };
            fed_l.extend_from_slice(&d.pcm[d.labels.iter().position(|n| *n == "L").unwrap()]);
            a.process(&mut d, false);
            assert_eq!(d.delay_frames, 4096.0, "frame {f}");
            let k = d.labels.iter().position(|n| *n == "L").unwrap();
            heard_l.extend_from_slice(&d.pcm[k]);
        }
        for (i, &h) in heard_l.iter().enumerate() {
            let want = if i < DELAY { 0.0 } else { fed_l[i - DELAY] };
            assert_eq!(h, want, "sample {i}: the programme a block late, from the core into the lossless frames");
        }
    }

    /// A lost frame in a stream that is not Auro-3D ramps to silence over BLEND samples,
    /// where it plays (a block late), as the chain does for a hole; the sound after it plays at
    /// its level from its first sample (never faded in).
    #[test]
    fn a_lost_frame_in_a_plain_stream_ramps_down_and_comes_back_at_its_level() {
        let mut a = Auro::new();
        let level = |v: f32| {
            let mut d = Decoded { samples: 512, rate: 48_000, class: Class::Ma, labels: vec!["L", "R"], ..Default::default() };
            d.pcm = vec![vec![v; 512]; 2];
            d
        };
        let mut heard = Vec::new();
        for f in 0..24 {
            let d = if f == 10 {
                let mut d = level(0.0);
                d.lost = true;
                a.lost(&mut d);
                d
            } else {
                let mut d = level(0.5);
                a.process(&mut d, false);
                d
            };
            assert!(!d.lost, "frame {f}: carries sound");
            heard.extend_from_slice(&d.pcm[0]);
        }
        let hole = 10 * 512 + DELAY;
        // down over BLEND samples from the sound before it, silent through the rest of the hole, back at its level
        for i in 0..BLEND {
            let want = 0.5 * (1.0 - (i + 1) as f32 / BLEND as f32);
            assert!((heard[hole + i] - want).abs() < 1e-6, "sample {i} of the way down");
        }
        assert!(heard[hole + BLEND..hole + 512].iter().all(|&x| x == 0.0));
        assert!(heard[hole + 512..hole + 512 + BLEND].iter().all(|&x| x == 0.5), "faded in after the hole");
        assert_eq!(heard[hole - 1], 0.5);
        assert_eq!(heard[hole + 512 + BLEND], 0.5);
    }

    /// A gap in the capture (or a pause) keeps what the delay holds: it plays out, and
    /// what comes after plays as it is (never faded in): no block of the programme dropped and
    /// no extra silence.
    #[test]
    fn a_gap_plays_out_what_the_delay_holds() {
        let mut a = Auro::new();
        let ramp = |f: usize| {
            let mut d = Decoded { samples: 512, rate: 48_000, class: Class::Ma, labels: vec!["L", "R"], ..Default::default() };
            d.pcm = vec![(0..512).map(|i| (f * 512 + i) as f32 * 1e-5).collect(); 2];
            d
        };
        let mut heard = Vec::new();
        for f in 0..30 {
            if f == 12 {
                a.gap();
            }
            let mut d = ramp(f);
            a.process(&mut d, false);
            assert_eq!(d.delay_frames, 4096.0);
            heard.extend_from_slice(&d.pcm[0]);
        }
        for (i, &h) in heard.iter().enumerate() {
            let want = if i < DELAY { 0.0 } else { (i - DELAY) as f32 * 1e-5 };
            assert_eq!(h, want, "sample {i}");
        }
    }

    /// After a seek the unfolder of the last latch is used again, not freed and made again
    /// on the audio thread; and at a rate the engine resamples the stream keeps the width
    /// it had, so the resampler is not made again where it latches again.
    #[test]
    fn a_seek_keeps_the_unfolder_and_at_96_khz_the_width() {
        let c = carrier(36);
        let mut a = Auro::new();
        let run = |a: &mut Auro, from: usize, rate: u32| {
            let mut widths = Vec::new();
            for f in from..from + 12 {
                let mut d = frame(&c, f * 512, Class::Ma);
                d.rate = rate;
                a.process(&mut d, false);
                widths.push(d.labels.len() + d.objects.len());
            }
            widths
        };
        run(&mut a, 0, 48_000);
        let held = a.latched().unwrap().w.as_ptr();
        a.forget();
        run(&mut a, 12, 48_000);
        assert_eq!(a.latched().unwrap().w.as_ptr(), held, "the same storage");

        let mut a = Auro::new();
        let first = run(&mut a, 0, 96_000);
        assert!(first[0] == 8 && first[11] == 14, "{first:?}: the first latch changes the width, once");
        a.forget();
        let second = run(&mut a, 12, 96_000);
        assert!(second.iter().all(|&w| w == 14), "{second:?}: the width it had, from the first frame");
        assert_eq!(a.latched().unwrap().labels.len() + a.latched().unwrap().objects.len(), 14);
    }

    /// The unfolder is fed the carrier's own bits: the bridge that ramps a back in
    /// from a 5.1 stand-in's silence is for the delayed sound only. A block that
    /// starts in that ramp still decodes.
    #[test]
    fn the_bridge_back_from_a_stand_in_does_not_touch_the_unfolders_bits() {
        // a return where a block of channel 6 starts 20..200 samples into the frame
        let ret = (16..60).find(|u| (20..200).contains(&((1000 - (u * 512) % 1000) % 1000))).unwrap();
        let total = ret + 8;
        let mut c = carrier(total);
        let mut ch6 = Vec::new();
        for seed in 0..(total * 512 / 1000 + 2) as u32 {
            ch6.extend(block(300 + seed, 62));
        }
        c[6] = ch6;
        let mut a = Auro::new();
        let mut before = 0;
        for u in 0..total {
            let mut d = frame(&c, u * 512, Class::Ma);
            if (ret - 2..ret).contains(&u) {
                d.class = Class::Core;
                d.labels.truncate(6);
                d.pcm.truncate(6);
            }
            if u == ret {
                before = a.latched().unwrap().unfolder.stats(6).valid_blocks;
            }
            a.process(&mut d, false);
        }
        let first = (ret * 512).div_ceil(1000) * 1000;
        let blocks = ((total * 512 - first) / 1000) as u64;
        let after = a.latched().unwrap().unfolder.stats(6).valid_blocks;
        assert!(blocks >= 1 && after - before >= blocks, "{} blocks of {blocks} validated", after - before);
    }

    /// A stream that is not Auro-3D is searched for two seconds, not forever,
    /// and a seek searches it again.
    #[test]
    fn a_stream_with_no_block_is_given_up_and_a_seek_looks_again() {
        let mut a = Auro::new();
        let mut lcg = Lcg(3);
        for _ in 0..200 {
            a.process(&mut noise_frame(&mut lcg, &SEVEN_ONE), false);
        }
        assert!(a.stream.as_ref().is_some_and(|s| s.plain) && a.detector.is_some(), "given up, its detector kept");
        a.forget();
        assert!(a.stream.as_ref().is_none_or(|s| !s.live));
        let c = carrier(12);
        for f in 0..12 {
            a.process(&mut frame(&c, f * 512, Class::Ma), false);
        }
        assert_eq!(a.layout(), Some("7.1_5H_1T"), "an Auro stream after it latches");
    }

    /// The rear pair of a 7.1 bed that has its sides too ("Lrs", "Rrs") is
    /// the carrier's rear pair.
    #[test]
    fn a_seven_one_with_its_rear_surrounds_named_so_latches() {
        let c = carrier(12);
        let labels = ["L", "R", "C", "LFE", "Ls", "Rs", "Lrs", "Rrs"];
        let mut a = Auro::new();
        for f in 0..12 {
            let mut d = frame(&c, f * 512, Class::Ma);
            d.labels = labels.to_vec();
            a.process(&mut d, false);
        }
        assert_eq!(a.layout(), Some("7.1_5H_1T"));
    }

    /// A value past the 24 bits clips; it does not wrap to the other sign.
    #[test]
    fn the_unfolders_sample_clips_at_full_scale() {
        assert_eq!(clamped(8_400_000), crate::pcm::s24_to_f32(8_388_607));
        assert_eq!(clamped(-8_400_000), -1.0);
        assert_eq!(clamped(5), crate::pcm::s24_to_f32(5));
    }

    /// An Auro-3D stream from a disc (`AURO_DTS`: the carrier's elementary
    /// stream, `ffmpeg -c:a copy -f dts`), through the whole decoder: it
    /// latches within a second, its heights are not silent, every frame is
    /// 512 samples, and its blocks decode.
    #[test]
    #[ignore = "needs AURO_DTS, a DTS-HD Master Audio stream carrying Auro-3D"]
    fn a_real_auro_stream_gives_its_heights() {
        use crate::dts::{DcaCore, Dts, frame};
        let Ok(path) = std::env::var("AURO_DTS") else { return };
        let bytes = std::fs::read(path).unwrap();
        let mut core = DcaCore::new();
        let mut out = Decoded::default();
        let (mut frames, mut first, mut rms) = (0usize, None, vec![0f64; 16]);
        let mut unlatched = 0usize;
        let mut count = 0usize;
        let mut names = Vec::new();
        let mut all = 0usize;
        for f in frame::elementary(&bytes) {
            let au = frame::split(f).unwrap();
            out.labels.clear();
            out.objects.clear();
            core.decode_into(&au, &mut out).unwrap();
            frames += 1;
            if core.auro.layout().is_some() && first.is_none() {
                first = Some(frames);
            }
            // a real Auro-3D stream is never taken for another one
            unlatched += (first.is_some() && core.auro.layout().is_none()) as usize;
            if out.labels.len() + out.objects.len() > 8 {
                names = out.labels.clone();
                all = out.labels.len() + out.objects.len();
                count += out.samples;
                for (j, p) in out.pcm.iter().take(all).enumerate() {
                    rms[j] += p[..out.samples].iter().map(|&x| f64::from(x) * f64::from(x)).sum::<f64>();
                }
            }
        }
        let first = first.expect("latched");
        eprintln!("layout {:?} latched at frame {first} of {frames}; delay {} frames; decode errors {}", core.auro.layout(), out.delay_frames, core.auro.decode_errors());
        for j in 0..all {
            let n = names.get(j).copied().unwrap_or("dir");
            eprintln!("{n:>4} {j}: {:7.1} dBFS rms", 10.0 * (rms[j] / count as f64).max(1e-30).log10());
        }
        assert!(first < 100, "latched late: frame {first}");
        assert_eq!(unlatched, 0, "frames after the latch that were not Auro-3D");
        assert!(all > 8, "the heights are out: {names:?}");
        let heights = rms[names.len()..all].iter().sum::<f64>() / count as f64;
        assert!(heights > 1e-9, "the heights are silent");
    }
}
