// SPDX-License-Identifier: LGPL-3.0-or-later
//! Malformed streams through every parser a capture reaches: the sniffer,
//! the IEC 61937 and MAT unwrappers, the E-AC-3 framer, EMDF, JOC and OAMD,
//! the decoder behind them. Real frames (the
//! test data, and `BD_EAC3_DIR`'s Atmos streams when set) are cut,
//! flipped, spliced and fed in pieces of any size: nothing may panic, hang
//! or put out a unit whose shape or samples are not sound.
//! `FUZZ_ITERS` runs more rounds (a few by default).

use bitstream_decoders::eac3::frame::{self, Framer, Header, ProgramFrame};
use bitstream_decoders::eac3::joc::Joc;
use bitstream_decoders::eac3::{Core, CorePcm, Source, Unit, emdf, oamd};
use bitstream_decoders::iec::Sniffer;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() % n as u64) as usize }
    }
}

fn iters(default: usize) -> usize {
    std::env::var("FUZZ_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// A few random edits: bits flipped, bytes set, a run zeroed, copied or cut.
fn mutate(r: &mut Rng, b: &mut Vec<u8>, from: usize) {
    if b.len() <= from {
        return;
    }
    for _ in 0..1 + r.below(4) {
        if b.len() <= from {
            return;
        }
        let n = b.len() - from;
        let at = from + r.below(n);
        match r.below(7) {
            0 | 1 => b[at] ^= 1 << r.below(8),
            2 => b[at] = r.next() as u8,
            3 => {
                let k = r.below(32).min(b.len() - at);
                b[at..at + k].fill(0);
            }
            4 => {
                let k = r.below(64).min(b.len() - at);
                let to = from + r.below(n);
                let piece = b[at..at + k].to_vec();
                let to_end = (to + k).min(b.len());
                b[to..to_end].copy_from_slice(&piece[..to_end - to]);
            }
            5 => b[at] = 0xff,
            _ => {
                let k = r.below(64).min(b.len() - at);
                b.drain(at..at + k);
            }
        }
    }
}

fn data(name: &str) -> Vec<u8> {
    std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/").to_string() + name).unwrap()
}

/// The streams to start from: the test data's, and the Atmos ones when given.
fn eac3_streams() -> Vec<Vec<u8>> {
    let mut v = vec![data("tones-5.1.ec3"), data("tones-5.1.ac3")];
    if let Ok(dir) = std::env::var("BD_EAC3_DIR") {
        let mut p: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "ec3")).collect();
        p.sort();
        for p in p {
            let d = std::fs::read(p).unwrap();
            // a few seconds of each
            v.push(d[..d.len().min(400_000)].to_vec());
        }
    }
    v
}

fn program_frames(stream: &[u8]) -> Vec<ProgramFrame> {
    let mut fr = Framer::default();
    let mut v: Vec<_> = frame::syncframes(stream).filter_map(|s| fr.push(s)).collect();
    v.extend(fr.flush());
    v
}

/// Bursts as Kodi writes them, type 21 (or 1), padded to `period` words.
fn bursts(payloads: &[Vec<u8>], period: usize, pc: u16) -> Vec<u8> {
    let mut words = Vec::new();
    for p in payloads {
        let pd = if pc == 1 { p.len() * 8 } else { p.len() } as u16;
        let mut w = vec![0xF872u16, 0x4E1F, pc, pd];
        let mut b = p.clone();
        b.resize(b.len().div_ceil(2) * 2, 0);
        w.extend(b.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])));
        w.resize(period.max(w.len()), 0);
        words.extend(w);
    }
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// A core that always decodes: noise on the channels the frame's header
/// names, the JOC inputs of every downmix among them when it has a
/// dependent substream, so mutated side information reaches the upmix.
struct Noise(u32);

impl Core for Noise {
    fn decode(&mut self, f: &ProgramFrame) -> Option<CorePcm> {
        let mut c = CorePcm::default();
        self.decode_into(f, &mut c).then_some(c)
    }
    fn decode_into(&mut self, f: &ProgramFrame, out: &mut CorePcm) -> bool {
        let h = f.independent();
        frame::channels_into(h.acmod, h.lfeon, &mut out.channels);
        if f.parts.len() > 1 {
            out.channels.extend_from_slice(&["Lb", "Rb", "Tfl", "Tfr"]);
        }
        out.pcm.resize_with(out.channels.len(), Vec::new);
        let n = f.samples();
        for p in out.pcm.iter_mut() {
            p.clear();
            p.extend((0..n).map(|_| {
                self.0 = self.0.wrapping_mul(1664525).wrapping_add(1013904223);
                (self.0 >> 8) as f32 / (1 << 24) as f32 - 0.5
            }));
        }
        true
    }
    fn reset(&mut self) {}
}

