// Modified 2026-10 to 2026-11 by the bitstream-decoders contributors: see VENDORED.md.

//! Bitstream I/O utilities for audio parsing.
//!
//! Provides bitstream reading, Huffman decoding, CRC validation,
//! and specialized bit manipulation functions for format parsing.
//!
//! The reader works on the slice directly: a read loads the eight bytes its
//! bits start in and shifts them out, and a Huffman code is looked up by its
//! nine-bit window, instead of `bitstream_io::BitReader` over an
//! `io::Cursor` refilling a byte at a time and walking the tree a bit at a
//! time. Values, positions and errors are the same (tests below hold it to
//! that reader).

use std::io;
use std::io::SeekFrom;

use crate::utils::crc::{Crc8, Crc16, crc8, crc16};

/// An unsigned type a read can return.
pub trait UnsignedInteger: Copy {
    const BITS_SIZE: u32;
    fn from_u64(v: u64) -> Self;
}

/// A twos-complement type a read can return.
pub trait SignedInteger: Copy {
    const BITS_SIZE: u32;
    fn from_i64(v: i64) -> Self;
}

macro_rules! integers {
    ($($u:ty, $s:ty);*) => {$(
        impl UnsignedInteger for $u {
            const BITS_SIZE: u32 = <$u>::BITS;
            #[inline(always)]
            fn from_u64(v: u64) -> Self {
                v as $u
            }
        }
        impl SignedInteger for $s {
            const BITS_SIZE: u32 = <$s>::BITS;
            #[inline(always)]
            fn from_i64(v: i64) -> Self {
                v as $s
            }
        }
    )*};
}

integers!(u8, i8; u16, i16; u32, i32; u64, i64);

/// Value every huffman table maps its deepest, nine-bit code to.
pub const HUFFMAN_DEEPEST_CODE: i32 = -7;

/// Bits of the longest Huffman code.
const HUFFMAN_BITS: u32 = 9;

/// A table's codes by their nine-bit window: (value, length).
///
/// The three TrueHD tables share a shape. A first 0 bit leads to two chains:
/// after `00`, k zeros then a 1 is -(k + 1) (k up to 5), and eight zeros end
/// on -7 whatever the ninth bit; after `01` the same chain counts up from
/// `up` (4, 2, 1 for tables 1, 2, 3) and ends on `up + 6`. A first 1 bit
/// leads to `right` more bits read as a value (2, 1, 0).
const fn huffman_table(up: i32, right: u32) -> [(i8, u8); 1 << HUFFMAN_BITS] {
    let mut t = [(0i8, 0u8); 1 << HUFFMAN_BITS];
    let mut w = 0;
    while w < t.len() {
        let code = w as u32;
        t[w] = if code >> 8 == 1 {
            (((code >> (8 - right)) & ((1 << right) - 1)) as i8, (1 + right) as u8)
        } else {
            let up_chain = (code >> 7) & 1 == 1;
            // zeros after the first two bits, up to six, then a 1 or the end
            let rest = code & 0x7f;
            let zeros = if rest == 0 { 7 } else { rest.leading_zeros() - 25 };
            if zeros >= 6 {
                (if up_chain { up + 6 } else { -7 } as i8, HUFFMAN_BITS as u8)
            } else if up_chain {
                ((up + zeros as i32) as i8, (3 + zeros) as u8)
            } else {
                ((-(zeros as i32) - 1) as i8, (3 + zeros) as u8)
            }
        };
        w += 1;
    }
    t
}

static HUFFMAN: [[(i8, u8); 1 << HUFFMAN_BITS]; 3] = [huffman_table(4, 2), huffman_table(2, 1), huffman_table(1, 0)];

fn eof(what: &str, n: u64, at: u64) -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, format!("{what}({n}): out of bounds bits at {at}"))
}

/// A big-endian bit reader over a slice.
#[derive(Debug, Clone)]
pub struct BitstreamIoReader<'a> {
    data: &'a [u8],
    /// Position, bits from the start.
    pos: u64,
    /// Length, bits.
    len: u64,
}

pub type BsIoSliceReader<'a> = BitstreamIoReader<'a>;

impl<'a> BitstreamIoReader<'a> {
    pub fn from_slice(buf: &'a [u8]) -> Self {
        Self {
            data: buf,
            pos: 0,
            len: (buf.len() as u64) << 3,
        }
    }

