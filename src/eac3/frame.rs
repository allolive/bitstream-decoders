// SPDX-License-Identifier: LGPL-3.0-or-later
//! E-AC-3 syncframes (TS 102 366 Annex E): the bsi read as far as `addbsi`,
//! which is what tells a JOC stream from a plain one (TS 103 420 8.3), and the
//! grouping of an independent substream with its dependents into one program
//! frame, the unit both the core decoder and JOC work on. An AC-3 syncframe
//! (bsid up to 10, TS 102 366 clause 4; its length from `frmsizecod`) is
//! independent substream 0 (E.1.3.1.2): alone a program frame without JOC,
//! with the E-AC-3 dependent substreams after it one like any other.

use super::bits::{Bits, Result};

pub const SYNC: [u8; 2] = [0x0b, 0x77];

#[derive(Debug, Clone, PartialEq)]
pub struct Header {
    /// 0 independent, 1 dependent, 2 converted from AC-3.
    pub strmtyp: u8,
    pub substreamid: u8,
    /// Whole syncframe, in bytes.
    pub bytes: usize,
    pub sample_rate: u32,
    /// Audio blocks of 256 samples: 1, 2, 3 or 6.
    pub blocks: usize,
    pub acmod: u8,
    pub lfeon: bool,
    pub bsid: u8,
    /// Dialogue level, 1 to 31 (-dBFS); 0 is reserved.
    pub dialnorm: u8,
    /// Heavy compression gain word (`compr`, ETSI TS 102 366 §4.4.2.9), if present.
    pub compr: Option<u8>,
    /// Line-mode dynamic range control gain word (`dynrng` from audio block 0,
    /// ETSI TS 102 366 §4.4.3.7 / §7.7.1.1), if present.
    pub dynrng: Option<u8>,
    pub chanmap: Option<u16>,
    /// `flag_ec3_extension_type_a` and `complexity_index_type_a` from addbsi.
    pub extension_a: Option<u8>,
}

impl Header {
    pub fn samples(&self) -> usize {
        self.blocks * 256
    }

    pub fn dependent(&self) -> bool {
        self.strmtyp == 1
    }

    /// AC-3, not E-AC-3.
    pub fn ac3(&self) -> bool {
        self.bsid <= 10
    }

    /// Converts an 8-bit E-AC-3 `compr` word (ETSI TS 102 366 Table 4.18) to gain in dB:
    /// top 4 bits = signed 6.02 dB shift (`-8..+7`), bottom 4 bits = linear mantissa `1.0..1.9375`.
    pub fn compr_gain_db(c: u8) -> f32 {
        let shift = ((c as i8) >> 4) as i32;
        let mant = (0x10 | (c & 0x0f)) as f32 / 16.0;
        (20.0 * mant.log10() + shift as f32 * 6.020_599_9).clamp(-24.0, 12.0)
    }

    /// Converts an 8-bit AC-3 / E-AC-3 `dynrng` word (ETSI TS 102 366 §7.7.1.1) to gain in dB:
    /// top 3 bits = signed 6.02 dB shift (`-4..+3`), bottom 5 bits = linear mantissa `1.0..1.96875`.
    pub fn dynrng_gain_db(d: u8) -> f32 {
        let shift = ((d as i8) >> 5) as i32;
        let mant = (0x20 | (d & 0x1f)) as f32 / 32.0;
        (20.0 * mant.log10() + shift as f32 * 6.020_599_9).clamp(-24.0, 24.0)
    }

    /// A frame's length from its first six bytes (sync, then the E-AC-3 frame
    /// size, or AC-3's crc1, fscod and frmsizecod; bsid tells them apart).
    pub fn frame_bytes(head: &[u8]) -> Option<usize> {
        if head.len() < 6 || head[..2] != SYNC {
            return None;
        }
        match head[5] >> 3 {
            0..=10 => ac3_bytes(head[4] >> 6, head[4] & 0x3f),
            11..=16 => Some(((u16::from_be_bytes([head[2], head[3]]) & 0x7ff) as usize + 1) * 2),
            _ => None,
        }
    }

    /// Parses the bsi of a whole syncframe (sync word included).
    pub fn parse(frame: &[u8]) -> Result<Self> {
        if frame.len() >= 6 && frame[5] >> 3 <= 10 {
            return Self::parse_ac3(frame);
        }
        let mut b = Bits::new(frame);
        if b.get(16)? != 0x0b77 {
            return Err(super::bits::OutOfBits);
        }
        let strmtyp = b.get(2)? as u8;
        let substreamid = b.get(3)? as u8;
        let bytes = (b.get(11)? as usize + 1) * 2;
        let fscod = b.get(2)?;
        let code = b.get(2)?;
        // at the half rates (fscod 3) the field is fscod2, and a frame is six blocks
        let (sample_rate, blocks, numblkscod) = match fscod {
            3 => ([24000, 22050, 16000, 0][code as usize], 6, 3),
            f => ([48000, 44100, 32000][f as usize], [1, 2, 3, 6][code as usize], code),
        };
        let acmod = b.get(3)? as u8;
        let lfeon = b.bit()?;
        let bsid = b.get(5)? as u8;
        let mut h = Header {
            strmtyp,
            substreamid,
            bytes,
            sample_rate,
            blocks,
            acmod,
            lfeon,
            bsid,
            dialnorm: 0,
            compr: None,
            dynrng: None,
            chanmap: None,
            extension_a: None,
        };
        if !(11..=16).contains(&bsid) {
            // AC-3 (or unknown): its bsi differs and carries no JOC
            return Ok(h);
        }
        h.dialnorm = b.get(5)? as u8;
        if b.bit()? {
            h.compr = Some(b.get(8)? as u8);
        }
        if acmod == 0 {
            b.skip(5)?;
            if b.bit()? {
                b.skip(8)?;
            }
        }
        if strmtyp == 1 && b.bit()? {
            h.chanmap = Some(b.get(16)? as u16);
        }
        if b.bit()? {
            mixing_metadata(&mut b, &h, numblkscod)?;
        }
        if b.bit()? {
            // infomdate
            b.skip(5)?; // bsmod, copyrightb, origbs
            if acmod == 2 {
                b.skip(4)?;
            }
            if acmod >= 6 {
                b.skip(2)?;
            }
            if b.bit()? {
                b.skip(8)?;
            }
            if acmod == 0 && b.bit()? {
                b.skip(8)?;
            }
            if fscod < 3 {
                b.skip(1)?;
            }
        }
        if strmtyp == 0 && numblkscod != 3 {
            b.skip(1)?; // convsync
        }
        if strmtyp == 2 {
            let blkid = numblkscod == 3 || b.bit()?;
            if blkid {
                b.skip(6)?;
            }
        }
        if b.bit()? {
            let addbsil = b.get(6)? as usize + 1;
            let end = b.pos() + addbsil * 8;
            if addbsil >= 2 {
                b.skip(7)?;
                if b.bit()? {
                    h.extension_a = Some(b.get(8)? as u8);
                }
            }
            b = Bits::at(frame, end, frame.len() * 8);
        }
        // Best-effort parse of `audfrm` + `audblk(0)` for Line-mode `dynrng`
        // (truncated header-only slices in unit tests still succeed with `dynrng: None`).
        h.dynrng = parse_eac3_audblk0_dynrng(&mut b, &h, numblkscod).ok().flatten();
        Ok(h)
    }

