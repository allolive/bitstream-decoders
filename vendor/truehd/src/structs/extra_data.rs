// Modified 2026-10 by the bitstream-decoders contributors: see VENDORED.md.

//! Extra data structures
//!
//! This module contains structures for handling extra data sections,
//! which may contain Evolution frames and other auxiliary information.

use anyhow::{Result, anyhow};
use log::trace;

use crate::log_or_err;
use crate::process::parse::ParserState;
#[cfg(feature = "evo-protection")]
use crate::structs::evolution::EvoProtectionStatus;
use crate::structs::evolution::{EvoFrame, EvoProtection};
use crate::utils::bitstream_io::BsIoSliceReader;
use crate::utils::errors::ExtraDataError;

/// Extra data container for auxiliary information
///
/// `extra_data` is a container with no type field of its own. Which of its three shapes an
/// access unit carries is decided outside it, by the header word and by `flags` bit 12:
///
/// | header word | `flags & 0x1000` | shape |
/// |---|---|---|
/// | zero | either | padding: every remaining word of the access unit must be zero |
/// | non-zero | set | an Evolution frame, in [`evo_frame`](Self::evo_frame) |
/// | non-zero | clear | an opaque payload, in [`payload`](Self::payload) |
///
/// The opaque shape carries no parity byte and no zero requirement: it reads
/// `extra_data_length` words and hands them on without interpreting them.
#[derive(Debug, Default)]
pub struct ExtraData {
    pub header_check_nibble: u8,
    pub extra_data_length: u16,
    pub evo_frame_reserved: u8,
    pub evo_frame_byte_length: u16,
    pub evo_frame: Option<EvoFrame>,

    /// The payload of a block that carries no Evolution frame, `extra_data_length` words of
    /// it, uninterpreted. `None` for the Evolution and padding shapes.
    pub payload: Option<Vec<u8>>,

    pub ectra_data_padding: usize,
    pub extra_data_parity: u8,
    /// The parity of an Evolution block matched (true for the other shapes, which have none).
    pub parity_ok: bool,

    /// Byte offset of `extra_data` within the access unit.
    pub extra_data_offset: usize,
}