    /// The 64 bits from byte `at` on, zeros past the end.
    #[inline(always)]
    fn load(&self, at: usize) -> u64 {
        match self.data.get(at..at + 8) {
            Some(b) => u64::from_be_bytes(b.try_into().unwrap()),
            None => {
                let mut b = [0u8; 8];
                let tail = self.data.get(at..).unwrap_or(&[]);
                b[..tail.len()].copy_from_slice(tail);
                u64::from_be_bytes(b)
            }
        }
    }

    /// The bits from the position on (57 at least), not read, left-aligned.
    #[inline(always)]
    fn peek(&self) -> u64 {
        self.load((self.pos >> 3) as usize) << (self.pos & 7)
    }

    /// `n` bits (0 to 64), or None (nothing read) past the end.
    #[inline(always)]
    fn bits(&mut self, n: u32) -> Option<u64> {
        if n == 0 {
            return Some(0);
        }
        if self.pos + n as u64 > self.len {
            return None;
        }
        let v = if n <= 57 {
            self.peek() >> (64 - n)
        } else {
            let hi = self.peek() >> 32;
            self.pos += 32;
            let lo = self.peek() >> (96 - n);
            self.pos -= 32;
            (hi << (n - 32)) | lo
        };
        self.pos += n as u64;
        Some(v)
    }

    #[inline(always)]
    pub fn get(&mut self) -> io::Result<bool> {
        match self.bits(1) {
            Some(b) => Ok(b != 0),
            None => {
                self.pos = self.failed_at();
                Err(io::Error::new(io::ErrorKind::UnexpectedEof, "failed to fill whole buffer"))
            }
        }
    }

    /// Where a read that runs past the end leaves bitstream_io's reader over an `io::Cursor`:
    /// the cursor at the end (`read_exact` failed), less the bits of the byte it was in that
    /// it still holds. Nothing reads on from there (an error ends what was being read); the
    /// position is kept the same for what reports it.
    #[cold]
    fn failed_at(&self) -> u64 {
        if self.pos & 7 == 0 || self.pos >= self.len { self.len } else { self.len - (8 - (self.pos & 7)) }
    }

    /// `failed_at` for a read of `n` bits: one that needs whole bytes beyond the bits it holds
    /// takes those bits before its bytes fail (`read_bits_checked`), so the end.
    #[cold]
    fn failed_read(&self, n: u32) -> u64 {
        let held = (8 - (self.pos & 7)) & 7;
        if self.pos < self.len && n as u64 > held && (n as u64 - held).is_multiple_of(8) { self.len } else { self.failed_at() }
    }