    /// An AC-3 syncframe's header: the channels, as far as `lfeon`.
    fn parse_ac3(frame: &[u8]) -> Result<Self> {
        let mut b = Bits::new(frame);
        if b.get(16)? != 0x0b77 {
            return Err(super::bits::OutOfBits);
        }
        b.skip(16)?; // crc1
        let fscod = b.get(2)? as u8;
        let frmsizecod = b.get(6)? as u8;
        let bytes = ac3_bytes(fscod, frmsizecod).ok_or(super::bits::OutOfBits)?;
        let bsid = b.get(5)? as u8;
        b.skip(3)?; // bsmod
        let acmod = b.get(3)? as u8;
        if acmod & 1 != 0 && acmod != 1 {
            b.skip(2)?; // cmixlev
        }
        if acmod & 4 != 0 {
            b.skip(2)?; // surmixlev
        }
        if acmod == 2 {
            b.skip(2)?; // dsurmod
        }
        let lfeon = b.bit()?;
        let dialnorm = b.get(5)? as u8;
        let compr = if b.bit()? { Some(b.get(8)? as u8) } else { None };
        let dynrng = parse_ac3_audblk0_dynrng(&mut b, acmod).ok().flatten();
        Ok(Header {
            strmtyp: 0,
            substreamid: 0,
            bytes,
            sample_rate: [48000, 44100, 32000][fscod as usize],
            blocks: 6,
            acmod,
            lfeon,
            bsid,
            dialnorm,
            compr,
            dynrng,
            chanmap: None,
            extension_a: None,
        })
    }
}

/// Skips the remainder of AC-3 `bsi` after `compr` and reads `dynrng` from `audblk(0)`
/// (ETSI TS 102 366 §4.3.2 & §4.3.3).
fn parse_ac3_audblk0_dynrng(b: &mut Bits, acmod: u8) -> Result<Option<u8>> {
    if b.bit()? {
        b.skip(8)?; // langcod
    }
    if b.bit()? {
        b.skip(7)?; // mixlevel(5) + roomtyp(2)
    }
    if acmod == 0 {
        b.skip(5)?; // dialnorm2
        if b.bit()? {
            b.skip(8)?; // compr2
        }
        if b.bit()? {
            b.skip(8)?; // langcod2
        }
        if b.bit()? {
            b.skip(7)?; // mixlevel2(5) + roomtyp2(2)
        }
    }
    b.skip(2)?; // copyrightb + origbs
    if b.bit()? {
        b.skip(14)?; // timecod1 / xbsi1
    }
    if b.bit()? {
        b.skip(14)?; // timecod2 / xbsi2
    }
    if b.bit()? {
        let addbsil = b.get(6)? as usize + 1;
        b.skip(addbsil * 8)?;
    }
    let nfchans = [2usize, 1, 2, 3, 3, 4, 4, 5][acmod as usize];
    b.skip(nfchans)?; // blksw
    b.skip(nfchans)?; // dithflag
    Ok(if b.bit()? { Some(b.get(8)? as u8) } else { None })
}

/// Skips E-AC-3 `audfrm` and the start of `audblk(0)` to read `dynrng`
/// (ETSI TS 102 366 Annex E §E.1.2.2 & §E.1.2.3).
fn parse_eac3_audblk0_dynrng(b: &mut Bits, h: &Header, numblkscod: u32) -> Result<Option<u8>> {
    let nfchans = [2usize, 1, 2, 3, 3, 4, 4, 5][h.acmod as usize];
    let blocks = h.blocks;
    let (expstre, ahte) = if numblkscod == 3 { (b.bit()?, b.bit()?) } else { (true, false) };
    let snroffststr = b.get(2)?;
    let transproce = b.bit()?;
    let blkswe = b.bit()?;
    let dithflage = b.bit()?;
    let _bamode = b.bit()?;
    let _frmfgaincode = b.bit()?;
    let _dbaflde = b.bit()?;
    let _skipflde = b.bit()?;
    let spxattene = b.bit()?;

    let mut cplinu = [false; 6];
    let mut cpl_no_restream = true;
    if h.acmod > 1 {
        cplinu[0] = b.bit()?;
        for blk in 1..blocks {
            if b.bit()? {
                cpl_no_restream = false;
                cplinu[blk] = b.bit()?;
            } else {
                cplinu[blk] = cplinu[blk - 1];
            }
        }
    }

    // Track per-channel exponent-strategy reuse counts (needed when `ahte` is set:
    // AHT is only signalled for channels whose 6 blocks use D15/D25/D45 on blk 0 and REUSE on blks 1..5,
    // and for the coupling channel only when `cplstre` is never re-sent in blks 1..5).
    let mut cpl_aht_cand = false;
    let mut ch_aht_cand = [false; 5];
    if expstre {
        let mut cpl_reuse = 0usize;
        let mut ch_reuse = [0usize; 5];
        for (blk, &has_cpl) in cplinu.iter().enumerate().take(blocks) {
            if has_cpl {
                let s = b.get(2)?;
                if blk > 0 && s == 0 {
                    cpl_reuse += 1;
                }
            }
            for ch in 0..nfchans {
                let s = b.get(2)?;
                if blk > 0 && s == 0 {
                    ch_reuse[ch] += 1;
                }
            }
        }
        cpl_aht_cand = cpl_no_restream && cplinu[..blocks].iter().all(|&c| c) && cpl_reuse == 5;
        for ch in 0..nfchans {
            ch_aht_cand[ch] = ch_reuse[ch] == 5;
        }
    } else {
        // `numblkscod == 3` with 5-bit frame exponent strategy (ETSI TS 102 366 Table E.2.14 /
        // FFmpeg `ff_eac3_frm_expstr`): only code 0 is `[D15, REUSE, REUSE, REUSE, REUSE, REUSE]`.
        if h.acmod > 1 && cplinu[..blocks].iter().any(|&c| c) {
            let code = b.get(5)?;
            cpl_aht_cand = cpl_no_restream && cplinu[..blocks].iter().all(|&c| c) && code == 0;
        }
        for ch in 0..nfchans {
            let code = b.get(5)?;
            ch_aht_cand[ch] = code == 0;
        }
    }

    let mut lfe_aht_cand = false;
    if h.lfeon {
        let mut lfe_reuse = 0usize;
        for blk in 0..blocks {
            if !b.bit()? && blk > 0 {
                lfe_reuse += 1;
            }
        }
        lfe_aht_cand = blocks == 6 && lfe_reuse == 5;
    }

    if h.strmtyp == 0 {
        let convexpstre = numblkscod == 3 || b.bit()?;
        if convexpstre {
            for _ in 0..nfchans {
                b.skip(5)?;
            }
        }
    }

    if ahte {
        if cpl_aht_cand {
            b.skip(1)?; // cplahtinu
        }
        for &cand in &ch_aht_cand[..nfchans] {
            if cand {
                b.skip(1)?; // chahtinu
            }
        }
        if lfe_aht_cand {
            b.skip(1)?; // lfeahtinu
        }
    }

    if snroffststr == 0 {
        b.skip(10)?; // frmcsnroffst(6) + frmfsnroffst(4)
    }
    if transproce {
        for _ in 0..nfchans {
            if b.bit()? {
                b.skip(18)?; // transprocloc(10) + transproclen(8)
            }
        }
    }
    if spxattene {
        for _ in 0..nfchans {
            if b.bit()? {
                b.skip(5)?; // spxattencod
            }
        }
    }
    if numblkscod != 0 && b.bit()? {
        // blkstrtinfo: (blocks - 1) * (4 + ceil(log2(frmsiz + 1))) bits,
        // where frmsiz = bytes/2 - 1 (ETSI TS 102 366 §E.1.3.1.25).
        let frmsiz_words = (h.bytes / 2).max(1);
        let frmsiz_bits = (usize::BITS - (frmsiz_words - 1).leading_zeros()) as usize;
        let nblkstrtbits = (blocks - 1) * (4 + frmsiz_bits);
        b.skip(nblkstrtbits)?;
    }

    // Start of audblk(0): blksw, dithflag, dynrnge/dynrng.
    if blkswe {
        b.skip(nfchans)?;
    }
    if dithflage {
        b.skip(nfchans)?;
    }
    Ok(if b.bit()? { Some(b.get(8)? as u8) } else { None })
}

