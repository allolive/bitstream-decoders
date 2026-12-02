// SPDX-License-Identifier: LGPL-3.0-or-later
//! EMDF containers (TS 102 366 Annex H) inside an E-AC-3 syncframe. The
//! container may sit in any audio block's skip field or in the auxdata, at
//! any bit, so it is found by its sync word and kept only if the whole
//! container parses and ends where its length says: the payloads are then the
//! object metadata (id 11) and the JOC side information (id 14) of
//! TS 103 420 8.2.

use super::bits::{Bits, OutOfBits, Result};

pub const SYNC: u32 = 0x5838;
pub const OAMD: u32 = 11;
pub const JOC: u32 = 14;

#[derive(Debug, Clone, PartialEq)]
pub struct Payload {
    pub id: u32,
    /// `smploffst`: where in the frame (in samples) the payload starts to apply.
    pub sample_offset: Option<u32>,
    pub bytes: Vec<u8>,
}

/// The payloads of every valid container in `frame`, in order: a frame may
/// carry its object metadata and its JOC side information in two.
pub fn find(frame: &[u8]) -> Option<Vec<Payload>> {
    let mut p = Payloads::default();
    find_into(frame, &mut p).then(|| p.iter().cloned().collect())
}

/// The payloads of one frame, kept from frame to frame: once their room has
/// grown to a stream's, reading another frame's allocates nothing.
#[derive(Default)]
pub struct Payloads {
    list: Vec<Payload>,
    n: usize,
}

impl Payloads {
    pub fn iter(&self) -> impl Iterator<Item = &Payload> {
        self.list[..self.n].iter()
    }

    /// The next payload's place, its bytes' room kept.
    fn next(&mut self) -> &mut Payload {
        if self.n == self.list.len() {
            self.list.push(Payload { id: 0, sample_offset: None, bytes: Vec::new() });
        }
        self.n += 1;
        &mut self.list[self.n - 1]
    }
}

/// The bytes a sync word ending at bit `k` (0 to 7) of a byte has wholly in
/// the byte before it: `SYNC >> (k + 1)`'s low eight bits.
const MIDDLE: [bool; 256] = {
    let mut t = [false; 256];
    let mut k = 0;
    while k < 8 {
        t[((SYNC >> (k + 1)) & 0xff) as usize] = true;
        k += 1;
    }
    t
};

/// `find` into `out`; false when the frame holds no container. Each
/// candidate is checked through to its end before anything is copied, so a
/// frame full of false sync words costs their reading, no copies.
pub fn find_into(frame: &[u8], out: &mut Payloads) -> bool {
    out.n = 0;
    let mut any = false;
    // the next container cannot begin before this one ends
    let mut free = 0;
    // a byte at a time, its eight bit positions after: the 16 bits ending at
    // bit `pos` of the frame are `acc >> (7 - k)` (pos = 8 i + k)
    let mut acc: u32 = 0;
    for (i, &byte) in frame.iter().enumerate() {
        acc = acc << 8 | byte as u32;
        // the byte before lies wholly inside every such window: one it
        // cannot be leaves this byte's eight positions out
        if !MIDDLE[(acc >> 8) as usize & 0xff] {
            continue;
        }
        for k in 0..8 {
            let pos = 8 * i + k;
            // skip the syncframe's own sync and bsi start; no container can begin there
            if pos < 15 + 16 || pos < free || (acc >> (7 - k)) & 0xffff != SYNC {
                continue;
            }
            let start = pos + 1;
            if let Ok(end) = container(frame, start, None) {
                // read again, the same bits: it cannot fail now
                let _ = container(frame, start, Some(out));
                any = true;
                free = end + 15;
            }
        }
    }
    any
}

/// The bit after the container at `at`, its payloads into `out` if given
/// (none are when it does not read to its end).
fn container(frame: &[u8], at: usize, mut out: Option<&mut Payloads>) -> Result<usize> {
    let mut b = Bits::at(frame, at, frame.len() * 8);
    let length = b.get(16)? as usize;
    if length == 0 || length * 8 > b.left() {
        return Err(OutOfBits);
    }
    let end = b.pos() + length * 8;
    let mut b = Bits::at(frame, b.pos(), end);
    let mut version = b.get(2)?;
    if version == 3 {
        version += b.variable(2)?;
    }
    if version != 0 {
        return Err(OutOfBits);
    }
    if b.get(3)? == 7 {
        b.variable(3)?;
    }
    let mut payloads = 0;
    loop {
        let mut id = b.get(5)?;
        if id == 0 {
            break;
        }
        if id == 0x1f {
            id += b.variable(5)?;
        }
        let sample_offset = config(&mut b)?;
        let size = b.variable(8)? as usize;
        match out.as_deref_mut() {
            Some(o) => {
                let p = o.next();
                (p.id, p.sample_offset) = (id, sample_offset);
                b.bytes_into(size, &mut p.bytes)?;
            }
            None => b.skip(size * 8)?,
        }
        payloads += 1;
    }
    // emdf_protection: primary 8/32/128 bits (0 is reserved), secondary 0/8/32/128
    let primary = b.get(2)?;
    let secondary = b.get(2)?;
    if primary == 0 {
        return Err(OutOfBits);
    }
    let len = |c: u32| [0, 8, 32, 128][c as usize];
    b.skip(len(primary) + len(secondary))?;
    // whatever is left is the zero fill to a whole byte
    if b.left() >= 8 || payloads == 0 {
        return Err(OutOfBits);
    }
    Ok(end)
}