impl ExtraData {
    pub fn read(state: &mut ParserState, reader: &mut BsIoSliceReader) -> Result<Self> {
        if reader.position()? & 0x7 != 0 {
            log_or_err!(
                state,
                log::Level::Warn,
                anyhow!(ExtraDataError::MisalignedExtraDataStart),
                reader
            );
        }

        let extra_data_offset = (reader.position()? >> 3) as usize;

        let mut extra_data = Self {
            header_check_nibble: reader.get_n(4)?,
            extra_data_length: reader.get_n(12)?,
            extra_data_offset,
            parity_ok: true,
            ..Default::default()
        };

        // Padding only
        if extra_data.header_check_nibble == 0 && extra_data.extra_data_length == 0 {
            while reader.position()? < state.expected_au_end_pos() as u64 {
                if reader.get_n::<u16>(16)? != 0 {
                    log_or_err!(
                        state,
                        log::Level::Warn,
                        anyhow!(ExtraDataError::PaddingNotZero),
                        reader
                    );
                }

                extra_data.ectra_data_padding += 16;
            }

            trace!(
                "Extra data contains only padding: {} bits",
                extra_data.ectra_data_padding
            );

            return Ok(extra_data);
        }

        let parity = reader.parity_check_nibble_for_last_n_bits(16)?;

        if parity != 0xF {
            log_or_err!(
                state,
                log::Level::Warn,
                anyhow!(ExtraDataError::LengthParityFailed(parity)),
                reader
            );
        }

        // Does not contain first 16 bits
        let extra_data_bits = (extra_data.extra_data_length as usize) << 4;
        let start_pos = reader.position()?;
        let expected_remaining_bits = state.expected_au_end_pos() - start_pos as usize;

        if extra_data_bits > expected_remaining_bits {
            log_or_err!(
                state,
                log::Level::Warn,
                anyhow!(ExtraDataError::ExtraDataTooLong {
                    length: extra_data.extra_data_length,
                    remaining: expected_remaining_bits
                }),
                reader
            );

            // The block does not fit, so there is nothing to read: abandon
            // the access unit here rather than reading past its end.
            return Ok(extra_data);
        }

        // Without the Evolution flag the payload is opaque: no parity byte, no zero
        // requirement, handed on unexamined.
        if state.flags & 0x1000 == 0 {
            let mut payload = Vec::with_capacity(extra_data_bits >> 3);

            for _ in 0..(extra_data_bits >> 3) {
                payload.push(reader.get_n(8)?);
            }

            trace!("Extra data carries {} opaque bytes", payload.len());
            extra_data.payload = Some(payload);

            return Ok(extra_data);
        }

        // An Evolution block declares at least its own 16-bit header; below that the
        // read runs past the access unit and it is rejected whatever was found.
        if extra_data_bits < 16 {
            log_or_err!(
                state,
                log::Level::Warn,
                anyhow!(ExtraDataError::EvoFrameNoRoom {
                    extra_len: extra_data.extra_data_length
                }),
                reader
            );

            return Ok(extra_data);
        }

        extra_data.evo_frame = {
            extra_data.evo_frame_reserved = reader.get_n(4)?;
            extra_data.evo_frame_byte_length = reader.get_n(12)?;

            if ((extra_data.evo_frame_byte_length as usize) << 3) + 24 > extra_data_bits {
                log_or_err!(
                    state,
                    log::Level::Warn,
                    anyhow!(ExtraDataError::EvoFrameTooLong {
                        evo_len: extra_data.evo_frame_byte_length,
                        extra_len: extra_data.extra_data_length
                    }),
                    reader
                );

                // The declared frame does not fit, so there is no frame to read and no
                // parity byte to compare, so the access unit is abandoned here.
                return Ok(extra_data);
            }

            if reader.position()? & 0x7 != 0 {
                log_or_err!(
                    state,
                    log::Level::Warn,
                    anyhow!(ExtraDataError::EvoFrameMisaligned),
                    reader
                );
            }

            // A zero length is how a block that carries no Evolution frame this access unit
            // says so, and the whole payload is then padding. There is no
            // frame from it: it skips its digest check and writes nothing to its Evolution
            // sink. Reading one anyway would invent a frame out of the padding.
            //
            // A frame that does not read, or reads past its length, is the frame's loss
            // alone: what follows it is read from where its length ends.
            let (evo_frame, actual_evo_frame_bits) = if extra_data.evo_frame_byte_length == 0 {
                (None, 0)
            } else {
                let start_pos = reader.position()?;
                let declared = (extra_data.evo_frame_byte_length as u64) << 3;
                match EvoFrame::read(reader) {
                    Ok(evo_frame) if reader.position()? - start_pos <= declared => {
                        let bits = (reader.position()? - start_pos) as usize;
                        (Some(evo_frame), bits)
                    }
                    _ => {
                        let pos = reader.position()?;
                        reader.seek((start_pos + declared) as i64 - pos as i64)?;
                        log_or_err!(
                            state,
                            log::Level::Warn,
                            anyhow!(ExtraDataError::EvoFrameUnreadable(
                                extra_data.evo_frame_byte_length
                            )),
                            reader
                        );
                        (None, declared as usize)
                    }
                }
            };

            for _ in 0..(extra_data_bits - 24 - actual_evo_frame_bits) {
                if reader.get()? {
                    log_or_err!(
                        state,
                        log::Level::Warn,
                        anyhow!(ExtraDataError::EvoFramePaddingNotZero),
                        reader
                    );
                }
            }

            evo_frame
        };

        // The fold covers the evolution header, the frame and its padding. Both
        // implementations seed it with `evo_frame_byte_length ^ evo_frame_reserved ^ 0xA9`
        // and fold the high byte down at the end, which puts the four bits of
        // `evo_frame_reserved` at positions 0..3 where the bitstream has them at 4..7. The
        // difference is the correction below; it vanishes for the zero the encoder writes.
        let reserved = extra_data.evo_frame_reserved;
        let parity = reader.parity_check_for_last_n_bits(extra_data_bits as u64 - 8)?
            ^ 0xA9
            ^ (reserved << 4)
            ^ reserved;
        extra_data.extra_data_parity = reader.get_n(8)?;

        if parity != extra_data.extra_data_parity {
            extra_data.parity_ok = false;
            state.extra_data_parity_failures += 1;
            log_or_err!(
                state,
                log::Level::Warn,
                anyhow!(ExtraDataError::ExtraDataParityMismatch {
                    expected: parity,
                    actual: extra_data.extra_data_parity
                }),
                reader
            );
        }

        Ok(extra_data)
    }