/// An AC-3 syncframe's length (TS 102 366 table 4.13), from its sample rate
/// and bit rate codes.
fn ac3_bytes(fscod: u8, frmsizecod: u8) -> Option<usize> {
    const KBPS: [usize; 19] = [32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640];
    let kbps = *KBPS.get(frmsizecod as usize / 2)?;
    let words = match fscod {
        0 => kbps * 2,
        1 => kbps * 320 / 147 + (frmsizecod & 1) as usize,
        2 => kbps * 3,
        _ => return None,
    };
    Some(words * 2)
}

fn mixing_metadata(b: &mut Bits, h: &Header, numblkscod: u32) -> Result<()> {
    let acmod = h.acmod;
    if acmod > 2 {
        b.skip(2)?;
    }
    if acmod & 1 != 0 && acmod > 2 {
        b.skip(6)?;
    }
    if acmod & 4 != 0 {
        b.skip(6)?;
    }
    if h.lfeon && b.bit()? {
        b.skip(5)?;
    }
    if h.strmtyp != 0 {
        return Ok(());
    }
    if b.bit()? {
        b.skip(6)?;
    }
    if acmod == 0 && b.bit()? {
        b.skip(6)?;
    }
    if b.bit()? {
        b.skip(6)?;
    }
    match b.get(2)? {
        1 => b.skip(5)?,
        2 => b.skip(12)?,
        3 => {
            let mixdeflen = b.get(5)? as usize;
            let start = b.pos();
            if b.bit()? {
                b.skip(5)?;
                for _ in 0..7 {
                    if b.bit()? {
                        b.skip(4)?;
                    }
                }
                if b.bit()? {
                    for _ in 0..2 {
                        if b.bit()? {
                            b.skip(4)?;
                        }
                    }
                }
            }
            if b.bit()? {
                b.skip(5)?;
                if b.bit()? {
                    b.skip(7)?;
                    if b.bit()? {
                        b.skip(8)?;
                    }
                }
            }
            // mixdata and its fill take the field to (mixdeflen + 2) bytes from mixdata2e on
            let used = b.pos() - start;
            let total = 8 * (mixdeflen + 2);
            b.skip(total.saturating_sub(used))?;
        }
        _ => {}
    }
    if acmod < 2 {
        if b.bit()? {
            b.skip(14)?;
        }
        if acmod == 0 && b.bit()? {
            b.skip(14)?;
        }
    }
    if b.bit()? {
        if numblkscod == 0 {
            b.skip(5)?;
        } else {
            for _ in 0..[1, 2, 3, 6][numblkscod as usize] {
                if b.bit()? {
                    b.skip(5)?;
                }
            }
        }
    }
    Ok(())
}

/// The channels a syncframe codes, in Dolby order (acmod's, then the LFE).
pub fn channels(acmod: u8, lfeon: bool) -> Vec<&'static str> {
    let mut c = Vec::new();
    channels_into(acmod, lfeon, &mut c);
    c
}

/// The same into `c`, in place.
pub fn channels_into(acmod: u8, lfeon: bool, c: &mut Vec<&'static str>) {
    let main: &[&'static str] = match acmod {
        0 => &["L", "R"],
        1 => &["C"],
        2 => &["L", "R"],
        3 => &["L", "C", "R"],
        4 => &["L", "R", "Cb"],
        5 => &["L", "C", "R", "Cb"],
        6 => &["L", "R", "Ls", "Rs"],
        _ => &["L", "C", "R", "Ls", "Rs"],
    };
    c.clear();
    c.extend_from_slice(main);
    if lfeon {
        c.push("LFE");
    }
}

/// One program frame: the independent substream 0 syncframe and the dependent
/// syncframes after it, as one byte run (what a decoder takes as one packet).
#[derive(Debug, Clone, Default)]
pub struct ProgramFrame {
    pub bytes: Vec<u8>,
    /// Header and byte range of each syncframe in `bytes`.
    pub parts: Vec<(Header, std::ops::Range<usize>)>,
}

impl ProgramFrame {
    pub fn independent(&self) -> &Header {
        &self.parts[0].0
    }

    pub fn samples(&self) -> usize {
        self.independent().samples()
    }

    /// The syncframe that carries the object metadata: the last dependent one if
    /// any (TS 103 420 8.2), else the independent one.
    pub fn carrier(&self) -> (&Header, &[u8]) {
        let (h, r) = self.parts.last().unwrap();
        (h, &self.bytes[r.clone()])
    }
}

/// Groups a stream of syncframes into program frames. Frames of other
/// independent substreams (substreamid > 0) and their dependents are left out.
#[derive(Default)]
pub struct Framer {
    cur: Option<ProgramFrame>,
    /// Frames handed back, to gather the next ones in: two, the one being
    /// decoded and the one being gathered when a reset comes between them.
    spare: [Option<ProgramFrame>; 2],
    /// Inside an independent substream other than 0: its dependents are not ours.
    other: bool,
    pub bad: u64,
}