fn config(b: &mut Bits) -> Result<Option<u32>> {
    let smploffste = b.bit()?;
    let mut offset = None;
    if smploffste {
        offset = Some(b.get(11)?);
        b.skip(1)?;
    }
    if b.bit()? {
        b.variable(11)?; // duration
    }
    if b.bit()? {
        b.variable(2)?; // groupid
    }
    if b.bit()? {
        b.skip(8)?; // codecdata
    }
    if !b.bit()? {
        // discard_unknown_payload == 0
        let mut aligned = false;
        if !smploffste {
            aligned = b.bit()?;
            if aligned {
                b.skip(2)?;
            }
        }
        if smploffste || aligned {
            b.skip(7)?; // priority, proc_allowed
        }
    }
    Ok(offset)
}

#[cfg(any(test, feature = "test-support"))]
#[allow(dead_code, unused_imports)]
pub mod tests {
    use super::*;

    /// MSB-first bit writer for building test containers.
    #[derive(Default)]
    pub struct Writer {
        pub bytes: Vec<u8>,
        pub bits: usize,
    }

    impl Writer {
        pub fn put(&mut self, n: u32, v: u64) {
            for i in (0..n).rev() {
                if self.bits.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                let bit = (v >> i) & 1;
                *self.bytes.last_mut().unwrap() |= (bit as u8) << (7 - self.bits % 8);
                self.bits += 1;
            }
        }
    }

    /// A container holding `payloads` (id, bytes), frame aligned, 8 protection bits.
    pub fn container_bits(w: &mut Writer, payloads: &[(u32, &[u8])]) {
        let at: Vec<(u32, &[u8], Option<u32>)> = payloads.iter().map(|(id, b)| (*id, *b, None)).collect();
        container_bits_at(w, &at);
    }

    /// The same, each payload with its `smploffst` if given.
    pub fn container_bits_at(w: &mut Writer, payloads: &[(u32, &[u8], Option<u32>)]) {
        let mut body = Writer::default();
        body.put(2, 0);
        body.put(3, 0);
        for (id, bytes, offset) in payloads {
            body.put(5, *id as u64);
            match offset {
                // smploffste 1, smploffst, a reserved bit
                Some(o) => {
                    body.put(1, 1);
                    body.put(11, *o as u64);
                    body.put(1, 0);
                }
                None => body.put(1, 0),
            }
            // duratione 0, groupide 1 (groupid 1), codecdatae 0, discard 0,
            // and payload_frame_aligned 0 without a sample offset
            body.put(2, 0b01);
            body.put(3, 0b010);
            body.put(1, 0);
            body.put(1, 0);
            if offset.is_none() {
                body.put(1, 0);
            } else {
                // priority, proc_allowed
                body.put(7, 0);
            }
            assert!(bytes.len() < 256);
            body.put(8, bytes.len() as u64);
            body.put(1, 0);
            for &x in *bytes {
                body.put(8, x as u64);
            }
        }
        body.put(5, 0);
        body.put(2, 1);
        body.put(2, 0);
        body.put(8, 0xa5);
        w.put(16, SYNC as u64);
        w.put(16, body.bytes.len() as u64);
        for &x in &body.bytes {
            w.put(8, x as u64);
        }
    }

    #[test]
    fn finds_a_container_at_any_bit() {
        for shift in [37usize, 40, 101] {
            let mut w = Writer::default();
            w.put(16, 0x0b77);
            for _ in 16..shift {
                w.put(1, 0);
            }
            container_bits(&mut w, &[(OAMD, &[1, 2, 3]), (JOC, &[9; 40])]);
            w.put(32, 0);
            let p = find(&w.bytes).expect("container");
            assert_eq!(p.len(), 2);
            assert_eq!((p[0].id, &p[0].bytes[..]), (OAMD, &[1u8, 2, 3][..]));
            assert_eq!((p[1].id, p[1].bytes.len()), (JOC, 40));
        }
    }

    #[test]
    fn a_stray_sync_word_is_not_a_container() {
        let mut w = Writer::default();
        w.put(16, 0x0b77);
        w.put(16, 0);
        w.put(16, SYNC as u64);
        w.put(16, 3);
        w.put(24, 0xffffff);
        container_bits(&mut w, &[(JOC, &[7; 5])]);
        let p = find(&w.bytes).unwrap();
        assert_eq!(p[0].bytes, vec![7; 5]);
    }

