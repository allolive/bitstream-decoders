// SPDX-License-Identifier: LGPL-3.0-or-later
//! AC-3 is decoded as it is; E-AC-3 comes out behind the QMF banks of the object path
//! (`qmf::DELAY` samples), its samples otherwise libavcodec's own.
#![cfg(feature = "eac3-ffmpeg")]

use bitstream_decoders::eac3::{Core, Source, ffmpeg::Ffmpeg, frame, qmf};

fn data(name: &str) -> Vec<u8> {
    std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name)).unwrap()
}

fn channel(units: &[bitstream_decoders::eac3::Unit], c: usize) -> Vec<f32> {
    units.iter().flat_map(|u| u.pcm[c].iter().copied()).collect()
}

#[test]
fn ac3_comes_out_as_decoded_eac3_behind_the_qmf_bank() {
    for (file, delay) in [("tones-5.1.ac3", 0), ("tones-5.1.ec3", qmf::DELAY)] {
        let stream = data(file);
        let mut fr = frame::Framer::default();
        let mut frames: Vec<_> = frame::split(&stream).into_iter().filter_map(|s| fr.push(s)).collect();
        frames.extend(fr.flush());
        let mut core = Ffmpeg::new().unwrap();
        let direct: Vec<f32> = frames.iter().flat_map(|f| core.decode(f).unwrap().pcm[0].clone()).collect();
        let mut src = Source::new(Ffmpeg::new().unwrap());
        for f in &frames {
            src.push_syncframes(&f.bytes);
        }
        src.finish();
        let units: Vec<_> = std::iter::from_fn(|| src.next_unit()).collect();
        let got = channel(&units, 0);
        assert_eq!(got.len(), direct.len());
        assert!(got[..delay].iter().all(|v| *v == 0.0), "{file}");
        assert_eq!(&got[delay..], &direct[..direct.len() - delay], "{file}");
    }
}

