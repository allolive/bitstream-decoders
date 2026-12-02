// SPDX-License-Identifier: LGPL-3.0-or-later
//! Synthetic E-AC-3 frames with JOC and object metadata, for tests (this crate's and a
//! caller's: feature `test-support`).

use crate::eac3::frame::ProgramFrame;

/// An E-AC-3 5.1 frame at 48 kHz, six blocks, 1024 bytes, carrying `payloads` (EMDF id,
/// bytes, sample offset if given).
pub fn joc_frame_at(payloads: &[(u32, &[u8], Option<u32>)]) -> ProgramFrame {
    let mut w = crate::eac3::emdf::tests::Writer::default();
    w.put(16, 0x0b77);
    w.put(2, 0); // strmtyp
    w.put(3, 0); // substreamid
    w.put(11, 511); // 1024 bytes
    w.put(2, 0); // fscod: 48 kHz
    w.put(2, 3); // numblkscod: six blocks
    w.put(3, 7); // acmod
    w.put(1, 1); // lfeon
    w.put(5, 16); // bsid
    w.put(5, 27); // dialnorm
    w.put(1, 0); // compre
    w.put(1, 0); // mixmdate
    w.put(1, 0); // infomdate
    w.put(1, 0); // addbsie
    w.put(32, 0);
    crate::eac3::emdf::tests::container_bits_at(&mut w, payloads);
    let mut f = w.bytes;
    f.resize(1024, 0);
    let mut framer = crate::eac3::frame::Framer::default();
    assert!(framer.push(&f).is_none());
    framer.flush().unwrap()
}

/// A 7.1 program frame with an AC-3 core: an AC-3 3/2 syncframe with an LFE (bsid 6, 448
/// kb/s at 48 kHz) and an E-AC-3 dependent substream after it (Ls, Rs, Lrs/Rrs by its
/// `chanmap`, 1024 bytes) whose addbsi flags the JOC extension (TS 103 420 8.3) when
/// `extension` and which carries `payloads` (TS 103 420 8.2).
pub fn ac3_core_frame_at(payloads: &[(u32, &[u8], Option<u32>)], extension: bool) -> ProgramFrame {
    let mut ac3 = vec![0u8; 1792];
    ac3[..7].copy_from_slice(&[0x0b, 0x77, 0, 0, 30, 6 << 3, 7 << 5 | 1]);
    let mut w = crate::eac3::emdf::tests::Writer::default();
    w.put(16, 0x0b77);
    w.put(2, 1); // strmtyp: dependent
    w.put(3, 0); // substreamid
    w.put(11, 511); // 1024 bytes
    w.put(2, 0); // fscod: 48 kHz
    w.put(2, 3); // numblkscod: six blocks
    w.put(3, 5); // acmod 3/1: four channels, as chanmap names them
    w.put(1, 0); // lfeon
    w.put(5, 16); // bsid
    w.put(5, 27); // dialnorm
    w.put(1, 0); // compre
    w.put(1, 1); // chanmape
    w.put(16, 0b0001_1010_0000_0000); // chanmap: Ls, Rs, Lrs/Rrs
    w.put(1, 0); // mixmdate
    w.put(1, 0); // infomdate
    w.put(1, extension as u64); // addbsie
    if extension {
        w.put(6, 1); // addbsil: two bytes
        w.put(7, 0); // reserved
        w.put(1, 1); // flag_ec3_extension_type_a
        w.put(8, 12); // complexity_index_type_a
    }
    w.put(32, 0);
    crate::eac3::emdf::tests::container_bits_at(&mut w, payloads);
    let mut dep = w.bytes;
    dep.resize(1024, 0);
    let mut framer = crate::eac3::frame::Framer::default();
    assert!(framer.push(&ac3).is_none() && framer.push(&dep).is_none());
    framer.flush().unwrap()
}


/// Object metadata payloads as a TrueHD Atmos stream carries them (the
/// same OAMD E-AC-3's EMDF does), short enough for a test container.
pub fn oamd_payloads() -> Vec<Vec<u8>> {
    use truehd::process::{extract::Extractor, parse::Parser};
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/truehd/fba_atmos_obj.mlp");
    let mut x = Extractor::default();
    x.push_bytes(&std::fs::read(path).unwrap());
    let mut p = Parser::default();
    x.filter_map(|f| p.parse(&f.ok()?).ok())
        .flat_map(|a| a.extra_data.into_iter().flat_map(|e| e.evo_frame).flat_map(|f| f.evo_payloads))
        .filter(|e| e.evo_payload_id == 11 && e.evo_payload_byte.len() < 120)
        .map(|e| e.evo_payload_byte.to_vec())
        .collect()
}