    /// A hostile frame (valid CRC, so it reaches here) with a sync word every
    /// 16 bits, each the start of a container that reads to its last field
    /// and fails there: every candidate is checked, none copied, nothing
    /// allocated (it was a payload copy of up to the frame's length per sync).
    #[test]
    fn a_frame_of_false_containers_copies_nothing() {
        const LEN: usize = 4000;
        let mut w = Writer::default();
        w.put(16, 0x0b77);
        w.put(16, 0);
        while w.bytes.len() + 16 <= LEN {
            // sync, a length to the frame's end, version 0, key 0, payload 1
            // without config, 128 bytes of it (the next candidates): read,
            // then the rest fails somewhere before the protection
            let start = w.bytes.len();
            w.put(16, SYNC as u64);
            w.put(16, (LEN - start - 4) as u64);
            w.put(10, 1);
            w.put(5, 0b00001);
            w.put(8, 128);
            w.put(1, 0);
            while w.bytes.len() < start + 16 {
                w.put(8, 0);
            }
        }
        w.bytes.resize(LEN, 0);
        let mut found = Payloads::default();
        find_into(&w.bytes, &mut found);
        let n = crate::alloc_count::count(|| {
            for _ in 0..3 {
                assert!(!find_into(&w.bytes, &mut found));
            }
        });
        assert_eq!(n, 0);
        // and one that holds a container still finds it, into the same room
        let mut v = Writer::default();
        v.put(16, 0x0b77);
        v.put(24, 0);
        container_bits(&mut v, &[(JOC, &[9; 12])]);
        v.put(32, 0);
        assert!(find_into(&v.bytes, &mut found));
        assert_eq!(found.iter().map(|p| (p.id, p.bytes.len())).collect::<Vec<_>>(), [(JOC, 12)]);
        let n = crate::alloc_count::count(|| assert!(find_into(&v.bytes, &mut found)));
        assert_eq!(n, 0);
    }

    /// The scan as it was, bit by bit through `Bits`: what `find_into` must find.
    fn find_bitwise(frame: &[u8], out: &mut Payloads) -> bool {
        out.n = 0;
        let total = frame.len() * 8;
        let mut b = Bits::new(frame);
        let mut window: u32 = 0;
        let (mut any, mut free) = (false, 0);
        for pos in 0..total {
            let Ok(bit) = b.get(1) else { break };
            window = (window << 1 | bit) & 0xffff;
            if pos < 15 + 16 || pos < free || window != SYNC {
                continue;
            }
            if let Ok(end) = container(frame, pos + 1, None) {
                let _ = container(frame, pos + 1, Some(out));
                any = true;
                free = end + 15;
            }
        }
        any
    }

    /// Containers at every bit, overlapping, cut short, sync words alone and
    /// in runs, random bytes: the byte-wise scan finds what the bit-wise one
    /// did, payload for payload.
    #[test]
    fn the_scan_finds_what_a_bitwise_scan_finds() {
        let mut s = 0x9e3779b9u32;
        let mut rnd = || {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            s
        };
        let (mut a, mut b) = (Payloads::default(), Payloads::default());
        let mut found = 0;
        for round in 0..4000 {
            let mut w = Writer::default();
            w.put(16, 0x0b77);
            for _ in 0..1 + rnd() % 4 {
                match rnd() % 4 {
                    0 => {
                        let n = rnd() % 48;
                        for _ in 0..n {
                            w.put(1, (rnd() & 1) as u64);
                        }
                        let k = (rnd() % 30) as u8;
                        container_bits(&mut w, &[(OAMD, &[k; 5][..]), (JOC, &vec![k ^ 0x5a; k as usize][..])]);
                    }
                    1 => w.put(16, SYNC as u64),
                    2 => {
                        for _ in 0..rnd() % 40 {
                            w.put(8, (rnd() & 0xff) as u64);
                        }
                    }
                    _ => w.put((rnd() % 13) + 1, 0),
                }
            }
            let mut bytes = w.bytes;
            // cut, and a bit flipped
            if round % 3 == 0 && bytes.len() > 4 {
                let n = bytes.len();
                bytes.truncate(n - (rnd() as usize % (n / 2)));
            }
            if round % 5 == 0 && !bytes.is_empty() {
                let i = rnd() as usize % bytes.len();
                bytes[i] ^= 1 << (rnd() % 8);
            }
            let (x, y) = (find_into(&bytes, &mut a), find_bitwise(&bytes, &mut b));
            assert_eq!(x, y, "round {round}");
            assert_eq!(a.iter().collect::<Vec<_>>(), b.iter().collect::<Vec<_>>(), "round {round}");
            found += a.iter().count();
        }
        assert!(found > 1000, "{found} payloads found");
    }

    /// The object metadata and the JOC side information may come in two containers.
    #[test]
    fn every_container_of_a_frame_counts() {
        let mut w = Writer::default();
        w.put(16, 0x0b77);
        w.put(24, 0);
        container_bits(&mut w, &[(OAMD, &[1, 2, 3])]);
        w.put(13, 0);
        container_bits(&mut w, &[(JOC, &[9; 12])]);
        w.put(32, 0);
        let p = find(&w.bytes).expect("containers");
        assert_eq!(p.iter().map(|p| p.id).collect::<Vec<_>>(), [OAMD, JOC]);
    }
}