impl Framer {
    /// Takes one syncframe; returns the program frame it completes, if any.
    pub fn push(&mut self, frame: &[u8]) -> Option<ProgramFrame> {
        let Ok(h) = Header::parse(frame) else {
            self.bad += 1;
            return None;
        };
        // no sample rate (E-AC-3's fscod 3 and fscod2 3): nothing can play it, its
        // burst's time is a frame lost (`Source::push_s16le`) at the stream's rate
        if h.bsid > 16 || h.bytes != frame.len() || h.sample_rate == 0 {
            self.bad += 1;
            return None;
        }
        if h.dependent() {
            if !self.other
                && let Some(c) = &mut self.cur
            {
                let at = c.bytes.len();
                c.bytes.extend_from_slice(frame);
                c.parts.push((h, at..at + frame.len()));
            }
            return None;
        }
        if h.substreamid != 0 {
            self.other = true;
            return None;
        }
        self.other = false;
        let done = self.cur.take();
        let mut f = self.spare.iter_mut().find_map(Option::take).unwrap_or_default();
        f.bytes.clear();
        f.bytes.extend_from_slice(frame);
        f.parts.clear();
        f.parts.push((h, 0..frame.len()));
        self.cur = Some(f);
        done
    }

    /// Nothing gathered, as new; the frame being gathered kept as a spare
    /// (beside one handed back: neither is freed here).
    pub fn reset(&mut self) {
        if let Some(f) = self.cur.take() {
            self.keep(f);
        }
        (self.other, self.bad) = (false, 0);
    }

    /// Hands a frame back once it is decoded: its buffers gather the next one.
    pub fn recycle(&mut self, f: ProgramFrame) {
        self.keep(f);
    }

    /// A frame's buffers kept for the next; a third (a caller holding several) goes.
    fn keep(&mut self, f: ProgramFrame) {
        if let Some(slot) = self.spare.iter_mut().find(|s| s.is_none()) {
            *slot = Some(f);
        }
    }

    /// The frame being gathered, once no more of it can come (end of a file).
    pub fn flush(&mut self) -> Option<ProgramFrame> {
        self.cur.take()
    }
}

/// Splits a raw E-AC-3 elementary stream (an `.ec3` file) into syncframes.
pub fn split(stream: &[u8]) -> Vec<&[u8]> {
    syncframes(stream).collect()
}

