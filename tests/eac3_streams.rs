// SPDX-License-Identifier: LGPL-3.0-or-later
//! The E-AC-3 JOC decoder on real streams: the committed
//! `tests/data/sample_eac3joc.ec3` (a tone per element: the beds of a 5.1 and
//! ten objects on the right wall, behind and wide), then the raw `.ec3` files
//! in the directory `BD_EAC3_DIR` names, if set. Without a reference decoder
//! the objects are checked against the core they upmix: panned back to 5.0
//! from their own positions they must give the front channels that carry
//! sound again, far better than with their positions shuffled. The shuffle is
//! a control only where it moves a sounding object: in a stream whose
//! sounding objects all share one position it changes nothing, and the
//! control is skipped, saying so.
//!
//! How well they can match is the stand-in panner's (`validate`), and that
//! is measured per stream and channel: its ceiling, what it reaches when the
//! core is exactly the objects' downmix (`Check::push`). A sounding front
//! channel must come within 3 dB of its ceiling, and past 12 dB where the
//! ceiling is 15 dB or more; the shuffled control must fall 6 dB below it,
//! 8 dB where the ceiling is 15 dB or more. On the tone stream the ceiling
//! of R is 8.3 dB: Dolby's downmix folds its right-wall objects into R and
//! Rs otherwise than the stand-in pans them.
#![cfg(feature = "eac3-ffmpeg")]

use bitstream_decoders::eac3::{Core, Source, emdf, ffmpeg::Ffmpeg, frame, joc, qmf, spdif, validate::{CHANNELS, Check, element_positions}};

fn streams() -> Vec<std::path::PathBuf> {
    let mut v = vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/sample_eac3joc.ec3")];
    let Ok(dir) = std::env::var("BD_EAC3_DIR") else { return v };
    let mut more: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "ec3")).collect();
    more.sort();
    v.extend(more);
    v
}

/// Whether the frame's downmix carries the 90 degree shift (JOC downmix
/// configurations 3 and 4, TS 103 420 table 47).
fn shifted(f: &frame::ProgramFrame) -> bool {
    emdf::find(f.carrier().1)
        .and_then(|p| p.into_iter().find(|p| p.id == emdf::JOC))
        .and_then(|p| joc::Joc::parse(&p.bytes).ok())
        .is_some_and(|j| matches!(j.dmx_config, 3 | 4))
}

fn program_frames(data: &[u8]) -> Vec<frame::ProgramFrame> {
    let mut fr = frame::Framer::default();
    let mut v: Vec<_> = frame::split(data).into_iter().filter_map(|s| fr.push(s)).collect();
    v.extend(fr.flush());
    v
}

/// Below this a core channel is silent (mean square, -90 dBFS): there is
/// nothing to downmix to. A silent channel of a coded stream sits at its
/// coder's floor, near -120 dBFS.
const SILENT: f64 = 1e-9;

/// Whether shuffling the objects' positions by `permute` gives some object
/// that sounds in `u` another position than its own: otherwise the shuffled
/// downmix is the same downmix, no control.
fn shuffle_moves_sound(u: &bitstream_decoders::eac3::Unit, permute: usize) -> bool {
    let Some(md) = u.oamd.first() else { return false };
    let pos = element_positions(md);
    let at = |e: usize| pos.get(e).copied().flatten();
    let objs: Vec<usize> = (0..u.pcm.len()).filter(|&e| u.labels[e] != "LFE").collect();
    objs.iter().enumerate().any(|(k, &e)| u.pcm[e].iter().any(|v| *v != 0.0) && at(e) != at(objs[(k + permute) % objs.len()]))
}