    #[inline(always)]
    pub fn get_n<I: UnsignedInteger>(&mut self, n: u32) -> io::Result<I> {
        if n > I::BITS_SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "excessive bits for type read"));
        }
        match self.bits(n) {
            Some(v) => Ok(I::from_u64(v)),
            None => {
                let at = self.pos;
                self.pos = self.failed_read(n);
                Err(eof("get_n", n as u64, at))
            }
        }
    }

    #[inline(always)]
    pub fn get_s<S: SignedInteger>(&mut self, n: u32) -> io::Result<S> {
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "signed reads need at least 1 bit for sign"));
        }
        if n > S::BITS_SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "excessive bits for type read"));
        }
        match self.bits(n) {
            Some(v) => Ok(S::from_i64(((v << (64 - n)) as i64) >> (64 - n))),
            None => {
                // as bitstream_io reads it: the sign bit, then the rest (which fails)
                let at = self.pos;
                if self.pos < self.len {
                    self.pos += 1;
                    self.pos = self.failed_read(n - 1);
                } else {
                    self.pos = self.failed_at();
                }
                Err(eof("get_s", n as u64, at))
            }
        }
    }

    #[inline(always)]
    pub fn get_huffman(&mut self, huff_type: usize) -> io::Result<i32> {
        let Some(table) = huff_type.checked_sub(1).and_then(|t| HUFFMAN.get(t)) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "get_huffman: unsupported huff_type",
            ));
        };
        let (value, len) = table[(self.peek() >> (64 - HUFFMAN_BITS)) as usize];
        // a code that runs past the end: as read a bit at a time, nothing of it kept
        if self.pos + len as u64 > self.len {
            self.pos = self.len;
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "failed to fill whole buffer"));
        }
        self.pos += len as u64;
        Ok(value as i32)
    }

    #[inline(always)]
    pub fn get_variable_bits_max(&mut self, n: u32, max_num_groups: u32) -> io::Result<u32> {
        let mut value = 0u32;
        let mut num_group = 0;
        let mut b_read_more = true;

        let overflow = || io::Error::new(io::ErrorKind::InvalidData, "variable_bits: past 32 bits");
        while b_read_more && num_group < max_num_groups {
            let read = self.get_n::<u32>(n)?;
            value = value.checked_add(read).ok_or_else(overflow)?;
            b_read_more = self.get()?;
            if b_read_more {
                let next = value.checked_add(1).ok_or_else(overflow)?;
                if next.leading_zeros() < n {
                    return Err(overflow());
                }
                value = next << n;
                num_group += 1;
            }
        }

        Ok(value)
    }

    /// To bit `to` of the slice, as bitstream_io's `seek_bits` over an `io::Cursor` goes:
    /// past the end on a byte (reads fail there), but not into a byte past the end, whose
    /// bits it reads (the position then the end).
    #[inline(always)]
    fn seek_bits(&mut self, to: SeekFrom) -> io::Result<u64> {
        let to = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
        };
        match to {
            Some(p) if p & 7 != 0 && p > self.len => {
                self.pos = self.len;
                Err(io::Error::new(io::ErrorKind::UnexpectedEof, "failed to fill whole buffer"))
            }
            Some(p) => {
                self.pos = p;
                Ok(p)
            }
            None => Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid seek to a negative or overflowing position")),
        }
    }

    #[inline(always)]
    pub fn seek(&mut self, offset: i64) -> io::Result<u64> {
        if (offset < 0 && self.pos as i64 + offset >= 0)
            || (offset >= 0 && self.available()? as i64 >= offset)
        {
            return self.seek_bits(SeekFrom::Current(offset));
        }

        Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!(
                "seek({}): out of bounds bits at {}",
                offset,
                self.pos
            ),
        ))
    }

    #[inline(always)]
    // TODO: byte boundary
    pub fn parity_check_for_last_n_bits(&mut self, len: u64) -> io::Result<u8> {
        let position = self.position()?;

        self.seek(-(len as i64))?;

        let bytes_len = (len >> 3) as usize;

        let mut parity = 0;
        self.for_each_chunk(bytes_len, |buf| parity = buf.iter().fold(parity, |acc, x| acc ^ x))?;

        self.seek_bits(SeekFrom::Start(position))?;

        Ok(parity)
    }

    #[inline(always)]
    pub fn parity_check_nibble_for_last_n_bits(&mut self, len: u64) -> io::Result<u8> {
        let mut parity = self.parity_check_for_last_n_bits(len)?;

        parity ^= parity >> 4;
        parity &= 0xF;

        Ok(parity)
    }

    #[inline(always)]
    pub fn crc8_check(&mut self, crc: &Crc8, start: u64, len: u64) -> io::Result<u8> {
        let position = self.position()?;

        if start + len > self.len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "crc8_check: out of bounds bits",
            ));
        }

        self.seek_bits(SeekFrom::Start(start))?;

        let mut checksum = crc.init;

        let prefix_len = start & 7;
        let suffix_len = (len - prefix_len) & 7;
        let middle_len = (len - prefix_len - suffix_len) as usize;

        if prefix_len != 0 {
            let prefix: u8 = self.get_n(prefix_len as u32)?;
            checksum = crc8(crc.poly, checksum, prefix_len as usize) ^ prefix;
        }

        self.for_each_chunk(middle_len >> 3, |buf| checksum = crc.update(checksum, buf))?;

        if suffix_len != 0 {
            let suffix: u8 = self.get_n(suffix_len as u32)?;
            checksum = crc8(crc.poly, checksum, suffix_len as usize) ^ suffix;
        }

        self.seek_bits(SeekFrom::Start(position))?;

        Ok(checksum)
    }

    #[inline(always)]
    pub fn crc16_check(&mut self, crc: &Crc16, start: u64, len: u64) -> io::Result<u16> {
        let position = self.position()?;

        if start + len > self.len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "crc8_check: out of bounds bits",
            ));
        }

        self.seek_bits(SeekFrom::Start(start))?;

        let mut checksum = crc.init;

        let prefix_len = start & 7;
        let suffix_len = (len - prefix_len) & 7;
        let middle_len = (len - prefix_len - suffix_len) as usize;

        if prefix_len != 0 {
            let prefix: u16 = self.get_n(prefix_len as u32)?;
            checksum = crc16(crc.poly, checksum, prefix_len as usize) ^ prefix;
        }

        self.for_each_chunk(middle_len >> 3, |buf| checksum = crc.update(checksum, buf))?;

        if suffix_len != 0 {
            let suffix: u16 = self.get_n(suffix_len as u32)?;
            checksum = crc16(crc.poly, checksum, suffix_len as usize) ^ suffix;
        }

        self.seek_bits(SeekFrom::Start(position))?;

        Ok(checksum)
    }

    /// Reads `len` bytes, handing them to `f`: the slice itself where they
    /// start on a byte, else a byte at a time.
    fn for_each_chunk(&mut self, len: usize, mut f: impl FnMut(&[u8])) -> io::Result<()> {
        // nothing to read reads, wherever it is
        if len == 0 {
            return Ok(());
        }
        let bits = (len as u64) << 3;
        if self.pos + bits > self.len {
            self.pos = self.failed_at();
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "failed to fill whole buffer"));
        }
        if self.pos & 7 == 0 {
            let at = (self.pos >> 3) as usize;
            f(&self.data[at..at + len]);
            self.pos += bits;
        } else {
            for _ in 0..len {
                let b = self.bits(8).unwrap_or_default() as u8;
                f(&[b]);
            }
        }
        Ok(())
    }

    #[inline(always)]
    pub fn align_16bit(&mut self) -> io::Result<()> {
        // to the next byte, as `BitReader::byte_align` drops the bits it holds
        self.pos = (self.pos + 7) & !7;

        if self.pos & 15 > 0 {
            self.skip_n(8)?;
        }

        Ok(())
    }

    #[inline(always)]
    pub fn available(&mut self) -> io::Result<u64> {
        Ok(self.len - self.pos)
    }

    #[inline(always)]
    pub fn skip_n(&mut self, n: u32) -> io::Result<()> {
        if n > 0 && self.pos + n as u64 > self.len {
            // up to 64 bits bitstream_io read (and failed); more it refused, staying put
            if n <= 64 {
                self.pos = self.failed_read(n);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "skip_n: out of bounds bits",
            ));
        }
        self.pos += n as u64;
        Ok(())
    }

    #[inline(always)]
    pub fn position(&mut self) -> io::Result<u64> {
        Ok(self.pos)
    }
}

