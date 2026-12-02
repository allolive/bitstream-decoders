// SPDX-License-Identifier: LGPL-3.0-or-later
//! The E-AC-3 JOC decoder on real streams: raw `.ec3` files in the directory
//! `BD_EAC3_DIR` names (skipped when unset). Without a reference
//! decoder the objects are checked against the core they upmix: panned back
//! to 5.0 from their own positions they must give the front channels again,
//! far better than with their positions shuffled.
#![cfg(feature = "eac3-ffmpeg")]

use bitstream_decoders::eac3::{Core, Source, ffmpeg::Ffmpeg, frame, qmf, spdif, validate::Check};

fn streams() -> Vec<std::path::PathBuf> {
    let Ok(dir) = std::env::var("BD_EAC3_DIR") else { return Vec::new() };
    let mut v: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "ec3")).collect();
    v.sort();
    v
}

fn program_frames(data: &[u8]) -> Vec<frame::ProgramFrame> {
    let mut fr = frame::Framer::default();
    let mut v: Vec<_> = frame::split(data).into_iter().filter_map(|s| fr.push(s)).collect();
    v.extend(fr.flush());
    v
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
        for f in program_frames(&data) {
            src.push_syncframes(&f.bytes);
            src.finish();
            let c = core.decode(&f).unwrap();
            while let Some(u) = src.next_unit() {
                assert!(u.objects, "{}: no objects", path.display());
                ok.push(&u, &c, true);
                shuffled.push(&u, &c, true);
            }
        }
        let d = &src.decoder;
        assert_eq!((d.core_errors, d.oamd_errors, d.joc_held), (0, 0, 0), "{}", path.display());
        for (a, b) in ok.result().iter().zip(shuffled.result()).take(3) {
            assert!(a.snr_db > 12.0 && a.snr_db > b.snr_db + 8.0, "{}: {a:?} vs shuffled {b:?}", path.display());
        }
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
