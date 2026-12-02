// Modified 2026-10 by the bitstream-decoders contributors: see VENDORED.md.

//! Evolution Frame structures
//!
//! This module contains structures for handling Evolution frames,
//! which provide metadata and protection features.

use anyhow::{Result, bail};

use crate::utils::bitstream_io::BsIoSliceReader;

/// Configuration for Evolution payload data
#[derive(Debug, Default)]
pub struct EvoPayloadConfig {
    /// actually variable_bits(11)
    pub smploffst: Option<u32>,
    pub duration: Option<u32>,
    pub groupid: Option<u32>,
    pub codedcdata: Option<u8>,
    pub create_duplicate: Option<bool>,
    pub remove_duplicate: Option<bool>,
    pub priority: Option<u8>,
    pub proc_allowed: Option<u8>,
}

impl EvoPayloadConfig {
    pub fn read(reader: &mut BsIoSliceReader) -> Result<Self> {
        let mut config = Self::default();

        if reader.get()? {
            config.smploffst = Some(reader.get_variable_bits_max(11, 2)?);
        }

        if reader.get()? {
            config.duration = Some(reader.get_variable_bits_max(11, 2)?);
        }

        if reader.get()? {
            config.groupid = Some(reader.get_variable_bits_max(2, 16)?);
        }

        if reader.get()? {
            config.codedcdata = Some(reader.get_n(8)?);
        }

        // discard_unknown_payload
        if !reader.get()? {
            let payload_frame_aligned = if config.smploffst.is_none() {
                reader.get()?
            } else {
                false
            };

            if payload_frame_aligned {
                config.create_duplicate = Some(reader.get()?);
                config.remove_duplicate = Some(reader.get()?);
            }

            if config.smploffst.is_some() || payload_frame_aligned {
                config.priority = Some(reader.get_n(5)?);
                config.proc_allowed = Some(reader.get_n(2)?);
            }
        }

        Ok(config)
    }
    pub fn payload_frame_aligned(&self) -> Option<bool> {
        if self.create_duplicate.is_none() && self.remove_duplicate.is_none() {
            return None;
        }

        Some(self.create_duplicate.is_some() || self.remove_duplicate.is_some())
    }

    pub fn discard_unknown_payload(&self) -> bool {
        self.payload_frame_aligned().is_none()
            && self.priority.is_none()
            && self.proc_allowed.is_none()
    }
}

/// Evolution frame payload container
#[derive(Debug, Default)]
pub struct EvoPayload {
    pub evo_payload_id: u32,
    pub evo_payload_config: EvoPayloadConfig,
    pub evo_payload_byte: Vec<u8>,
}

impl EvoPayload {
    pub fn read(reader: &mut BsIoSliceReader) -> Result<Self> {
        let mut evo_payload = Self {
            evo_payload_id: reader.get_n(5)?,
            ..Default::default()
        };

        if evo_payload.evo_payload_id == 0 {
            return Ok(evo_payload);
        }

        if evo_payload.evo_payload_id == 0x1F {
            evo_payload.evo_payload_id += reader.get_variable_bits_max(5, 4)?;
        }

        evo_payload.evo_payload_config = EvoPayloadConfig::read(reader)?;

        // evo_payload_size, never more than the reader has
        let size = reader.get_variable_bits_max(8, 4)? as u64;
        if size > reader.available()? >> 3 {
            bail!("evo_payload_size {size} exceeds the {} bytes left", reader.available()? >> 3);
        }
        evo_payload.evo_payload_byte.reserve_exact(size as usize);
        for _ in 0..size {
            evo_payload.evo_payload_byte.push(reader.get_n(8)?);
        }
        Ok(evo_payload)
    }
}

/// Evolution frame protection and integrity data
///
/// `protection_length_*` selects a truncation width from [`EvoProtection::SIZE`]; the bytes are
/// the leading bytes of an HMAC-SHA-256 digest. `0` means the word is absent.
///
/// The primary digest covers the access unit up to the `extra_data` header, then this frame with
/// the protection words zeroed. The caller supplies the key; see
/// [`ExtraData::verify_evo_protection`](crate::structs::extra_data::ExtraData::verify_evo_protection).
/// The secondary word is absent from every stream observed so far.
#[derive(Debug, Default)]
pub struct EvoProtection {
    pub protection_length_primary: u8,
    pub protection_length_secondary: u8,
    pub protection_bits_primary: [u8; 16],
    pub protection_bits_secondary: [u8; 16],
}

/// Outcome of checking an Evolution frame's primary protection word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvoProtectionStatus {
    /// No Evolution frame, no primary protection word, or an access unit too short to check.
    Absent,
    Match,
    Mismatch {
        expected: [u8; 16],
        actual: [u8; 16],
        length: usize,
    },
}

impl EvoProtectionStatus {
    /// The digest bytes the key produced, truncated to the width the frame selected.
    pub fn expected(&self) -> Option<&[u8]> {
        match self {
            Self::Mismatch {
                expected, length, ..
            } => Some(&expected[..*length]),
            _ => None,
        }
    }

    /// The digest bytes the frame carried, truncated to the width the frame selected.
    pub fn actual(&self) -> Option<&[u8]> {
        match self {
            Self::Mismatch { actual, length, .. } => Some(&actual[..*length]),
            _ => None,
        }
    }
}