impl Default for BsIoSliceReader<'_> {
    fn default() -> Self {
        Self::from_slice(&[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::crc::{CRC_MAJOR_SYNC_INFO_ALG, CRC_SUBSTREAM_ALG, Crc8, Crc16};
    use bitstream_io::{BigEndian, BitRead, BitReader};

    /// `bitstream_io::define_huffman_tree!` without its writing half (whose
    /// code doubles with each level of the tree: past 13 GB to build these).
    macro_rules! define_huffman_tree {
        ($name:ident : $type:ty = $nodes:tt) => {
            #[derive(Copy, Clone, Debug)]
            struct $name;

            impl bitstream_io::huffman::FromBits for $name {
                type Symbol = $type;

                fn from_bits<F, E>(mut next: F) -> Result<Self::Symbol, E>
                where
                    F: FnMut() -> Result<bool, E>,
                {
                    bitstream_io::compile_read_tree_nodes!(next, $nodes)
                }
            }
        };
    }

    // the tables as the crate first wrote them
    define_huffman_tree!(HuffTree1 : i32 = [
            [
                [[[[[[[(-7), (-7)], (-6)], (-5)], (-4)], (-3)], (-2)], (-1)],
                [[[[[[[ 10 ,  10 ],   9 ],   8 ],   7 ],   6 ],   5 ],   4 ]
            ],
            [
                [0, 1], [2, 3]
            ]
        ]
    );

    define_huffman_tree!(HuffTree2 : i32 = [
            [
                [[[[[[[(-7), (-7)], (-6)], (-5)], (-4)], (-3)], (-2)], (-1)],
                [[[[[[[  8 ,   8 ],   7 ],   6 ],   5 ],   4 ],   3 ],   2 ]
            ],
            [0, 1]
        ]
    );

    define_huffman_tree!(HuffTree3 : i32 = [
            [
                [[[[[[[(-7), (-7)], (-6)], (-5)], (-4)], (-3)], (-2)], (-1)],
                [[[[[[[  7 ,   7 ],   6 ],   5 ],   4 ],   3 ],   2 ],   1 ]
            ],
            0
        ]
    );

    type Old<'a> = BitReader<std::io::Cursor<&'a [u8]>, BigEndian>;

    fn old_huffman(r: &mut Old, t: usize) -> io::Result<i32> {
        match t {
            1 => r.read_huffman::<HuffTree1>(),
            2 => r.read_huffman::<HuffTree2>(),
            _ => r.read_huffman::<HuffTree3>(),
        }
    }

    /// Every table's every nine-bit window, at every bit offset and with the
    /// stream ending anywhere in it: the code, its length, or running out,
    /// as the tree read a bit at a time has them.
    #[test]
    fn huffman_tables_read_as_the_trees() {
        for t in 1..=3 {
            for w in 0u32..512 {
                for shift in 0..8 {
                    let v = (w << (23 - 9 - shift)) as u32;
                    let bytes = [(v >> 16) as u8, (v >> 8) as u8, v as u8];
                    for cut in 1..=3 {
                        let data = &bytes[..cut];
                        let mut old = BitReader::endian(std::io::Cursor::new(data), BigEndian);
                        let mut new = BsIoSliceReader::from_slice(data);
                        old.skip(shift).unwrap();
                        new.skip_n(shift).unwrap();
                        let a = old_huffman(&mut old, t);
                        let b = new.get_huffman(t);
                        match (a, b) {
                            (Ok(a), Ok(b)) => {
                                assert_eq!(a, b, "table {t} window {w:09b} shift {shift}");
                                assert_eq!(old.position_in_bits().unwrap(), new.position().unwrap());
                            }
                            (Err(a), Err(b)) => {
                                assert_eq!(a.kind(), b.kind());
                                assert_eq!(old.position_in_bits().unwrap(), new.position().unwrap(), "table {t} window {w:09b} shift {shift} cut {cut}");
                            }
                            (a, b) => panic!("table {t} window {w:09b} shift {shift} cut {cut}: {a:?} against {b:?}"),
                        }
                    }
                }
            }
        }
        assert!(BsIoSliceReader::from_slice(&[0]).get_huffman(0).is_err());
        assert!(BsIoSliceReader::from_slice(&[0]).get_huffman(4).is_err());
    }

    /// Reads of every width, signed and not, skips, seeks and Huffman codes
    /// in a random order over random data: the same values, positions and
    /// failures as `bitstream_io::BitReader` over a cursor.
    #[test]
    fn reads_match_bitstream_io() {
        let mut s = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for round in 0..20000 {
            let data: Vec<u8> = (0..rnd() % 40).map(|_| rnd() as u8).collect();
            let mut old = BitReader::endian(std::io::Cursor::new(data.as_slice()), BigEndian);
            let mut new = BsIoSliceReader::from_slice(&data);
            for step in 0..40 {
                let n = (rnd() % 66) as u32;
                let what = rnd() % 9;
                let ctx = format!("round {round} step {step}: op {what} n {n} at {}", new.position().unwrap());
                let (a, b): (io::Result<i128>, io::Result<i128>) = match what {
                    0 => (old.read_unsigned_var::<u64>(n).map(i128::from), new.get_n::<u64>(n).map(i128::from)),
                    1 => (old.read_unsigned_var::<u8>(n).map(i128::from), new.get_n::<u8>(n).map(i128::from)),
                    2 => (old.read_signed_var::<i32>(n).map(i128::from), new.get_s::<i32>(n).map(i128::from)),
                    3 => (old.read_signed_var::<i64>(n).map(i128::from), new.get_s::<i64>(n).map(i128::from)),
                    4 => (old.read_bit().map(i128::from), new.get().map(i128::from)),
                    5 => {
                        let t = 1 + (n as usize % 3);
                        (old_huffman(&mut old, t).map(i128::from), new.get_huffman(t).map(i128::from))
                    }
                    6 => {
                        // as the reader skipped before: up to 64 bits through `skip`, beyond them
                        // only within what is left
                        let n = n * (1 + (rnd() % 3) as u32);
                        let len = data.len() as u64 * 8;
                        let o = if n <= 64 {
                            old.skip(n)
                        } else {
                            let at = old.position_in_bits().unwrap();
                            if n as u64 > len.saturating_sub(at) { Err(io::Error::new(io::ErrorKind::UnexpectedEof, "skip_n")) } else { old.skip(n) }
                        };
                        (o.map(|_| 0), new.skip_n(n).map(|_| 0))
                    }
                    7 => {
                        // bytes as the checks read them (`for_each_chunk`)
                        let k = (n / 4) as usize;
                        let mut buf = vec![0u8; k];
                        let o = old.read_bytes(&mut buf).map(|_| buf.iter().fold(0i128, |h, b| h * 31 + *b as i128));
                        let mut h = 0i128;
                        let nw = new.for_each_chunk(k, |b| h = b.iter().fold(h, |h, b| h * 31 + *b as i128)).map(|_| h);
                        (o, nw)
                    }
                    _ => {
                        // anywhere, past the end too (an `io::Cursor` takes that; reads fail there)
                        let to = rnd() % (data.len() as u64 * 8 + 24);
                        (old.seek_bits(SeekFrom::Start(to)).map(i128::from), new.seek_bits(SeekFrom::Start(to)).map(i128::from))
                    }
                };
                match (a, b) {
                    (Ok(a), Ok(b)) => {
                        assert_eq!(a, b, "{ctx}");
                        assert_eq!(old.position_in_bits().unwrap(), new.position().unwrap(), "{ctx}");
                    }
                    (Err(a), Err(b)) => {
                        assert_eq!(a.kind(), b.kind(), "{ctx}");
                        // a failed read leaves the position where bitstream_io's did
                        let at = new.position().unwrap();
                        assert_eq!(old.position_in_bits().unwrap(), at, "{ctx}: {a}");
                        // (bitstream_io's bytes read off a byte keep the first byte's bits after a
                        // failure, not those at its position: both go on from that position)
                        old.seek_bits(SeekFrom::Start(at)).unwrap();
                    }
                    (a, b) => panic!("{ctx}: {a:?} against {b:?}"),
                }
            }
        }
    }

    /// Checks at every start and length, aligned or not, as the checks
    /// read through `bitstream_io` gave them.
    #[test]
    fn checks_match_bitstream_io() {
        let data: Vec<u8> = (0..40u32).map(|i| (i * 7919 % 251) as u8).collect();
        let (crc8c, crc16c) = (Crc8::new(&CRC_SUBSTREAM_ALG), Crc16::new(&CRC_MAJOR_SYNC_INFO_ALG));
        let old_bytes = |r: &mut Old, len: usize| {
            let mut buf = vec![0u8; len];
            r.read_bytes(&mut buf).map(|_| buf)
        };
        let bits = data.len() as u64 * 8;
        for start in 0..bits {
            for len in [1u64, 7, 8, 9, 15, 16, 17, 31, 64, 100, 200].into_iter().filter(|l| start + l <= bits) {
                // as crc8_check read them through bitstream_io
                let mut old = BitReader::endian(std::io::Cursor::new(data.as_slice()), BigEndian);
                old.seek_bits(SeekFrom::Start(start)).unwrap();
                let prefix = start & 7;
                let suffix = (len.wrapping_sub(prefix)) & 7;
                if len < prefix {
                    continue;
                }
                let middle = (len - prefix - suffix) as usize >> 3;
                let mut c8 = crc8c.init;
                let mut c16 = crc16c.init;
                if prefix != 0 {
                    let p: u16 = old.read_var(prefix as u32).unwrap();
                    c8 = crc8(crc8c.poly, c8, prefix as usize) ^ p as u8;
                    c16 = crc16(crc16c.poly, c16, prefix as usize) ^ p;
                }
                let mid = old_bytes(&mut old, middle).unwrap();
                c8 = crc8c.update(c8, &mid);
                c16 = crc16c.update(c16, &mid);
                if suffix != 0 {
                    let p: u16 = old.read_var(suffix as u32).unwrap();
                    c8 = crc8(crc8c.poly, c8, suffix as usize) ^ p as u8;
                    c16 = crc16(crc16c.poly, c16, suffix as usize) ^ p;
                }
                let mut new = BsIoSliceReader::from_slice(&data);
                new.skip_n(3).unwrap();
                assert_eq!(new.crc8_check(&crc8c, start, len).unwrap(), c8, "crc8 {start} {len}");
                assert_eq!(new.crc16_check(&crc16c, start, len).unwrap(), c16, "crc16 {start} {len}");
                assert_eq!(new.position().unwrap(), 3);
                // parity over the last `len` bits before `start + len`
                let mut old = BitReader::endian(std::io::Cursor::new(data.as_slice()), BigEndian);
                old.seek_bits(SeekFrom::Start(start)).unwrap();
                let want = old_bytes(&mut old, (len >> 3) as usize).unwrap().iter().fold(0, |a, x| a ^ x);
                let mut new = BsIoSliceReader::from_slice(&data);
                new.skip_n((start + len) as u32).unwrap();
                assert_eq!(new.parity_check_for_last_n_bits(len).unwrap(), want, "parity {start} {len}");
                assert_eq!(new.position().unwrap(), start + len);
            }
        }
        let mut new = BsIoSliceReader::from_slice(&data);
        assert!(new.crc8_check(&crc8c, bits - 8, 9).is_err());
        assert!(new.parity_check_for_last_n_bits(8).is_err());
    }

    /// To the next 16 bits: a byte up, and another where that is odd.
    #[test]
    fn align_16bit_goes_to_the_next_word() {
        let data = [0u8; 8];
        for (from, to) in [(0, 0), (1, 16), (8, 16), (9, 16), (16, 16), (17, 32), (24, 32)] {
            let mut r = BsIoSliceReader::from_slice(&data);
            r.skip_n(from).unwrap();
            r.align_16bit().unwrap();
            assert_eq!(r.position().unwrap(), to, "from {from}");
        }
    }

    /// variable_bits whose groups add up past 32 bits (all ones: 2-bit groups
    /// sixteen times, 3-bit ten times, as EMDF's evo_version, groupid and
    /// key_id allow) is an error, not an overflow.
    #[test]
    fn variable_bits_past_32_bits_are_an_error() {
        let ones = [0xffu8; 16];
        for (n, groups) in [(2, 16), (3, 10)] {
            let mut reader = BsIoSliceReader::from_slice(&ones);
            let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reader.get_variable_bits_max(n, groups).map_err(|e| e.kind())));
            assert!(matches!(read, Ok(Err(_))), "{n} bits x {groups}: {read:?}");
        }
        // what fits still reads: 2 + 1 at 2 bits
        let mut reader = BsIoSliceReader::from_slice(&[0b1011_0000]);
        assert_eq!(reader.get_variable_bits_max(2, 16).unwrap(), ((2 + 1) << 2) + 2);
    }

    /// Checks over more than a stack buffer of bytes are read a buffer at a time, with
    /// the same result as over the whole span at once.
    #[test]
    fn checks_over_long_spans_match_the_whole_span() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7919 % 251) as u8).collect();
        let (crc8, crc16) = (
            Crc8::new(&CRC_SUBSTREAM_ALG),
            Crc16::new(&CRC_MAJOR_SYNC_INFO_ALG),
        );
        let mut reader = BsIoSliceReader::from_slice(&data);

        let start = 3 * 8;
        for len in [0, 255, 256, 257, 600, 900] {
            let bits = len as u64 * 8;
            let span = &data[3..3 + len];
            assert_eq!(
                reader.crc8_check(&crc8, start, bits).unwrap(),
                crc8.update(crc8.init, span),
                "crc8 over {len}"
            );
            assert_eq!(
                reader.crc16_check(&crc16, start, bits).unwrap(),
                crc16.update(crc16.init, span),
                "crc16 over {len}"
            );
        }

        reader.skip_n(900 * 8).unwrap();
        assert_eq!(
            reader.parity_check_for_last_n_bits(600 * 8).unwrap(),
            data[300..900].iter().fold(0, |a, x| a ^ x)
        );
    }
}