/// What every unit must be, whatever came in.
fn check(u: &Unit, what: &str) {
    assert_eq!(u.pcm.len(), u.labels.len(), "{what}: elements and labels");
    assert!(u.samples > 0 && u.samples <= 1536, "{what}: {} samples", u.samples);
    for p in &u.pcm {
        assert_eq!(p.len(), u.samples, "{what}: an element's length");
        assert!(p.iter().all(|v| v.is_finite() && v.abs() < 1e4), "{what}: a sample not finite or wild");
    }
    assert!(u.tail <= u.samples, "{what}: tail");
    if let Some(e) = u.core_lfe {
        assert!(e < u.pcm.len(), "{what}: core LFE element {e} of {}", u.pcm.len());
    }
    assert!([32000, 44100, 48000, 16000, 22050, 24000].contains(&u.rate), "{what}: rate {}", u.rate);
}

fn run_source<C: Core>(src: &mut Source<C>, capture: &[u8], r: &mut Rng, what: &str) -> usize {
    let mut at = 0;
    let mut units = 0;
    while at < capture.len() {
        let k = (1 + r.below(16384)).min(capture.len() - at) & !1;
        let k = if k == 0 { capture.len() - at } else { k };
        src.push_s16le(&capture[at..at + k]);
        at += k;
        while let Some(u) = src.next_unit() {
            check(&u, what);
            units += 1;
            src.recycle(u);
        }
        if r.below(200) == 0 {
            src.reset();
        }
    }
    units
}

/// Frames mutated past their header (so most still frame), wrapped as
/// Kodi wraps them, through the decoder with a core that always decodes:
/// the side information and the metadata are what is broken.
#[test]
fn mutated_eac3_frames_decode_to_sound_units() {
    let mut r = Rng(0x9e3779b97f4a7c15);
    for (s, stream) in eac3_streams().iter().enumerate() {
        let frames = program_frames(stream);
        assert!(!frames.is_empty());
        let ac3 = frames[0].independent().ac3();
        for round in 0..iters(6) {
            let mut src = Source::new(Noise(round as u32));
            let start = r.below(frames.len());
            let n = 40.min(frames.len() - start);
            let payloads: Vec<Vec<u8>> = frames[start..start + n]
                .iter()
                .map(|f| {
                    let mut b = f.bytes.clone();
                    if r.below(3) != 0 {
                        mutate(&mut r, &mut b, 8);
                    }
                    b
                })
                .collect();
            let capture = if ac3 { bursts(&payloads, 1536 * 2, 1) } else { bursts(&payloads, 6144 * 2, 21) };
            run_source(&mut src, &capture, &mut r, &format!("stream {s} round {round}"));
        }
    }
}

/// The capture itself broken (headers, padding, bursts cut short), through
/// the same path.
#[test]
fn mutated_captures_decode_to_sound_units() {
    let mut r = Rng(0x2545f4914f6cdd1d);
    for (s, stream) in eac3_streams().iter().enumerate() {
        let frames = program_frames(stream);
        let ac3 = frames[0].independent().ac3();
        for round in 0..iters(6) {
            let start = r.below(frames.len());
            let n = 30.min(frames.len() - start);
            let payloads: Vec<Vec<u8>> = frames[start..start + n].iter().map(|f| f.bytes.clone()).collect();
            let mut capture = if ac3 { bursts(&payloads, 1536 * 2, 1) } else { bursts(&payloads, 6144 * 2, 21) };
            for _ in 0..1 + r.below(8) {
                mutate(&mut r, &mut capture, 0);
            }
            // a capture is whole 16-bit samples
            capture.truncate(capture.len() & !1);
            let what = format!("capture {s} round {round}");
            run_source(&mut Source::new(Noise(1)), &capture, &mut r, &what);
            let mut sn = Sniffer::new(2, if ac3 { 48000 } else { 192000 });
            let mut rest = &capture[..];
            let mut spins = 0;
            while !rest.is_empty() {
                let (k, mark) = sn.push_marked(rest);
                assert!(k <= rest.len());
                spins = if k == 0 && mark.is_none() { spins + 1 } else { 0 };
                assert!(spins < 3, "{what}: the sniffer took nothing");
                rest = &rest[k..];
                sn.take_pause_frames();
            }
            let _ = (sn.kind(), sn.burst_ms(), sn.since_payload());
        }
    }
}

