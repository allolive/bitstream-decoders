// SPDX-License-Identifier: LGPL-3.0-or-later
//! MSB-first bit reader over a byte slice, as every E-AC-3, EMDF and JOC field
//! is read. Reading past the end is an error, never a panic: the bits come from
//! a capture and may be anything.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfBits;

pub type Result<T> = std::result::Result<T, OutOfBits>;

#[derive(Clone)]
pub struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    end: usize,
}

impl<'a> Bits<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, end: data.len() * 8 }
    }

    /// Reads from bit `pos` up to bit `end` (exclusive) of `data`.
    pub fn at(data: &'a [u8], pos: usize, end: usize) -> Self {
        Self { data, pos, end: end.min(data.len() * 8) }
    }

    pub fn pos(&self) -> usize {
        self.pos
    }

    pub fn left(&self) -> usize {
        self.end.saturating_sub(self.pos)
    }

    pub fn get(&mut self, n: u32) -> Result<u32> {
        debug_assert!(n <= 32);
        if n as usize > self.left() {
            return Err(OutOfBits);
        }
        let mut v = 0u64;
        for _ in 0..n {
            let b = (self.data[self.pos >> 3] >> (7 - (self.pos & 7))) & 1;
            v = v << 1 | b as u64;
            self.pos += 1;
        }
        Ok(v as u32)
    }

    pub fn bit(&mut self) -> Result<bool> {
        Ok(self.get(1)? == 1)
    }

    pub fn skip(&mut self, n: usize) -> Result<()> {
        if n > self.left() {
            return Err(OutOfBits);
        }
        self.pos += n;
        Ok(())
    }

    /// TS 102 366 H.2.1.2.1: groups of `n` bits, each followed by a read-more flag.
    pub fn variable(&mut self, n: u32) -> Result<u32> {
        let mut v: u64 = 0;
        loop {
            v += self.get(n)? as u64;
            if !self.bit()? {
                break;
            }
            v = (v << n) + (1 << n);
            if v > u32::MAX as u64 {
                return Err(OutOfBits);
            }
        }
        Ok(v as u32)
    }

    /// The same into `out` (its room kept).
    pub fn bytes_into(&mut self, nbytes: usize, out: &mut Vec<u8>) -> Result<()> {
        if nbytes * 8 > self.left() {
            return Err(OutOfBits);
        }
        out.clear();
        if self.pos & 7 == 0 {
            let s = self.pos >> 3;
            self.pos += nbytes * 8;
            out.extend_from_slice(&self.data[s..s + nbytes]);
            return Ok(());
        }
        for _ in 0..nbytes {
            out.push(self.get(8)? as u8);
        }
        Ok(())
    }

    /// `nbytes` bytes from the current bit position, whatever its alignment.
    pub fn bytes(&mut self, nbytes: usize) -> Result<Vec<u8>> {
        if nbytes * 8 > self.left() {
            return Err(OutOfBits);
        }
        if self.pos & 7 == 0 {
            let s = self.pos >> 3;
            self.pos += nbytes * 8;
            return Ok(self.data[s..s + nbytes].to_vec());
        }
        (0..nbytes).map(|_| self.get(8).map(|b| b as u8)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // the literals are grouped by the bytes the reads cross, not by four
    #[allow(clippy::unusual_byte_groupings)]
    #[test]
    fn reads_msb_first_across_bytes() {
        let mut b = Bits::new(&[0b1010_1100, 0b0101_0011]);
        assert_eq!(b.get(3).unwrap(), 0b101);
        assert_eq!(b.get(7).unwrap(), 0b01100_01);
        assert_eq!(b.get(6).unwrap(), 0b010011);
        assert_eq!(b.get(1), Err(OutOfBits));
    }

    #[test]
    fn variable_bits_add_the_group_offset() {
        // one group: 0b10 then stop
        assert_eq!(Bits::new(&[0b1000_0000]).variable(2).unwrap(), 2);
        // two groups: 01,more, 11,stop -> ((1 << 2) + 4) + 3 = 11
        assert_eq!(Bits::new(&[0b0111_1000]).variable(2).unwrap(), 11);
    }

    #[test]
    fn unaligned_bytes() {
        let mut b = Bits::new(&[0x0f, 0xf0, 0x0f]);
        b.skip(4).unwrap();
        assert_eq!(b.bytes(2).unwrap(), vec![0xff, 0x00]);
    }
}