/// The syncframes of a raw stream, one at a time.
pub fn syncframes(stream: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut p = 0;
    std::iter::from_fn(move || {
        while p + 4 <= stream.len() {
            match Header::frame_bytes(&stream[p..]) {
                Some(n) if p + n <= stream.len() => {
                    p += n;
                    return Some(&stream[p - n..p]);
                }
                Some(_) => return None,
                None => p += 1,
            }
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An AC-3 syncframe, 3/2 with an LFE, of its rate and bit rate codes.
    fn ac3(fscod: u8, frmsizecod: u8) -> Vec<u8> {
        let mut f = vec![0u8; ac3_bytes(fscod, frmsizecod).unwrap()];
        f[..6].copy_from_slice(&[0x0b, 0x77, 0, 0, fscod << 6 | frmsizecod, 8 << 3]);
        f[6] = 7 << 5 | 1; // acmod 3/2, cmixlev and surmixlev 0, lfeon
        f
    }

    #[test]
    fn ac3_frames_have_their_table_length_and_are_program_frames_of_their_own() {
        assert_eq!(ac3_bytes(0, 30), Some(1792)); // 448 kb/s at 48 kHz
        assert_eq!(ac3_bytes(1, 1), Some(140)); // 32 kb/s at 44.1 kHz: 69 words, and one more
        assert_eq!(ac3_bytes(2, 0), Some(192));
        assert_eq!(ac3_bytes(0, 38), None);
        let h = Header::parse(&ac3(0, 30)).unwrap();
        assert!(h.ac3() && h.lfeon && h.acmod == 7, "{h:?}");
        assert_eq!((h.samples(), h.bytes, h.sample_rate), (1536, 1792, 48000));
        assert_eq!(channels(h.acmod, h.lfeon), ["L", "C", "R", "Ls", "Rs", "LFE"]);
        let stream = [ac3(0, 30), ac3(0, 30), ac3(0, 31)].concat();
        let parts = split(&stream);
        assert_eq!(parts.len(), 3);
        let mut fr = Framer::default();
        let mut got: Vec<ProgramFrame> = parts.iter().filter_map(|p| fr.push(p)).collect();
        got.extend(fr.flush());
        assert_eq!((got.len(), fr.bad), (3, 0));
        assert!(got.iter().all(|f| f.parts.len() == 1 && f.independent().ac3()));
    }

    /// A reset while a frame is being gathered and one is handed back
    /// (a reset without the burst-end flush) keeps both frames' buffers:
    /// nothing freed, and the next two frames gathered in them.
    #[test]
    fn a_reset_keeps_the_frame_gathered_and_the_spare() {
        let f = ac3(0, 30);
        let mut fr = Framer::default();
        assert!(fr.push(&f).is_none());
        let done = fr.push(&f).unwrap();
        fr.recycle(done);
        assert!(fr.cur.is_some() && fr.spare.iter().any(Option::is_some));
        let n = crate::alloc_count::count(|| {
            fr.reset();
            let a = fr.push(&f);
            assert!(a.is_none());
            let b = fr.push(&f).unwrap();
            fr.recycle(b);
            let c = fr.push(&f).unwrap();
            fr.recycle(c);
        });
        assert_eq!(n, 0, "allocations and frees");
    }

    /// At the half rates the block count field is fscod2: the frame has six
    /// blocks, no convsync bit, and its addbsi reads where it is.
    #[test]
    fn half_rate_frames_have_six_blocks_and_their_addbsi_read() {
        let mut w = crate::eac3::emdf::tests::Writer::default();
        w.put(16, 0x0b77);
        w.put(2, 0); // strmtyp
        w.put(3, 0); // substreamid
        w.put(11, 127); // 256 bytes
        w.put(2, 3); // fscod
        w.put(2, 0); // fscod2: 24 kHz
        w.put(3, 7); // acmod
        w.put(1, 1); // lfeon
        w.put(5, 16); // bsid
        w.put(5, 27); // dialnorm
        w.put(1, 0); // compre
        w.put(1, 0); // mixmdate
        w.put(1, 0); // infomdate
        w.put(1, 1); // addbsie
        w.put(6, 1); // addbsil: 2 bytes
        w.put(7, 0);
        w.put(1, 1);
        w.put(8, 0x42);
        let mut f = w.bytes;
        f.resize(256, 0);
        let h = Header::parse(&f).unwrap();
        assert_eq!((h.blocks, h.sample_rate, h.extension_a), (6, 24_000, Some(0x42)), "{h:?}");
    }

    use crate::eac3::emdf::tests::Writer;

    /// What `eac3` puts in a header: the fields before `dialnorm`.
    #[derive(Clone, Copy)]
    struct Fields {
        strmtyp: u64,
        substreamid: u64,
        fscod: u64,
        code: u64,
        acmod: u64,
        lfeon: u64,
        bsid: u64,
    }

    const PLAIN: Fields = Fields { strmtyp: 0, substreamid: 0, fscod: 0, code: 3, acmod: 7, lfeon: 1, bsid: 16 };

    /// A 64-byte E-AC-3 syncframe (TS 102 366 E.1.2.2): `f`'s fields,
    /// dialnorm 24, `body` from `compre` up to `addbsie`, then an addbsi of
    /// two bytes whose extension byte is 0x5a. The extension read back says
    /// every field before it was read at its width.
    fn eac3(f: Fields, body: impl FnOnce(&mut Writer)) -> Vec<u8> {
        let mut w = Writer::default();
        w.put(16, 0x0b77);
        w.put(2, f.strmtyp);
        w.put(3, f.substreamid);
        w.put(11, 31);
        w.put(2, f.fscod);
        w.put(2, f.code);
        w.put(3, f.acmod);
        w.put(1, f.lfeon);
        w.put(5, f.bsid);
        w.put(5, 24);
        body(&mut w);
        w.put(1, 1); // addbsie
        w.put(6, 1); // addbsil: two bytes
        w.put(7, 0);
        w.put(1, 1);
        w.put(8, 0x5a);
        assert!(w.bytes.len() <= 64, "{} bytes", w.bytes.len());
        let mut b = w.bytes;
        b.resize(64, 0);
        b
    }

    fn header(f: Fields, body: impl FnOnce(&mut Writer)) -> Header {
        Header::parse(&eac3(f, body)).unwrap()
    }

    /// Dual mono (acmod 0) with an LFE, one block: the second programme's
    /// dialnorm and compr, every mixing field its mode has, the pan of both
    /// programmes, one block's mixing config, the second audprodi, convsync.
    #[test]
    fn a_dual_mono_header_with_all_its_mixing_metadata_is_read_to_its_addbsi() {
        let f = Fields { acmod: 0, code: 0, ..PLAIN };
        let h = header(f, |w| {
            w.put(1, 1); // compre
            w.put(8, 0xff);
            w.put(5, 31); // dialnorm2
            w.put(1, 1); // compr2e
            w.put(8, 0xff);
            w.put(1, 1); // mixmdate
            w.put(1, 1); // lfemixlevcode
            w.put(5, 31);
            w.put(1, 1); // pgmscle
            w.put(6, 63);
            w.put(1, 1); // pgmscl2e
            w.put(6, 63);
            w.put(1, 1); // extpgmscle
            w.put(6, 63);
            w.put(2, 1); // mixdef 1
            w.put(5, 31);
            w.put(1, 1); // paninfoe
            w.put(14, 0x3fff);
            w.put(1, 1); // paninfo2e
            w.put(14, 0x3fff);
            w.put(1, 1); // frmmixcfginfoe
            w.put(5, 31); // one block: blkmixcfginfo[0]
            w.put(1, 1); // infomdate
            w.put(5, 31);
            w.put(1, 1); // audprodie
            w.put(8, 0xff);
            w.put(1, 1); // audprodi2e
            w.put(8, 0xff);
            w.put(1, 1); // sourcefscod
            w.put(1, 1); // convsync
        });
        assert_eq!((h.acmod, h.lfeon, h.blocks, h.sample_rate, h.dialnorm), (0, true, 1, 48_000, 24));
        assert_eq!((h.chanmap, h.extension_a), (None, Some(0x5a)), "{h:?}");
        assert!(!h.ac3() && !h.dependent());
    }

    /// 3/2 at 44.1 kHz, six blocks: the downmix levels, mixdef 3 (its
    /// mixdata all ones, longer than the fields it may hold), each block's
    /// mixing config, dsurexmod; no convsync at six blocks.
    #[test]
    fn a_five_channel_header_with_a_mixdef_of_its_own_length_is_read_to_its_addbsi() {
        let f = Fields { fscod: 1, code: 3, lfeon: 0, ..PLAIN };
        let h = header(f, |w| {
            w.put(1, 0); // compre
            w.put(1, 1); // mixmdate
            w.put(2, 3); // dmixmod
            w.put(6, 63); // ltrtcmixlev, lorocmixlev
            w.put(6, 63); // ltrtsurmixlev, lorosurmixlev
            w.put(1, 0); // pgmscle
            w.put(1, 0); // extpgmscle
            w.put(2, 3); // mixdef 3
            w.put(5, 31); // mixdeflen: 33 bytes of mixdata
            for _ in 0..33 {
                w.put(8, 0xff);
            }
            w.put(1, 1); // frmmixcfginfoe
            for _ in 0..6 {
                w.put(1, 1);
                w.put(5, 31);
            }
            w.put(1, 1); // infomdate
            w.put(5, 0);
            w.put(2, 3); // dsurexmod
            w.put(1, 0); // audprodie
            w.put(1, 1); // sourcefscod
        });
        assert_eq!((h.blocks, h.sample_rate, h.extension_a), (6, 44_100, Some(0x5a)), "{h:?}");
        assert_eq!(h.samples(), 1536);
    }

    /// Mixdef 3 with its mixdata all zeros, mixdef 2, and the other block
    /// counts: each takes the field to where the spec puts its end.
    #[test]
    fn every_mixdef_and_block_count_ends_where_the_spec_says() {
        // mixdef 3, zero mixdata, two blocks with one mixing config
        let h = header(Fields { code: 1, acmod: 2, lfeon: 0, ..PLAIN }, |w| {
            w.put(1, 0);
            w.put(1, 1); // mixmdate: acmod 2 has no levels
            w.put(1, 0);
            w.put(1, 0);
            w.put(2, 3);
            w.put(5, 0); // two bytes of mixdata
            w.put(16, 0);
            w.put(1, 1); // frmmixcfginfoe: per block
            w.put(1, 1);
            w.put(5, 31);
            w.put(1, 0);
            w.put(1, 1); // infomdate, acmod 2: dsurmod and dheadphonmod
            w.put(5, 0);
            w.put(4, 15);
            w.put(1, 0);
            w.put(1, 1);
            w.put(1, 0); // convsync
        });
        assert_eq!((h.blocks, h.extension_a), (2, Some(0x5a)), "{h:?}");
        // mixdef 2 and its 12 bits, a centre-only programme's one pan, three blocks
        let h = header(Fields { code: 2, acmod: 1, lfeon: 0, ..PLAIN }, |w| {
            w.put(1, 0);
            w.put(1, 1);
            w.put(1, 0);
            w.put(1, 0);
            w.put(2, 2);
            w.put(12, 0xfff);
            w.put(1, 1); // paninfoe
            w.put(14, 0);
            w.put(1, 0); // frmmixcfginfoe
            w.put(1, 0); // infomdate
            w.put(1, 0); // convsync
        });
        assert_eq!((h.blocks, h.acmod, h.extension_a), (3, 1, Some(0x5a)), "{h:?}");
        // the half rates' 16 kHz
        let h = header(Fields { fscod: 3, code: 2, ..PLAIN }, |w| {
            w.put(1, 0);
            w.put(1, 0);
            w.put(1, 1); // infomdate: no sourcefscod at the half rates
            w.put(5, 0);
            w.put(2, 0); // dsurexmod
            w.put(1, 0);
        });
        assert_eq!((h.sample_rate, h.blocks, h.extension_a), (16_000, 6, Some(0x5a)), "{h:?}");
    }

    /// The same mixing fields each present but empty: dual mono's second
    /// compr, pans and audprodi absent, mixdef 0, and mixdef 3's mixdata
    /// with its groups present and their inner flags off.
    #[test]
    fn mixing_fields_flagged_present_and_empty_end_where_the_spec_says() {
        let h = header(Fields { acmod: 0, code: 0, lfeon: 0, ..PLAIN }, |w| {
            w.put(1, 0); // compre
            w.put(5, 1); // dialnorm2
            w.put(1, 0); // compr2e
            w.put(1, 1); // mixmdate
            w.put(1, 0); // pgmscle
            w.put(1, 0); // pgmscl2e
            w.put(1, 0); // extpgmscle
            w.put(2, 0); // mixdef 0
            w.put(1, 0); // paninfoe
            w.put(1, 0); // paninfo2e
            w.put(1, 0); // frmmixcfginfoe
            w.put(1, 1); // infomdate
            w.put(5, 0);
            w.put(1, 0); // audprodie
            w.put(1, 0); // audprodi2e
            w.put(1, 0); // sourcefscod
            w.put(1, 0); // convsync
        });
        assert_eq!((h.dialnorm, h.extension_a), (24, Some(0x5a)), "{h:?}");
        // mixdata2e and mixdata3e on, every flag inside them off, then the
        // second group's and the last field's flags on
        for (two, three) in [(0u64, 0u64), (1, 1)] {
            let h = header(Fields { lfeon: 0, ..PLAIN }, |w| {
                w.put(1, 0);
                w.put(1, 1); // mixmdate
                w.put(2, 0);
                w.put(6, 0);
                w.put(6, 0);
                w.put(1, 0);
                w.put(1, 0);
                w.put(2, 3); // mixdef 3
                w.put(5, 3); // mixdeflen: five bytes of mixdata
                let mut bits = 0;
                let mut put = |w: &mut Writer, n: u32, v: u64| {
                    w.put(n, v);
                    bits += n;
                };
                put(w, 1, 1); // mixdata2e
                put(w, 5, 0);
                put(w, 7, 0); // seven level flags off
                put(w, 1, two); // a second group
                if two == 1 {
                    put(w, 2, 0);
                }
                put(w, 1, 1); // mixdata3e
                put(w, 5, 0);
                put(w, 1, three);
                if three == 1 {
                    put(w, 7, 0);
                    put(w, 1, 0);
                }
                w.put(40 - bits, 0);
                w.put(1, 0); // frmmixcfginfoe
                w.put(1, 0); // infomdate
            });
            assert_eq!(h.extension_a, Some(0x5a), "{two} {three}: {h:?}");
        }
    }

    /// A dependent substream: its chanmap, and its mixing metadata ending
    /// after the LFE's (the rest is the independent one's).
    #[test]
    fn a_dependent_header_has_its_chanmap() {
        let h = header(Fields { strmtyp: 1, acmod: 3, ..PLAIN }, |w| {
            w.put(1, 0);
            w.put(1, 1); // chanmape
            w.put(16, 0xabcd);
            w.put(1, 1); // mixmdate
            w.put(2, 0);
            w.put(6, 0);
            w.put(1, 1);
            w.put(5, 0);
            w.put(1, 0); // infomdate; no convsync in a dependent
        });
        assert!(h.dependent());
        assert_eq!((h.chanmap, h.extension_a), (Some(0xabcd), Some(0x5a)), "{h:?}");
        let h = header(Fields { strmtyp: 1, ..PLAIN }, |w| {
            w.put(1, 0);
            w.put(1, 0); // no chanmap
            w.put(1, 0);
            w.put(1, 0);
        });
        assert_eq!((h.chanmap, h.extension_a), (None, Some(0x5a)));
    }

    /// Converted from AC-3 (strmtyp 2): blkid and frmsizecod, always there at six blocks.
    #[test]
    fn a_converted_header_skips_its_frmsizecod() {
        let h = header(Fields { strmtyp: 2, code: 2, ..PLAIN }, |w| {
            w.put(1, 0);
            w.put(1, 0);
            w.put(1, 0);
            w.put(1, 1); // blkid
            w.put(6, 63);
        });
        assert_eq!((h.strmtyp, h.extension_a), (2, Some(0x5a)), "{h:?}");
        let h = header(Fields { strmtyp: 2, code: 2, ..PLAIN }, |w| {
            w.put(3, 0);
            w.put(1, 0); // no blkid, no frmsizecod
        });
        assert_eq!(h.extension_a, Some(0x5a));
        let h = header(Fields { strmtyp: 2, code: 3, ..PLAIN }, |w| {
            w.put(3, 0);
            w.put(6, 63); // six blocks: frmsizecod without a blkid
        });
        assert_eq!(h.extension_a, Some(0x5a));
    }

    /// A one-byte addbsi has no extension, a header of an unknown bsid stops
    /// at it, and a truncated or unsynced frame is an error.
    #[test]
    fn short_and_odd_headers() {
        let mut w = Writer::default();
        for (n, v) in [(16, 0x0b77), (2, 0), (3, 0), (11, 31), (2, 0), (2, 3), (3, 7), (1, 1), (5, 16), (5, 24), (3, 0)] {
            w.put(n, v);
        }
        w.put(1, 1); // addbsie
        w.put(6, 0); // addbsil: one byte
        w.put(8, 0xff);
        let mut f = w.bytes;
        f.resize(64, 0);
        let h = Header::parse(&f).unwrap();
        assert_eq!((h.dialnorm, h.extension_a), (24, None), "{h:?}");
        // bsid 20: none of E-AC-3's fields after it
        let mut f = eac3(Fields { bsid: 20, ..PLAIN }, |_| {});
        let h = Header::parse(&f).unwrap();
        assert_eq!((h.bsid, h.dialnorm, h.extension_a), (20, 0, None));
        assert_eq!(Header::frame_bytes(&f), None);
        let mut fr = Framer::default();
        assert!(fr.push(&f).is_none());
        assert_eq!(fr.bad, 1, "an unknown bsid is not a frame");
        f[0] = 0;
        assert!(Header::parse(&f).is_err());
        assert_eq!(Header::frame_bytes(&f), None);
        assert_eq!(Header::frame_bytes(&[0x0b, 0x77, 0]), None);
        let good = eac3(PLAIN, |w| w.put(3, 0));
        assert_eq!(Header::frame_bytes(&good), Some(64));
        assert!(Header::parse(&good[..8]).is_err(), "cut inside the bsi");
        let mut a = ac3(0, 30);
        assert!(Header::parse(&a[..5]).is_err());
        a[1] = 0;
        assert!(Header::parse(&a).is_err(), "AC-3 without its sync");
        let mut bad_rate = ac3(0, 30);
        bad_rate[4] = 3 << 6;
        assert!(Header::parse(&bad_rate).is_err());
        assert_eq!(Header::frame_bytes(&bad_rate), None);
    }

    /// AC-3's 2/0 and 3/0 headers read their mix levels, its 44.1 kHz rate its padding word.
    #[test]
    fn ac3_headers_of_each_mode_find_their_lfe_and_dialnorm() {
        // acmod 2: dsurmod; acmod 1: none; acmod 5 (3/1): cmixlev and surmixlev
        for (acmod, extra) in [(2u64, 2u32), (1, 0), (5, 4), (4, 2), (3, 2)] {
            let mut w = Writer::default();
            w.put(16, 0x0b77);
            w.put(16, 0);
            w.put(2, 1);
            w.put(6, 1); // 32 kb/s at 44.1 kHz, padded: 70 words
            w.put(5, 8);
            w.put(3, 0);
            w.put(3, acmod);
            w.put(extra, 0);
            w.put(1, 1); // lfeon
            w.put(5, 27); // dialnorm
            let mut f = w.bytes;
            f.resize(140, 0);
            let h = Header::parse(&f).unwrap();
            assert_eq!((h.acmod as u64, h.lfeon, h.dialnorm, h.bytes, h.sample_rate), (acmod, true, 27, 140, 44_100), "acmod {acmod}");
        }
    }

    #[test]
    fn each_mode_has_its_channels_in_dolby_order() {
        let want: [&[&str]; 8] = [&["L", "R"], &["C"], &["L", "R"], &["L", "C", "R"], &["L", "R", "Cb"], &["L", "C", "R", "Cb"], &["L", "R", "Ls", "Rs"], &["L", "C", "R", "Ls", "Rs"]];
        for (acmod, w) in want.iter().enumerate() {
            assert_eq!(channels(acmod as u8, false), *w);
            let mut c = vec!["x"; 9];
            channels_into(acmod as u8, true, &mut c);
            assert_eq!(c.last(), Some(&"LFE"));
            assert_eq!(c.len(), w.len() + 1);
        }
    }

    /// A program frame is substream 0 and its dependents; another
    /// independent substream and its dependents are left out; a frame
    /// whose length is not its header's is counted bad.
    #[test]
    fn the_framer_groups_dependents_and_leaves_other_programmes_out() {
        let ind = |sub: u64| eac3(Fields { substreamid: sub, ..PLAIN }, |w| w.put(3, 0));
        let dep = |sub: u64, map: u64| {
            eac3(Fields { strmtyp: 1, substreamid: sub, ..PLAIN }, |w| {
                w.put(1, 0);
                w.put(1, 1);
                w.put(16, map);
                w.put(2, 0);
            })
        };
        let stream = [ind(0), dep(0, 1), dep(1, 2), ind(1), dep(0, 3), ind(0), dep(0, 4)].concat();
        // garbage before, and a frame cut short at the end
        let mut data = vec![0x0b, 0x00, 0x55];
        data.extend(&stream);
        data.extend(&ind(0)[..40]);
        let parts = split(&data);
        assert_eq!(parts.len(), 7);
        let mut fr = Framer::default();
        let mut got: Vec<ProgramFrame> = parts.iter().filter_map(|p| fr.push(p)).collect();
        got.extend(fr.flush());
        assert_eq!(got.len(), 2);
        let maps = |f: &ProgramFrame| f.parts.iter().map(|(h, _)| h.chanmap).collect::<Vec<_>>();
        assert_eq!(maps(&got[0]), [None, Some(1), Some(2)]);
        assert_eq!(maps(&got[1]), [None, Some(4)], "substream 1's dependent left out");
        assert_eq!(got[0].bytes.len(), 192);
        let (h, bytes) = got[0].carrier();
        assert_eq!((h.chanmap, bytes.len()), (Some(2), 64));
        assert_eq!(bytes, &dep(1, 2)[..]);
        assert_eq!(got[1].samples(), 1536);
        // a dependent with nothing to join, and a frame of the wrong length
        let mut fr = Framer::default();
        assert!(fr.push(&dep(0, 1)).is_none());
        assert!(fr.flush().is_none());
        assert!(fr.push(&ind(0)[..63]).is_none());
        assert!(fr.push(&[0x0b, 0x77, 0, 0]).is_none(), "a header cut short");
        assert_eq!(fr.bad, 2);
        // a frame handed back while two spares are kept goes
        let a = ProgramFrame::default();
        fr.recycle(a.clone());
        fr.recycle(a.clone());
        fr.recycle(a);
        assert!(fr.spare.iter().all(Option::is_some));
        fr.reset();
        assert_eq!(fr.bad, 0);
    }

    #[test]
    fn eac3_audblk0_dynrng_parses_aht_code0_vs_code1_and_cpl_restream() {
        // Build minimal 6-block E-AC-3 (acmod=2 stereo, lfeon=false, numblkscod=3) frames with
        // `expstre=0, ahte=1` and check that `dynrng` is read at the exact right bit offset:
        //   - code=0 (AHT candidate) has 1 extra `chahtinu` bit per channel
        //   - code=1 (not AHT candidate) has 0 `chahtinu` bits
        //   - `cplstre` re-sent in a later block rules out `cplahtinu` even when cpl code=0
        let build = |cpl_restream: bool, ch_code: u64, dynrng: u8| -> Vec<u8> {
            eac3(Fields { acmod: 2, lfeon: 0, ..PLAIN }, |w| {
                // rest of bsi after dialnorm: compre=0, mixmdate=0, infomdate=0, addbsie=0
                w.put(1, 0); // compre
                w.put(1, 0); // mixmdate
                w.put(1, 0); // infomdate
                w.put(1, 0); // addbsie
                // audfrm: expstre=0, ahte=1, snroffststr=1 (no frm snroffst),
                // transproce=0, blkswe=0, dithflage=0, bamode=0, frmfgaincode=0, dbaflde=0, skipflde=0, spxattene=0
                w.put(1, 0); // expstre = 0 (5-bit frm expstr)
                w.put(1, 1); // ahte = 1
                w.put(2, 1); // snroffststr = 1
                w.put(8, 0); // transproce..spxattene
                // cplinu: blk 0 = 1, blk 1 = cplstre(cpl_restream) [+ cplinu=1 if restream], blks 2..5 = cplstre(0)
                w.put(1, 1); // cplinu[0] = true
                if cpl_restream {
                    w.put(1, 1); // cplstre[1] = 1 (re-sent -> disqualifies cpl AHT)
                    w.put(1, 1); // cplinu[1] = true
                } else {
                    w.put(1, 0); // cplstre[1] = 0
                }
                w.put(4, 0); // cplstre[2..5] = 0
                // frmcplexpstr (5) = 0, frmchexpstr[0..2] (5 each) = ch_code
                w.put(5, 0);
                w.put(5, ch_code);
                w.put(5, ch_code);
                // convexpstr for strmtyp=0, numblkscod=3: 5 bits per channel
                w.put(5, 0);
                w.put(5, 0);
                // aht flags: cplahtinu only if !cpl_restream; chahtinu per channel only if ch_code == 0
                if !cpl_restream {
                    w.put(1, 0); // cplahtinu
                }
                if ch_code == 0 {
                    w.put(1, 0); // chahtinu[0]
                    w.put(1, 0); // chahtinu[1]
                }
                // blkstrtinfoe = 0
                w.put(1, 0);
                // audblk(0): blkswe=0, dithflage=0 -> dynrnge=1, dynrng
                w.put(1, 1);
                w.put(8, dynrng as u64);
            })
        };

        let h0 = Header::parse(&build(false, 0, 0xA5)).unwrap();
        assert_eq!(h0.dynrng, Some(0xA5), "AHT code=0 with no cpl restream");

        let h1 = Header::parse(&build(false, 1, 0x3C)).unwrap();
        assert_eq!(h1.dynrng, Some(0x3C), "code=1 must not consume chahtinu bits");

        let h2 = Header::parse(&build(true, 0, 0xE7)).unwrap();
        assert_eq!(h2.dynrng, Some(0xE7), "cplstre re-sent in blk 1 must not consume cplahtinu");

        // Verify dynrng_gain_db against ETSI TS 102 366 §7.7.1.1
        assert!((Header::dynrng_gain_db(0x00) - 0.0).abs() < 1e-4);
        assert!((Header::dynrng_gain_db(0x80) - (-24.0)).abs() < 0.1);
        assert!((Header::dynrng_gain_db(0xE0) - (-6.0206)).abs() < 1e-3);

        // Also cover E-AC-3 `expstre=1` + `lfeon=1` + `snroffststr=0` + `transproce=1` + `spxattene=1`
        // + `blkstrtinfoe=1` + `blkswe=1` + `dithflage=1`.
        let rich_eac3 = eac3(Fields { acmod: 2, lfeon: 1, ..PLAIN }, |w| {
            w.put(4, 0); // compre, mixmdate, infomdate, addbsie
            w.put(1, 1); // expstre = 1 (per-block 2-bit)
            w.put(1, 1); // ahte = 1
            w.put(2, 0); // snroffststr = 0 (10-bit frm snroffst)
            w.put(1, 1); // transproce = 1
            w.put(1, 1); // blkswe = 1
            w.put(1, 1); // dithflage = 1
            w.put(4, 0); // bamode, frmfgaincode, dbaflde, skipflde
            w.put(1, 1); // spxattene = 1
            // cplinu: blk 0 = 1, blks 1..5 cplstre = 0 (all true)
            w.put(1, 1);
            w.put(5, 0);
            // per-block expstr: blk 0 = D15(1) for cpl + 2 ch; blks 1..5 = REUSE(0)
            w.put(2, 1); w.put(2, 1); w.put(2, 1);
            for _ in 1..6 { w.put(2, 0); w.put(2, 0); w.put(2, 0); }
            // lfeexpstr: blk 0 = 1, blks 1..5 = 0 (AHT candidate)
            w.put(1, 1); w.put(5, 0);
            // convexpstr for 2 ch (5 bits each)
            w.put(5, 0); w.put(5, 0);
            // aht flags: cplahtinu + 2*chahtinu + lfeahtinu
            w.put(4, 0);
            // snroffststr == 0 -> 10 bits
            w.put(10, 0);
            // transproce: ch0=1 (18 bits), ch1=0
            w.put(1, 1); w.put(18, 0); w.put(1, 0);
            // spxattene: ch0=1 (5 bits), ch1=0
            w.put(1, 1); w.put(5, 0); w.put(1, 0);
            // blkstrtinfoe = 1 -> (6-1)*(4 + ceil(log2(32))) = 5 * 9 = 45 bits (bytes=64 -> frmsiz_words=32 -> 5 bits)
            w.put(1, 1); w.put(45, 0);
            // audblk(0): blksw(2) + dithflag(2) + dynrnge(1)=1 + dynrng(8)=0xB4
            w.put(4, 0);
            w.put(1, 1);
            w.put(8, 0xB4);
        });
        let hr = Header::parse(&rich_eac3).unwrap();
        assert_eq!(hr.dynrng, Some(0xB4), "rich E-AC-3 audfrm + audblk0 dynrng");

        // Also cover legacy AC-3 `parse_ac3_audblk0_dynrng` (acmod=0 dual-mono with optional fields).
        let mut w = Writer::default();
        w.put(16, 0x0b77);
        w.put(16, 0); // crc1
        w.put(2, 0);  // fscod = 48 kHz
        w.put(6, 0);  // frmsizecod = 32 kbps (128 bytes)
        w.put(5, 8);  // bsid = 8 (AC-3)
        w.put(3, 0);  // bsmod
        w.put(3, 0);  // acmod = 0 (dual-mono, 2 ch)
        w.put(1, 0);  // lfeon = 0
        w.put(5, 27); // dialnorm
        w.put(1, 1); w.put(8, 0x10); // compr
        w.put(1, 1); w.put(8, 0);    // langcod
        w.put(1, 1); w.put(7, 0);    // audprodi
        // acmod == 0 second channel fields
        w.put(5, 27);                // dialnorm2
        w.put(1, 1); w.put(8, 0);    // compr2
        w.put(1, 1); w.put(8, 0);    // langcod2
        w.put(1, 1); w.put(7, 0);    // audprodi2
        w.put(2, 0);                 // copyrightb + origbs
        w.put(1, 1); w.put(14, 0);   // timecod1
        w.put(1, 1); w.put(14, 0);   // timecod2
        w.put(1, 1); w.put(6, 0); w.put(8, 0); // addbsi (1 byte)
        // audblk(0): blksw(2) + dithflag(2) + dynrnge(1)=1 + dynrng(8)=0xC2
        w.put(4, 0);
        w.put(1, 1);
        w.put(8, 0xC2);
        w.bytes.resize(128, 0);
        let ac3_frame = w.bytes;
        let ha = Header::parse(&ac3_frame).unwrap();
        assert_eq!(ha.compr, Some(0x10));
        assert_eq!(ha.dynrng, Some(0xC2));
    }
}