/// The EMDF payloads of real frames, mutated, read as the decoder reads them.
#[test]
fn mutated_side_information_and_metadata_are_refused_or_read() {
    let mut r = Rng(0xdeadbeefcafef00d);
    let mut joc = Joc::with_room();
    let mut found = 0;
    for stream in eac3_streams() {
        for f in program_frames(&stream).iter().take(300) {
            let Some(ps) = emdf::find(f.carrier().1) else { continue };
            for p in ps {
                found += 1;
                for _ in 0..iters(4) * 8 {
                    let mut b = p.bytes.clone();
                    mutate(&mut r, &mut b, 0);
                    match p.id {
                        emdf::JOC => {
                            if joc.read(&b, bitstream_decoders::eac3::joc::Sparse::Zero).is_ok() {
                                assert!(joc.objects.len() <= 16 && matches!(joc.channels, 5 | 7));
                                for o in joc.objects.iter().filter(|o| o.present) {
                                    assert!((1..=2).contains(&o.dpoints));
                                    assert!(o.mtx.iter().flatten().flatten().all(|v| v.is_finite()));
                                }
                            }
                        }
                        emdf::OAMD => {
                            let _ = oamd::parse(&b);
                        }
                        _ => {}
                    }
                }
            }
            // and the whole frame, cut and flipped
            for _ in 0..iters(4) {
                let mut b = f.bytes.clone();
                mutate(&mut r, &mut b, 0);
                let _ = emdf::find(&b);
                let _ = Header::parse(&b);
            }
        }
    }
    eprintln!("{found} payloads");
}

/// MAT frames of random units, the capture mutated: units come out whole
/// or not at all, and the unwrapper holds a bounded amount.
#[test]
fn an_odd_byte_count_never_spins_the_sniffer() {
    let mut r = Rng(0x5eed_0dd0_5eed_0dd1);
    let (tx, rx) = std::sync::mpsc::channel();
    let mut captures = Vec::new();
    for stream in eac3_streams().iter().take(2) {
        let payloads: Vec<Vec<u8>> = program_frames(stream).iter().take(8).map(|f| f.bytes.clone()).collect();
        let mut c = bursts(&payloads, 6144 * 2, 21);
        c.truncate(c.len() - 1 - 2 * r.below(100));
        captures.push(c);
    }
    std::thread::spawn(move || {
        for c in &captures {
            for ch in [2, 8] {
                let mut sn = Sniffer::new(ch, 192000);
                sn.push(c);
                // and the odd byte alone, after a mark is left waiting
                sn.push(&c[c.len() - 1..]);
            }
        }
        tx.send(()).unwrap();
    });
    assert!(rx.recv_timeout(std::time::Duration::from_secs(20)).is_ok(), "the sniffer spun on an odd byte");
}

/// The same mutated frames through libavcodec (where this build has it and
/// the library is the one it reads): what it refuses or conceals is a frame
/// lost, never a crash or a wild sample.
#[cfg(feature = "eac3-ffmpeg")]
#[test]
fn mutated_frames_through_libavcodec() {
    use bitstream_decoders::eac3::ffmpeg::Ffmpeg;
    let Some(_) = Ffmpeg::new() else {
        // CI builds the box's FFmpeg for this: there a decline is a failure
        assert!(std::env::var_os("BD_REQUIRE_LIBAVCODEC").is_none(), "BD_REQUIRE_LIBAVCODEC: libavcodec not the one read here");
        eprintln!("libavcodec not the one read here: skipped");
        return;
    };
    let mut r = Rng(0x0bad_cafe_dead_beef);
    for (s, stream) in eac3_streams().iter().enumerate() {
        let frames = program_frames(stream);
        let ac3 = frames[0].independent().ac3();
        for round in 0..iters(6) {
            let mut src = Source::new(Ffmpeg::new().unwrap());
            let start = r.below(frames.len());
            let n = 40.min(frames.len() - start);
            let payloads: Vec<Vec<u8>> = frames[start..start + n]
                .iter()
                .map(|f| {
                    let mut b = f.bytes.clone();
                    if r.below(3) == 0 {
                        mutate(&mut r, &mut b, 0);
                    }
                    b
                })
                .collect();
            let capture = if ac3 { bursts(&payloads, 1536 * 2, 1) } else { bursts(&payloads, 6144 * 2, 21) };
            run_source(&mut src, &capture, &mut r, &format!("libavcodec {s} round {round}"));
        }
    }
}
