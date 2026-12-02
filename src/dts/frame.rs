// SPDX-License-Identifier: LGPL-3.0-or-later
//! One DTS access unit out of a burst's frame: the core, and the extension
//! substream (EXSS) after it when there is one. Kodi hands a Master Audio
//! or High Resolution frame over as `[core][EXSS]` and a core-only frame as
//! `[core]`; only the first substream is counted, as Kodi does (it drops a
//! second one).

use super::Fail;

/// The extension substream's sync word, big-endian.
const EXSS_SYNC: [u8; 4] = dca::SYNCWORD_SUBSTREAM.to_be_bytes();

/// The core and its extension substream, as the decoder takes them
/// (`dca::HdDecoder::decode_into`).
#[derive(Clone, Copy, Debug)]
pub struct Au<'a> {
    pub core: &'a [u8],
    pub exss: Option<&'a [u8]>,
}

/// The framings Kodi hands over unchanged that are not the 16-bit
/// big-endian core: 14-bit and little-endian words (their sync words, ETSI
/// TS 102 114 section 5.3). They are refused, never played.
fn other_framing(frame: &[u8]) -> bool {
    matches!(frame.get(..4), Some([0xFE, 0x7F, 0x01, 0x80] | [0x1F, 0xFF, 0xE8, 0x00] | [0xFF, 0x1F, 0x00, 0xE8]))
}

/// Splits `frame` into its core and extension substream. A core that is
/// shorter than its header says, or an extension substream that does not
/// fit in what follows the core, is a damaged frame.
pub fn split(frame: &[u8]) -> Result<Au<'_>, Fail> {
    let info = match dca::parse_header(frame) {
        Ok(i) => i,
        Err(_) if other_framing(frame) => return Err(Fail::Unsupported),
        Err(_) => return Err(Fail::Header),
    };
    let core = frame.get(..info.frame_size).ok_or(Fail::Core)?;
    let rest = &frame[info.frame_size..];
    if rest.is_empty() {
        return Ok(Au { core, exss: None });
    }
    if rest.len() < EXSS_SYNC.len() || rest[..4] != EXSS_SYNC {
        // Bytes after the core that are no extension substream: a damaged
        // one (a frame is the core and the substream, nothing else). Hand them
        // on as the substream, so the HD decoder refuses them and the core
        // plays as a counted fallback, not as a core-only frame that nothing
        // counted.
        return Ok(Au { core, exss: Some(rest) });
    }
    let size = dca::exss_substream_size(rest).ok_or(Fail::Exss)?;
    let exss = rest.get(..size).ok_or(Fail::Exss)?;
    Ok(Au { core, exss: Some(exss) })
}

/// The frames of an elementary stream held whole in memory (`ffmpeg -c:a
/// copy -f dts`: `[core][EXSS]` one after the other), each as a burst's
/// frame is: a stream's bytes that are no frame are skipped, a last frame cut
/// short is left out.
pub fn elementary(stream: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut at = 0;
    std::iter::from_fn(move || {
        loop {
            let rest = stream.get(at..)?;
            let sync = rest.windows(4).position(|w| w == dca::SYNCWORD_CORE_BE.to_be_bytes())?;
            let frame = &rest[sync..];
            let Ok(info) = dca::parse_header(frame) else {
                at += sync + 1;
                continue;
            };
            let mut end = info.frame_size;
            if frame.len() >= end + 4 && frame[end..end + 4] == EXSS_SYNC {
                end += dca::exss_substream_size(&frame[end..]).unwrap_or(0);
            }
            let Some(whole) = frame.get(..end) else {
                at = stream.len();
                return None;
            };
            at += sync + end;
            return Some(whole);
        }
    })
}

#[cfg(any(test, feature = "test-support"))]
#[allow(dead_code, unused_imports)]
pub mod tests {
    use super::*;

    /// The committed core-only fixtures: a stereo tone at 48 kHz and a mono
    /// tone at 96 kHz, ten frames each.
    pub const STEREO: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/vendor/dca/tests/fixtures/dts_core_tone_10f.dts"));
    pub const MONO_96K: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/vendor/dca/tests/fixtures/dts_core_96k_mono_tone_10f.dts"));

    /// The core frames of a fixture.
    pub fn cores(stream: &[u8]) -> Vec<Vec<u8>> {
        let mut x = dca::Extractor::default();
        x.push_bytes(stream);
        std::iter::from_fn(|| x.next_frame().ok().flatten()).map(|f| f.as_bytes().to_vec()).collect()
    }

    #[test]
    fn a_core_frame_splits_to_itself_and_no_extension() {
        for stream in [STEREO, MONO_96K] {
            let frames = cores(stream);
            assert_eq!(frames.len(), 10);
            for f in &frames {
                let au = split(f).unwrap();
                assert_eq!((au.core, au.exss), (&f[..], None));
            }
        }
    }

    #[test]
    fn an_elementary_stream_is_cut_into_its_frames() {
        let whole: Vec<&[u8]> = elementary(STEREO).collect();
        assert_eq!(whole.len(), 10);
        assert_eq!(whole.concat(), STEREO);
        // junk in front, a last frame cut short
        let mut stream = vec![1u8, 2, 3];
        stream.extend_from_slice(&STEREO[..2000]);
        let got: Vec<&[u8]> = elementary(&stream).collect();
        assert_eq!(got.len(), 4);
        assert_eq!(got[..], whole[..4]);
    }

    /// What follows the core that is not an extension substream is handed on
    /// as a (damaged) one, so the HD decoder refuses it and the core plays as a
    /// counted fallback; a core cut short or not a core at all is refused, each
    /// as what it is.
    #[test]
    fn damaged_and_foreign_frames_are_refused_as_what_they_are() {
        let f = &cores(STEREO)[0];
        let mut padded = f.clone();
        padded.extend([0u8; 40]);
        assert!(matches!(split(&padded), Ok(Au { core, exss: Some(rest) }) if core == &f[..] && rest == &[0u8; 40][..]));
        // nothing after the core: a core-only frame
        assert!(matches!(split(f), Ok(Au { core, exss: None }) if core == &f[..]));
        assert!(matches!(split(&f[..f.len() - 1]), Err(Fail::Core)));
        assert!(matches!(split(&f[..10]), Err(Fail::Header)));
        assert!(matches!(split(&[0u8; 64]), Err(Fail::Header)));
        // a sync word of another framing (little-endian words, 14-bit words)
        for sync in [[0xFE, 0x7F, 0x01, 0x80], [0x1F, 0xFF, 0xE8, 0x00], [0xFF, 0x1F, 0x00, 0xE8]] {
            let mut other = f.clone();
            other[..4].copy_from_slice(&sync);
            assert!(matches!(split(&other), Err(Fail::Unsupported)), "{sync:02x?}");
        }
        // an extension substream's sync with nothing valid behind it
        let mut bad = f.clone();
        bad.extend(EXSS_SYNC);
        bad.extend([0u8; 30]);
        assert!(matches!(split(&bad), Err(Fail::Exss)));
    }
}