#[test]
fn objects_downmix_to_the_core() {
    for path in streams() {
        let data = std::fs::read(&path).unwrap();
        let mut src = Source::new(Ffmpeg::new().unwrap());
        let mut core = Ffmpeg::new().unwrap();
        let plan = qmf::Plan::new();
        let (mut ok, mut shuffled) = (Check::new(plan.clone()), Check::new(plan));
        shuffled.permute = 1;
        let mut moved = false;
        let (mut energy, mut samples) = ([0f64; 5], 0usize);
        for f in program_frames(&data) {
            src.push_syncframes(&f.bytes);
            src.finish();
            let c = core.decode(&f).unwrap();
            let shifted = shifted(&f);
            for (n, x) in c.channels.iter().zip(&c.pcm) {
                if let Some(i) = CHANNELS.iter().position(|y| y == n) {
                    energy[i] += x.iter().map(|v| (*v as f64).powi(2)).sum::<f64>();
                }
            }
            samples += c.pcm.first().map_or(0, |x| x.len());
            while let Some(u) = src.next_unit() {
                assert!(u.objects, "{}: no objects", path.display());
                moved |= shuffle_moves_sound(&u, shuffled.permute);
                ok.push(&u, &c, shifted);
                shuffled.push(&u, &c, shifted);
            }
        }
        let d = &src.decoder;
        assert_eq!((d.core_errors, d.oamd_errors, d.joc_held), (0, 0, 0), "{}", path.display());
        let sounding: Vec<usize> = (0..3).filter(|&i| energy[i] / samples.max(1) as f64 > SILENT).collect();
        assert!(!sounding.is_empty(), "{}: no front channel carries sound", path.display());
        let (a, b) = (ok.result(), shuffled.result());
        if !moved {
            eprintln!("{}: every sounding object shares its position with the one the shuffle gives it, no control", path.display());
        }
        for i in sounding {
            let ceiling = a[i].ceiling_db.expect("a sounding front channel has a ceiling");
            let (bar, margin) = if ceiling >= 15.0 { (12.0, 8.0) } else { (ceiling - 3.0, 6.0) };
            eprintln!(
                "{}: {} SNR {:.2} dB (gain {:.3}), ceiling {:.2} dB, bar {:.2} dB; shuffled {:.2} dB",
                path.display(),
                a[i].name,
                a[i].snr_db,
                a[i].gain,
                ceiling,
                bar,
                b[i].snr_db
            );
            assert!(a[i].snr_db > bar, "{}: {:?}", path.display(), a[i]);
            assert!(!moved || a[i].snr_db > b[i].snr_db + margin, "{}: {:?} vs shuffled {:?}", path.display(), a[i], b[i]);
        }
        // the committed stream's objects sit apart: its control always runs
        assert!(moved || !path.ends_with("tests/data/sample_eac3joc.ec3"), "{}: no control", path.display());
    }
}

#[test]
fn a_kodi_capture_decodes_like_the_elementary_stream() {
    let Some(path) = streams().into_iter().next() else { return };
    let data = std::fs::read(&path).unwrap();
    let frames = program_frames(&data);
    let n = 200.min(frames.len());
    let mut direct = Source::new(Ffmpeg::new().unwrap());
    for f in &frames[..n] {
        direct.push_syncframes(&f.bytes);
    }
    direct.finish();
    // the same frames as Kodi writes them, two channels at four times the rate
    let payloads: Vec<Vec<u8>> = frames[..n].iter().map(|f| f.bytes.clone()).collect();
    let capture = spdif_bursts(&payloads, 6144 * 2);
    let mut captured = Source::new(Ffmpeg::new().unwrap());
    for piece in capture.chunks(4096) {
        captured.push_s16le(piece);
    }
    let mut k = 0;
    while let (Some(a), Some(b)) = (direct.next_unit(), captured.next_unit()) {
        assert_eq!(a.pcm, b.pcm, "unit {k}");
        k += 1;
    }
    assert_eq!(k, n);
    let _ = spdif::TYPE_EAC3;
}

fn spdif_bursts(payloads: &[Vec<u8>], period: usize) -> Vec<u8> {
    let mut words = Vec::new();
    for p in payloads {
        let mut w = vec![0xF872u16, 0x4E1F, spdif::TYPE_EAC3, p.len() as u16];
        let mut b = p.clone();
        b.resize(b.len().div_ceil(2) * 2, 0);
        w.extend(b.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])));
        w.resize(period, 0);
        words.extend(w);
    }
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// The control's gate: a shuffle between objects at one place moves no sound,
/// nor one that moves only silent objects; one that gives a sounding object
/// another place does.
#[test]
fn the_shuffle_moves_sound_only_to_another_place() {
    use truehd::structs::oamd::{ObjectAudioMetadataPayload, ObjectElement, ObjectInfoBlock, ObjectRenderInfo};
    let unit = |pos3d: &[[f64; 3]], sounding: &[bool]| {
        let block = |p: [f64; 3]| ObjectInfoBlock { object_render_info: ObjectRenderInfo { pos3d: p, ..Default::default() }, ..Default::default() };
        let md = ObjectAudioMetadataPayload {
            object_count: pos3d.len(),
            object_element: Some(ObjectElement { object_data: pos3d.iter().map(|p| vec![block(*p)]).collect(), ..Default::default() }),
            ..Default::default()
        };
        let pcm = sounding.iter().map(|&s| vec![if s { 0.5 } else { 0.0 }; 4]).collect();
        bitstream_decoders::eac3::Unit { samples: 4, pcm, labels: vec!["Obj"; pos3d.len()], oamd: vec![md], objects: true, ..Default::default() }
    };
    let (left, right) = ([0.0, 0.0, 0.0], [1.0, 0.0, 0.0]);
    assert!(!shuffle_moves_sound(&unit(&[left, left, left], &[true, false, false]), 1));
    assert!(!shuffle_moves_sound(&unit(&[left, left, right], &[true, false, false]), 1));
    assert!(shuffle_moves_sound(&unit(&[left, right, left], &[true, false, false]), 1));
    assert!(shuffle_moves_sound(&unit(&[left, left, right], &[false, true, false]), 1));
}