    /// Bytes covered by the Evolution frame protection digest, given the access unit they were
    /// parsed from.
    ///
    /// The message is the access unit up to the `extra_data` header, followed by the Evolution
    /// frame with its protection words zeroed. The four bytes in between, the `extra_data`
    /// header and the Evolution frame length, are not covered.
    ///
    /// Returns `None` when the access unit carries no Evolution frame, or when it is too short
    /// to be the one this was parsed from.
    pub fn evo_hmac_message(&self, access_unit: &[u8]) -> Option<Vec<u8>> {
        let evo = self.evo_frame_zeroed(access_unit)?;

        let mut message = Vec::with_capacity(self.extra_data_offset + evo.len());
        message.extend_from_slice(&access_unit[..self.extra_data_offset]);
        message.extend_from_slice(&evo);

        Some(message)
    }

    /// Checks the Evolution frame's primary protection word against `key`.
    ///
    /// The word holds the leading bytes of `HMAC-SHA-256(key, `[`evo_hmac_message`]`)`, truncated
    /// to the width the frame selected. `access_unit` is the bytes this was parsed from.
    ///
    /// Secondary protection words are not checked. No observed TrueHD stream carries one, so the
    /// check would be untested.
    ///
    /// [`evo_hmac_message`]: Self::evo_hmac_message
    #[cfg(feature = "evo-protection")]
    pub fn verify_evo_protection(&self, access_unit: &[u8], key: &[u8]) -> EvoProtectionStatus {
        use hmac::{Hmac, Mac};

        let Some(evo_frame) = self.evo_frame.as_ref() else {
            return EvoProtectionStatus::Absent;
        };

        let protection = &evo_frame.evo_protection;
        let length = EvoProtection::SIZE[protection.protection_length_primary as usize];

        if length == 0 {
            return EvoProtectionStatus::Absent;
        }

        let Some(evo) = self.evo_frame_zeroed(access_unit) else {
            return EvoProtectionStatus::Absent;
        };

        let mut mac =
            <Hmac<sha2::Sha256>>::new_from_slice(key).expect("HMAC accepts keys of any length");
        mac.update(&access_unit[..self.extra_data_offset]);
        mac.update(&evo);
        let digest = mac.finalize().into_bytes();

        if digest[..length] == protection.protection_bits_primary[..length] {
            return EvoProtectionStatus::Match;
        }

        let mut expected = [0u8; 16];
        expected[..length].copy_from_slice(&digest[..length]);

        EvoProtectionStatus::Mismatch {
            expected,
            actual: protection.protection_bits_primary,
            length,
        }
    }

    /// The Evolution frame as it appears in `access_unit`, with both protection words zeroed.
    fn evo_frame_zeroed(&self, access_unit: &[u8]) -> Option<Vec<u8>> {
        let evo_frame = self.evo_frame.as_ref()?;
        let evo_start = self.extra_data_offset + 4;
        let evo_end = evo_start + self.evo_frame_byte_length as usize;

        if evo_end > access_unit.len() {
            return None;
        }

        let mut evo = access_unit[evo_start..evo_end].to_vec();

        let protection = &evo_frame.evo_protection;
        let bits = (EvoProtection::SIZE[protection.protection_length_primary as usize]
            + EvoProtection::SIZE[protection.protection_length_secondary as usize])
            << 3;

        for bit in evo_frame.protection_offset..evo_frame.protection_offset + bits {
            let byte = bit >> 3;
            if byte >= evo.len() {
                return None;
            }
            evo[byte] &= !(0x80 >> (bit & 7));
        }

        Some(evo)
    }
}