impl EvoProtection {
    pub const SIZE: [usize; 4] = [0, 1, 4, 16];

    pub fn read(reader: &mut BsIoSliceReader) -> Result<Self> {
        let mut evo_protection = Self {
            protection_length_primary: reader.get_n(2)?,
            protection_length_secondary: reader.get_n(2)?,
            ..Default::default()
        };

        for i in 0..Self::SIZE[evo_protection.protection_length_primary as usize] {
            evo_protection.protection_bits_primary[i] = reader.get_n(8)?;
        }

        for i in 0..Self::SIZE[evo_protection.protection_length_secondary as usize] {
            evo_protection.protection_bits_secondary[i] = reader.get_n(8)?;
        }

        Ok(evo_protection)
    }
}

/// Complete Evolution frame structure (EMDF without sync)
#[derive(Debug, Default)]
pub struct EvoFrame {
    pub evo_version: u32,
    pub key_id: u32,
    pub evo_payloads: Vec<EvoPayload>,
    pub evo_protection: EvoProtection,

    /// Bit offset of `protection_bits_primary` within this frame.
    pub protection_offset: usize,
}

impl EvoFrame {
    pub fn read(reader: &mut BsIoSliceReader) -> Result<Self> {
        let frame_start = reader.position()?;
        let mut evo_frame = EvoFrame {
            evo_version: reader.get_n(2)?,
            ..Default::default()
        };
        if evo_frame.evo_version == 3 {
            let Some(v) = evo_frame.evo_version.checked_add(reader.get_variable_bits_max(2, 16)?) else {
                bail!("evo_version past 32 bits");
            };
            evo_frame.evo_version = v;
        }

        evo_frame.key_id = reader.get_n(3)?;
        if evo_frame.key_id == 7 {
            let Some(k) = evo_frame.key_id.checked_add(reader.get_variable_bits_max(3, 10)?) else {
                bail!("key_id past 32 bits");
            };
            evo_frame.key_id = k;
        }

        loop {
            let evo_payload = EvoPayload::read(reader)?;
            if evo_payload.evo_payload_id == 0 {
                break;
            }

            evo_frame.evo_payloads.push(evo_payload);
        }

        // 4 bits of lengths precede the primary word
        evo_frame.protection_offset = (reader.position()? - frame_start) as usize + 4;
        evo_frame.evo_protection = EvoProtection::read(reader)?;

        Ok(evo_frame)
    }
}

#[cfg(test)]
mod tests {
    use super::EvoFrame;
    use crate::utils::bitstream_io::BsIoSliceReader;

    fn push(bits: &mut Vec<bool>, n: usize, value: u32) {
        bits.extend((0..n).rev().map(|i| (value >> i) & 1 == 1));
    }

    /// A payload that does not read fails the frame: what is read after it (the
    /// protection, here) would be read from wherever the payload stopped.
    #[test]
    fn a_payload_that_does_not_read_fails_the_frame() {
        let mut bits = Vec::new();
        push(&mut bits, 2, 0); // evo_version
        push(&mut bits, 3, 0); // key_id
        push(&mut bits, 5, 11); // evo_payload_id
        push(&mut bits, 5, 0); // no config, discard_unknown_payload clear
        push(&mut bits, 1, 0); // payload_frame_aligned
        push(&mut bits, 8, 0xff); // evo_payload_size: 255 bytes, of 3
        push(&mut bits, 1, 0);
        bits.resize(48, false);
        let data: Vec<u8> = bits
            .chunks(8)
            .map(|b| b.iter().fold(0, |a, &on| (a << 1) | on as u8))
            .collect();

        let r = EvoFrame::read(&mut BsIoSliceReader::from_slice(&data));
        assert!(r.is_err(), "{r:?}");
    }

    /// A payload id of 31 goes on in variable_bits(5): the id, and every payload after it,
    /// are read where they are.
    #[test]
    fn a_payload_id_of_31_is_extended() {
        let mut bits = Vec::new();
        push(&mut bits, 2, 0); // evo_version
        push(&mut bits, 3, 0); // key_id
        for (id, byte) in [(31 + 2, 0xab), (11, 0xcd)] {
            push(&mut bits, 5, id.min(31));
            if id >= 31 {
                push(&mut bits, 5, id - 31);
                push(&mut bits, 1, 0);
            }
            push(&mut bits, 5, 0); // no config, discard_unknown_payload clear
            push(&mut bits, 1, 0); // payload_frame_aligned
            push(&mut bits, 8, 1); // evo_payload_size
            push(&mut bits, 1, 0);
            push(&mut bits, 8, byte);
        }
        push(&mut bits, 5, 0); // end of payloads
        push(&mut bits, 4, 0); // no protection
        bits.resize(bits.len().div_ceil(8) * 8, false);
        let data: Vec<u8> = bits
            .chunks(8)
            .map(|b| b.iter().fold(0, |a, &on| (a << 1) | on as u8))
            .collect();

        let frame = EvoFrame::read(&mut BsIoSliceReader::from_slice(&data)).unwrap();
        let payloads: Vec<_> = frame
            .evo_payloads
            .iter()
            .map(|p| (p.evo_payload_id, p.evo_payload_byte.clone()))
            .collect();
        assert_eq!(payloads, [(33, vec![0xab]), (11, vec![0xcd])]);
    }
}