#[cfg(test)]
mod tests {
    use super::ExtraData;
    use crate::process::parse::ParserState;
    use crate::utils::bitstream_io::BsIoSliceReader;

    fn push(bits: &mut Vec<bool>, n: usize, value: u32) {
        bits.extend((0..n).rev().map(|i| (value >> i) & 1 == 1));
    }

    fn bytes(bits: &[bool]) -> Vec<u8> {
        bits.chunks(8)
            .map(|b| b.iter().enumerate().fold(0, |a, (i, &on)| a | ((on as u8) << (7 - i))))
            .collect()
    }

    /// An Evolution frame whose payload declares more bytes than the frame has costs the
    /// frame, not the access unit: what follows it is read from where the frame's own
    /// length ends.
    #[test]
    fn an_evolution_frame_that_does_not_read_is_dropped_not_fatal() {
        let mut bits = Vec::new();
        push(&mut bits, 4, 0); // header_check_nibble
        push(&mut bits, 12, 4); // extra_data_length: 64 bits after these 16
        push(&mut bits, 4, 0); // evo_frame_reserved
        push(&mut bits, 12, 5); // evo_frame_byte_length
        push(&mut bits, 2, 0); // evo_version
        push(&mut bits, 3, 0); // key_id
        push(&mut bits, 5, 11); // evo_payload_id
        push(&mut bits, 4, 0); // no smploffst, duration, groupid, codedcdata
        push(&mut bits, 1, 0); // discard_unknown_payload clear
        push(&mut bits, 1, 0); // payload_frame_aligned
        push(&mut bits, 8, 0xff); // evo_payload_size, far past the frame
        push(&mut bits, 1, 1);
        push(&mut bits, 8, 0xff);
        push(&mut bits, 1, 0);
        push(&mut bits, 6, 0); // the rest of the five bytes
        push(&mut bits, 8, 0); // extra_data_parity
        assert_eq!(bits.len(), 80);

        let mut state = ParserState::default();
        state.flags = 0x1000;
        state.au_start_pos = 0;
        state.access_unit_length = 5;
        let data = bytes(&bits);
        let mut reader = BsIoSliceReader::from_slice(&data);

        let extra_data = ExtraData::read(&mut state, &mut reader).expect("the access unit reads");
        assert!(extra_data.evo_frame.is_none());
        assert_eq!(reader.position().unwrap(), 80);
    }

    /// A parity that does not match is told, on the block and in the parser's count,
    /// with no logger to see the warning.
    #[test]
    fn a_parity_mismatch_is_reported_without_a_logger() {
        // the parity folds the bytes from the Evolution header on, and 0xA9
        for (parity, ok) in [(0xa9 ^ 0x02, true), (0x00, false)] {
            let mut bits = Vec::new();
            push(&mut bits, 4, 0); // header_check_nibble
            push(&mut bits, 12, 3); // extra_data_length: 48 bits after these 16
            push(&mut bits, 4, 0); // evo_frame_reserved
            push(&mut bits, 12, 2); // evo_frame_byte_length
            push(&mut bits, 2, 0); // evo_version
            push(&mut bits, 3, 0); // key_id
            push(&mut bits, 5, 0); // no payload
            push(&mut bits, 4, 0); // no protection
            push(&mut bits, 10, 0); // padding
            push(&mut bits, 8, parity);
            assert_eq!(bits.len(), 64);

            let mut state = ParserState::default();
            state.flags = 0x1000;
            state.access_unit_length = 4;
            let data = bytes(&bits);
            let mut reader = BsIoSliceReader::from_slice(&data);

            let extra_data = ExtraData::read(&mut state, &mut reader).unwrap();
            assert!(extra_data.evo_frame.is_some());
            assert_eq!(extra_data.parity_ok, ok, "parity {parity:#x}");
            assert_eq!(state.extra_data_parity_failures, !ok as u64);
            assert!(ok || state.nonfatal_checks > 0);
        }
    }
}
