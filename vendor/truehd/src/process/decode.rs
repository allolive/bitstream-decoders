// Modified 2026-10 to 2026-11 by the bitstream-decoders contributors: see VENDORED.md.

use crate::log_or_err;
use crate::process::{MAX_PRESENTATIONS, PresentationMap, PresentationType};
use crate::structs::access_unit::AccessUnit;
use crate::structs::channel::ChannelLabel;
use crate::structs::oamd::ObjectAudioMetadataPayload;
use crate::utils::dither::dither_31eb_into;
use crate::utils::errors::DecodeError;
use anyhow::{Result, anyhow, bail};
use log::{info, trace, warn};
use std::collections::VecDeque;

/// Decodes access units to PCM audio samples.
///
/// Converts parsed [`AccessUnit`] structures into 24-bit PCM audio data.
#[derive(Default)]
pub struct Decoder {
    state: DecoderState,
}

impl Decoder {
    /// Decodes an access unit to PCM audio samples.
    ///
    /// Returns a [`DecodedAccessUnit`] containing 24-bit PCM samples organized
    /// as `[sample_index][channel_index]` with up to 160 samples and 16 channels.
    ///
    /// This method now internally uses the multi-presentation decode path.
    pub fn decode_presentation(
        &mut self,
        access_unit: &AccessUnit,
        presentation: usize,
    ) -> Result<DecodedAccessUnit> {
        // Create presentation array with only the requested presentation
        let mut required_presentations = [false; MAX_PRESENTATIONS];
        required_presentations[presentation] = true;

        self.decode_presentations(access_unit, &required_presentations)?
            .iter()
            .find_map(|decoded| decoded.clone())
            .ok_or_else(|| anyhow!("Failed to get presentation {presentation}"))
    }

    /// Decodes multiple presentations from an access unit.
    ///
    /// Takes a boolean array indicating which presentations are required
    /// and returns an array of optional decoded access units.
    pub fn decode_presentations(
        &mut self,
        access_unit: &AccessUnit,
        required_presentations: &[bool; MAX_PRESENTATIONS],
    ) -> Result<Box<[Option<DecodedAccessUnit>; MAX_PRESENTATIONS]>> {
        // Use the optimized shared decode method
        let result = self
            .state
            .decode_access_unit_presentations(access_unit, required_presentations)?;

        // Reset the flag after reading it
        self.state.substream_info_changed = false;

        Ok(Box::new(result))
    }

    /// The same as [`Self::decode_presentations`], into `result`, whose entries are
    /// reused: once every presentation decoded has been decoded into it, nothing is
    /// allocated for the result. A presentation not decoded is left `None`. On an error,
    /// what `result` holds is unspecified.
    pub fn decode_presentations_into(
        &mut self,
        access_unit: &AccessUnit,
        required_presentations: &[bool; MAX_PRESENTATIONS],
        result: &mut [Option<DecodedAccessUnit>; MAX_PRESENTATIONS],
    ) -> Result<()> {
        self.state.decode_access_unit_presentations_into(
            access_unit,
            required_presentations,
            result,
        )?;
        self.state.substream_info_changed = false;

        Ok(())
    }

    /// Sets the failure level for validation errors.
    ///
    /// - `log::Level::Error`: Only fail on Error level messages (default)
    /// - `log::Level::Warn`: Fail on Warning level and above (strict mode)
    pub fn set_fail_level(&mut self, level: log::Level) {
        self.state.fail_level = level;
    }

    /// Resets stream state after a fatal decode failure.
    ///
    /// After a decode error, internal DSP state (filter memory, matrix
    /// coefficients, dither state) may be partially updated; continuing would
    /// produce corrupt audio. Calling this drops all stream state while
    /// preserving the fail level, so decoding can resume at the next access
    /// unit carrying a major sync.
    ///
    /// Must be called in lockstep with
    /// [`Parser::reset_for_next_major_sync`](crate::process::parse::Parser::reset_for_next_major_sync)
    /// at the same point in the frame sequence.
    pub fn reset_for_next_major_sync(&mut self) {
        self.state.clear();
    }

    /// Checks that fired below the fail level, so did not fail their access unit.
    pub fn nonfatal_checks(&self) -> u64 {
        self.state.nonfatal_checks
    }

    /// Restart headers whose lossless check did not match what was decoded before them:
    /// the output of that interval was not what the encoder put in.
    pub fn lossless_check_failures(&self) -> u64 {
        self.state.lossless_check_failures
    }
}

/// The result of decoding an access unit to PCM audio.
///
/// Contains 24-bit signed integer samples in sample-major ordering
/// (`pcm_data[sample_index][channel_index]`) with associated metadata.
#[derive(Debug, Clone)]
pub struct DecodedAccessUnit {
    /// Sampling frequency in Hz.
    ///
    /// This is the sampling frequency used for the audio data.
    pub sampling_frequency: u32,

    /// Number of valid samples in this access unit.
    ///
    /// This indicates how many samples in the `pcm_data` array contain
    /// valid audio data. The remaining samples should be ignored.
    pub sample_length: usize,

    /// Channel count for the audio data.
    ///
    /// This is determined by the stream configuration and indicates how many
    /// channels are present in the audio data.
    pub channel_count: usize,

    /// PCM audio samples organized as `[sample_index][channel_index]`.
    ///
    /// Contains 24-bit signed integer samples with sample-major ordering.
    /// - Array dimensions: [160 samples][16 channels]
    /// - Valid data length: Determined by `sample_length`
    /// - Channel count: Determined by stream configuration
    pub pcm_data: [[i32; 16]; 160],

    /// Channel labels for the audio data.
    ///
    /// Contains labels for each channel in the audio data, providing
    /// descriptive names for each channel.
    pub channel_labels: Vec<ChannelLabel>,

    /// Optional object audio metadata payload.
    ///
    /// Contains spatial audio metadata when present in the stream.
    pub oamd: Vec<ObjectAudioMetadataPayload>,

    /// Indicates whether this access unit is a duplicate of the previous one.
    ///
    /// This is `true` when both the output timing and the decoded audio sample
    /// checksum match the previous access unit.
    /// Downstream applications may safely discard this frame.
    pub is_duplicate: bool,

    /// Indicates whether this access unit triggered a substream info change.
    ///
    /// This is `true` when substream_info or extended_substream_info changed,
    /// indicating that channel layout may have changed requiring new output files.
    pub substream_info_changed: bool,

    /// Rows of `pcm_data` that may not be zero: the decoder's rows when it
    /// last filled it, and what it copies the next time (with the rows it
    /// has then), all beyond being zero in both. Set it to 160 after
    /// writing `pcm_data` yourself.
    pub pcm_rows: usize,
}

#[derive(Debug, Clone)]
#[repr(C)]
pub struct DecoderSubstreamState {
    pub restart_sync_word: u16,
    pub output_timing: u16,
    pub max_bits: u8,
    /// Every output of the access unit folded into one word, sign removed, so the widest
    /// of them can be compared with `max_bits` once per substream.
    pub output_bits: u32,
    pub min_chan: usize,
    pub max_chan: usize,
    pub max_matrix_chan: usize,
    pub dither_shift: u32,
    pub dither_seed: u32,
    pub lossless_check_i32: i32,
    pub lossless_check_i32_prev_au: i32,
    pub lossless_check_i32_accum: i32,
    pub ch_assign: [usize; 16],

    pub block_size: usize,

    pub primitive_matrices: usize,
    pub matrix_ch: [u8; 16],
    pub frac_bits: [u8; 16],
    pub cf_shift_code: [i8; 16],
    pub dither_scale: [u8; 16],
    pub delta_precision: [u8; 16],
    pub delta_cf: [[i32; 16]; 16],
    pub m_coeff: [[i32; 16]; 16],

    pub output_shift: [i8; 16],
    pub quantiser_step_size: [u32; 16],

    pub order: [[usize; 16]; 2],
    pub coeff_q: [[i32; 16]; 2],
    pub coeff: [[[i32; 8]; 16]; 2],
    pub coeff_state: [[[i32; 8]; 16]; 2],

    pub bypassed_lsb: Box<[[i32; 16]; 160]>,
    pub block_data: Box<[[i32; 16]; 160]>,
    /// Rows of `bypassed_lsb` and `block_data` the last block wrote: all
    /// beyond them are zero.
    pub block_rows: usize,
    pub dither_table: [i32; 256],
    pub decoded_sample_len: usize,

    pub rematrix_buffer: Box<[[i32; 16]; 160]>,
    pub output_buffer: Box<[[i32; 16]; 160]>,
    /// Rows of `output_buffer` written since it was last zeroed.
    pub output_rows: usize,
    pub zero_samples: usize,
    pub channel_labels: Vec<ChannelLabel>,
}

impl Default for DecoderSubstreamState {
    fn default() -> Self {
        Self {
            restart_sync_word: 0,
            output_timing: 0,
            max_bits: 0,
            output_bits: 0,
            min_chan: 0,
            max_chan: 0,
            max_matrix_chan: 0,
            dither_shift: 0,
            dither_seed: 0,
            lossless_check_i32: 0,
            lossless_check_i32_prev_au: 0,
            lossless_check_i32_accum: 0,
            ch_assign: [0; 16],

            block_size: 8,

            primitive_matrices: 0,
            matrix_ch: [0; 16],
            frac_bits: [0; 16],
            cf_shift_code: [0; 16],
            dither_scale: [0; 16],
            delta_precision: [0; 16],
            delta_cf: [[0; 16]; 16],
            m_coeff: [[0; 16]; 16],

            output_shift: [0; 16],
            quantiser_step_size: [0; 16],

            order: [[0; 16]; 2],
            coeff_q: [[0; 16]; 2],
            coeff: [[[0; 8]; 16]; 2],
            coeff_state: [[[0; 8]; 16]; 2],

            bypassed_lsb: Box::new([[0; 16]; 160]),
            block_data: Box::new([[0; 16]; 160]),
            block_rows: 0,
            dither_table: [0; 256],
            decoded_sample_len: 0,

            rematrix_buffer: Box::new([[0; 16]; 160]),
            output_buffer: Box::new([[0; 16]; 160]),
            output_rows: 0,
            zero_samples: 0,
            channel_labels: vec![],
        }
    }
}

impl DecoderSubstreamState {
    /// Every field as `default` makes it, the buffers kept (zeroed): nothing
    /// allocated. Destructured whole, so a field added is a field reset here.
    fn clear(&mut self) {
        let Self { restart_sync_word, output_timing, max_bits, output_bits, min_chan, max_chan, max_matrix_chan, dither_shift, dither_seed, lossless_check_i32, lossless_check_i32_prev_au, lossless_check_i32_accum, ch_assign, block_size, primitive_matrices, matrix_ch, frac_bits, cf_shift_code, dither_scale, delta_precision, delta_cf, m_coeff, output_shift, quantiser_step_size, order, coeff_q, coeff, coeff_state, bypassed_lsb, block_data, block_rows, dither_table, decoded_sample_len, rematrix_buffer, output_buffer, output_rows, zero_samples, channel_labels } = self;
        *restart_sync_word = 0;
        *output_timing = 0;
        *max_bits = 0;
        *output_bits = 0;
        *min_chan = 0;
        *max_chan = 0;
        *max_matrix_chan = 0;
        *dither_shift = 0;
        *dither_seed = 0;
        *lossless_check_i32 = 0;
        *lossless_check_i32_prev_au = 0;
        *lossless_check_i32_accum = 0;
        *ch_assign = [0; 16];
        *block_size = 8;
        *primitive_matrices = 0;
        *matrix_ch = [0; 16];
        *frac_bits = [0; 16];
        *cf_shift_code = [0; 16];
        *dither_scale = [0; 16];
        *delta_precision = [0; 16];
        *delta_cf = [[0; 16]; 16];
        *m_coeff = [[0; 16]; 16];
        *output_shift = [0; 16];
        *quantiser_step_size = [0; 16];
        *order = [[0; 16]; 2];
        *coeff_q = [[0; 16]; 2];
        *coeff = [[[0; 8]; 16]; 2];
        *coeff_state = [[[0; 8]; 16]; 2];
        bypassed_lsb.fill([0; 16]);
        block_data.fill([0; 16]);
        *block_rows = 0;
        *dither_table = [0; 256];
        *decoded_sample_len = 0;
        rematrix_buffer.fill([0; 16]);
        output_buffer.fill([0; 16]);
        *output_rows = 0;
        *zero_samples = 0;
        channel_labels.clear();
    }
}

/// Decode-time checks stay fail-fast; they report on samples rather than on bitstream
/// syntax, and a decode that continues past one produces wrong audio.
impl crate::utils::diagnostic::DiagnosticSink for DecoderState {
    fn fail_level(&self) -> log::Level {
        self.fail_level
    }

    fn count_nonfatal(&mut self) {
        self.nonfatal_checks += 1;
    }
}

#[derive(Debug)]
#[repr(C)]
pub struct DecoderState {
    pub fail_level: log::Level,
    pub nonfatal_checks: u64,
    pub lossless_check_failures: u64,

    pub valid: bool,
    pub counter: usize,
    pub has_valid_branch: bool,
    pub has_duplicate_timing: bool,
    pub has_duplicate_sample: bool,

    pub sampling_frequency: u32,
    pub samples_per_au: usize,

    pub presentation_map: Option<PresentationMap>,
    pub presentation: usize,
    pub effective_presentations: [bool; MAX_PRESENTATIONS],

    pub channel_labels: Vec<ChannelLabel>,

    pub substreams: usize,
    pub substream_mask: u8,
    pub substream_info: u8,
    pub extended_substream_info: u8,

    pub substream_index: usize,
    pub substream_state: [DecoderSubstreamState; MAX_PRESENTATIONS],

    pub rematrix_buffer: [[i32; 16]; 160],
    pub output_buffer: [[i32; 16]; 160],
    pub zero_samples: usize,
    pub oamd: VecDeque<ObjectAudioMetadataPayload>,
    pub substream_info_changed: bool,
}

impl Default for DecoderState {
    fn default() -> Self {
        Self {
            fail_level: log::Level::Error,
            nonfatal_checks: 0,
            lossless_check_failures: 0,
            valid: false,
            counter: 0,
            has_valid_branch: false,
            has_duplicate_timing: false,
            has_duplicate_sample: false,
            sampling_frequency: 0,
            samples_per_au: 0,
            presentation_map: None,
            presentation: 0,
            effective_presentations: core::array::from_fn(|_| false),
            channel_labels: vec![],
            substreams: 0,
            substream_mask: 0,
            substream_info: 0,
            extended_substream_info: 0,
            substream_index: 0,
            substream_state: core::array::from_fn(|_| DecoderSubstreamState::default()),
            rematrix_buffer: [[0; 16]; 160],
            output_buffer: [[0; 16]; 160],
            zero_samples: 0,
            oamd: VecDeque::with_capacity(4),
            substream_info_changed: false,
        }
    }
}

impl DecoderState {
    /// As `default` makes it but for the fail level and the counts, on the
    /// buffers it has: nothing allocated. Destructured whole, so a field
    /// added is a field reset here.
    fn clear(&mut self) {
        let Self { fail_level: _, nonfatal_checks: _, lossless_check_failures: _, valid, counter, has_valid_branch, has_duplicate_timing, has_duplicate_sample, sampling_frequency, samples_per_au, presentation_map, presentation, effective_presentations, channel_labels, substreams, substream_mask, substream_info, extended_substream_info, substream_index, substream_state, rematrix_buffer, output_buffer, zero_samples, oamd, substream_info_changed } = self;
        *valid = false;
        *counter = 0;
        *has_valid_branch = false;
        *has_duplicate_timing = false;
        *has_duplicate_sample = false;
        *sampling_frequency = 0;
        *samples_per_au = 0;
        *presentation_map = None;
        *presentation = 0;
        *effective_presentations = core::array::from_fn(|_| false);
        channel_labels.clear();
        *substreams = 0;
        *substream_mask = 0;
        *substream_info = 0;
        *extended_substream_info = 0;
        *substream_index = 0;
        substream_state.iter_mut().for_each(DecoderSubstreamState::clear);
        *rematrix_buffer = [[0; 16]; 160];
        *output_buffer = [[0; 16]; 160];
        *zero_samples = 0;
        oamd.clear();
        *substream_info_changed = false;
    }
}

impl DecoderState {
    pub fn substream_state_mut(&mut self) -> Result<&mut DecoderSubstreamState> {
        Ok(&mut self.substream_state[self.substream_index])
    }

    pub fn substream_state(&self) -> Result<&DecoderSubstreamState> {
        Ok(&self.substream_state[self.substream_index])
    }

    pub fn decode_access_unit_presentations(
        &mut self,
        access_unit: &AccessUnit,
        required_presentations: &[bool; MAX_PRESENTATIONS],
    ) -> Result<[Option<DecodedAccessUnit>; MAX_PRESENTATIONS]> {
        let mut result: [Option<DecodedAccessUnit>; MAX_PRESENTATIONS] =
            core::array::from_fn(|_| None);
        self.decode_access_unit_presentations_into(
            access_unit,
            required_presentations,
            &mut result,
        )?;

        Ok(result)
    }

    pub fn decode_access_unit_presentations_into(
        &mut self,
        access_unit: &AccessUnit,
        required_presentations: &[bool; MAX_PRESENTATIONS],
        result: &mut [Option<DecodedAccessUnit>; MAX_PRESENTATIONS],
    ) -> Result<()> {
        access_unit.update_decoder_state(self)?;

        // A major sync may change the layout without changing the substream count:
        // the presentations and their labels are then derived again.
        if self.valid
            && access_unit.major_sync_info.is_some()
            && (self.substream_info_changed
                || self.effective_presentations.iter().enumerate().any(|(i, &on)| {
                    on && access_unit.get_channel_labels(i).unwrap_or_default()
                        != self.substream_state[i].channel_labels
                }))
        {
            self.valid = false;
        }

        if !self.valid {
            self.update_presentations(required_presentations)?;

            for (i, &required) in self.effective_presentations.iter().enumerate() {
                if required {
                    self.substream_state[i].channel_labels =
                        access_unit.get_channel_labels(i).unwrap_or_default();
                }
            }
        }

        self.has_duplicate_timing = false;
        self.has_duplicate_sample = false;
        self.oamd.clear();

        // Only the object presentation has use for the metadata, and a payload that does
        // not read costs the metadata, never the audio.
        if self.effective_presentations[3]
            && let Some(extra_data) = &access_unit.extra_data
            && let Some(evo_frame) = &extra_data.evo_frame
        {
            for evo_payload in &evo_frame.evo_payloads {
                if evo_payload.evo_payload_id == 11 {
                    let smploffst =
                        evo_payload.evo_payload_config.smploffst.unwrap_or_default() as u64;
                    match ObjectAudioMetadataPayload::read(&evo_payload.evo_payload_byte) {
                        Ok(mut oamd) => {
                            oamd.evo_sample_offset = smploffst;
                            self.oamd.push_back(oamd);
                        }
                        Err(e) => warn!("Object audio metadata dropped: {e}"),
                    }
                }
            }
        }

        for i in 0..=self.presentation {
            if (self.substream_mask >> i) & 1 == 0 {
                continue;
            }

            let substream_segment = &access_unit.substream_segment[i];

            // Handle zero samples for required presentations
            if let Some(terminator) = &substream_segment.terminator
                && terminator.zero_samples_indicated
            {
                self.substream_state[i].zero_samples = terminator.zero_samples as usize;
            }

            self.substream_index = i;
            let ss_state = &mut self.substream_state[self.substream_index];
            ss_state.decoded_sample_len = 0;

            for block in substream_segment.block.iter() {
                block.update_decoder_state(self)?;
                self.decode_multi()?;
            }
        }

        for (i, decoded) in result.iter_mut().enumerate() {
            if !self.effective_presentations[i] {
                *decoded = None;
            } else if let Some(decoded) = decoded {
                self.update_decoded_result(i, decoded);
            } else {
                *decoded = Some(self.create_decoded_result(i)?);
            }
        }

        self.valid = true;
        self.counter += 1;

        Ok(())
    }

    fn update_presentations(
        &mut self,
        required_presentations: &[bool; MAX_PRESENTATIONS],
    ) -> Result<()> {
        let Some(presentation_map) = self.presentation_map else {
            bail!("Presentation map not initialized");
        };

        self.substream_mask =
            presentation_map.substream_mask_by_required_presentations(required_presentations);

        self.effective_presentations =
            presentation_map.effective_presentations(required_presentations)?;

        // Find the highest required presentation for fallback logic
        let highest_required = required_presentations
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, &required)| if required { Some(i) } else { None })
            .unwrap_or(3);

        // Set presentation field for compatibility (using highest required)
        match presentation_map.presentation_type_by_index(highest_required) {
            PresentationType::Invalid => {
                if !self.valid {
                    let Some(max_independent) = presentation_map.max_independent_presentation()
                    else {
                        bail!("No presentation is available");
                    };
                    info!(
                        "Presentation {highest_required} is not available, using presentation {max_independent}"
                    );
                    self.presentation = max_independent;
                }
            }
            PresentationType::CopyOf(copy_index) => {
                if !self.valid {
                    info!("Presentation {highest_required} is a copy of presentation {copy_index}")
                }
                self.presentation = copy_index;
            }
            _ => {
                self.presentation = highest_required;
            }
        };

        Ok(())
    }

    pub fn reset_decoder_substream_state(&mut self) {
        let ss_state = &mut self.substream_state[self.substream_index];
        let prev_au = ss_state.lossless_check_i32_prev_au;
        // The labels are only assigned when decoding starts or the layout
        // changes; a restart header must not erase them.
        let labels = std::mem::take(&mut ss_state.channel_labels);
        // a restart header comes every few access units: nothing made for it
        ss_state.clear();
        ss_state.lossless_check_i32_prev_au = prev_au;
        ss_state.channel_labels = labels;
    }

    fn decode_multi(&mut self) -> Result<()> {
        let DecoderSubstreamState {
            restart_sync_word,
            min_chan,
            max_chan,
            max_matrix_chan,
            dither_shift,
            // TODO: max_lsbs
            ch_assign,

            block_size,

            primitive_matrices,
            matrix_ch,
            dither_scale,

            output_shift,
            quantiser_step_size,
            // the filters and the matrices' deltas (3 KB) are borrowed where
            // used, not copied out for every block
            ..
        } = *self.substream_state()?;

        let samples_per_au = self.samples_per_au;
        let current_substream_index = self.substream_index;

        let (max_val, min_val) = if restart_sync_word == 0x31EC {
            (1 << 31, -(1 << 31))
        } else {
            (1 << 23, -(1 << 23))
        };

        // recorrelation
        {
            let ss_state = &mut self.substream_state[current_substream_index];
            let decoded_sample_len = ss_state.decoded_sample_len;
            let coeff_state = &mut ss_state.coeff_state;
            let rematrix_buffer = &mut ss_state.rematrix_buffer[decoded_sample_len..];
            let (order, coeff, coeff_q) = (&ss_state.order, &ss_state.coeff, &ss_state.coeff_q);
            let block_data = &ss_state.block_data;

            #[allow(clippy::needless_range_loop)]
            for chi in min_chan..=max_chan {
                let mut state_buffer = [[0; 168]; 2];

                state_buffer[0][160..].copy_from_slice(&coeff_state[0][chi]);
                state_buffer[1][160..].copy_from_slice(&coeff_state[1][chi]);

                let fir_order = order[0][chi];
                let iir_order = order[1][chi];
                let coeff_q_shift = coeff_q[0][chi];
                let quantiser_mask = !((1 << quantiser_step_size[chi]) - 1);
                let fir_coeff = &coeff[0][chi];
                let iir_coeff = &coeff[1][chi];

                for blki in 0..block_size {
                    let audio_data = block_data[blki][chi] as i64;
                    let state_base = 160 - blki;

                    let mut acc = 0i64;

                    for oi in 0..fir_order {
                        acc += (fir_coeff[oi] as i64) * (state_buffer[0][state_base + oi] as i64);
                    }

                    for oi in 0..iir_order {
                        acc += (iir_coeff[oi] as i64) * (state_buffer[1][state_base + oi] as i64);
                    }

                    let pred = acc >> coeff_q_shift;
                    let fir_state = audio_data + (pred & quantiser_mask);
                    let iir_state = fir_state - pred;

                    if fir_state >= max_val {
                        bail!(DecodeError::RecorrelatorPositiveSaturation(fir_state));
                    } else if fir_state < min_val {
                        bail!(DecodeError::RecorrelatorNegativeSaturation(fir_state));
                    }

                    if !(min_val..max_val).contains(&iir_state) {
                        if restart_sync_word == 0x31EC {
                            bail!(DecodeError::FilterBInputTooWide32(iir_state));
                        } else {
                            bail!(DecodeError::FilterBInputTooWide24(iir_state));
                        }
                    }

                    state_buffer[0][159 - blki] = fir_state as i32;
                    state_buffer[1][159 - blki] = iir_state as i32;

                    rematrix_buffer[blki][chi] = fir_state as i32;
                }

                coeff_state[0][chi][..].copy_from_slice(&state_buffer[0][160 - block_size..][..8]);
                coeff_state[1][chi][..].copy_from_slice(&state_buffer[1][160 - block_size..][..8]);
            }
        }

        // lossless matrix
        if self.effective_presentations[current_substream_index] {
            if let Some(presentation_map) = self.presentation_map {
                let substream_mask =
                    presentation_map.substream_mask_by_index(current_substream_index);
                let decoded_sample_len =
                    self.substream_state[current_substream_index].decoded_sample_len;

                for i in 0..=current_substream_index {
                    if (substream_mask >> i) & 1 == 0 {
                        continue;
                    }

                    let min_chan = self.substream_state[i].min_chan;
                    let max_chan = self.substream_state[i].max_chan;

                    for blki in 0..block_size {
                        for ch in min_chan..=max_chan {
                            self.rematrix_buffer[decoded_sample_len + blki][ch] = self
                                .substream_state[i]
                                .rematrix_buffer[decoded_sample_len + blki][ch];
                        }
                    }
                }
            }

            let ss_state = &mut self.substream_state[current_substream_index];
            let decoded_sample_len = &mut ss_state.decoded_sample_len;
            let dither_seed = &mut ss_state.dither_seed;
            let bypassed_lsb = &mut ss_state.bypassed_lsb;
            let m_coeff = &mut ss_state.m_coeff;
            let delta_cf = &ss_state.delta_cf;
            let dither_table = &mut ss_state.dither_table;
            let rematrix_buffer = &mut self.rematrix_buffer[*decoded_sample_len..];

            match restart_sync_word {
                0x31EA => {
                    for blki in 0..block_size {
                        let rematrix_buffer = &mut rematrix_buffer[blki];
                        let bypassed_lsb = &mut bypassed_lsb[blki];
                        let dither_seed_shr7 = *dither_seed >> 7;

                        [
                            rematrix_buffer[max_matrix_chan + 1],
                            rematrix_buffer[max_matrix_chan + 2],
                        ] = noise_31ea(*dither_seed, dither_shift);

                        *dither_seed =
                            (dither_seed_shr7 ^ (dither_seed_shr7 << 5) ^ (*dither_seed << 16))
                                & 0x7FFFFF;

                        for pmi in 0..primitive_matrices {
                            let mut acc = 0;
                            let matrix_ch = matrix_ch[pmi] as usize;
                            let m_coeff = &m_coeff[pmi];

                            for chi in 0..=max_matrix_chan + 2 {
                                acc += rematrix_buffer[chi] as i64 * m_coeff[chi] as i64;
                            }

                            rematrix_buffer[matrix_ch] = (((acc >> 18) as i32)
                                & (!((1 << quantiser_step_size[matrix_ch]) - 1)))
                                + bypassed_lsb[pmi];
                        }
                    }
                }
                0x31EB => {
                    if *decoded_sample_len == 0 {
                        dither_31eb_into(
                            dither_seed,
                            &mut dither_table[..samples_per_au.next_power_of_two()],
                        );
                    }

                    let dither_index_mask = samples_per_au.next_power_of_two() - 1;

                    for blki in 0..block_size {
                        let rematrix_buffer = &mut rematrix_buffer[blki];
                        let bypassed_lsb = &mut bypassed_lsb[blki];
                        let blki_abs = blki + *decoded_sample_len;

                        for pmi in 0..primitive_matrices {
                            let mut acc = 0;
                            let m_coeff = &m_coeff[pmi];
                            let dither_scale = dither_scale[pmi] as i64;
                            let matrix_ch = matrix_ch[pmi] as usize;

                            let dither_index =
                                (primitive_matrices - pmi) * (2 * blki_abs + 1) + blki_abs;

                            for chi in 0..=max_matrix_chan {
                                acc += rematrix_buffer[chi] as i64 * m_coeff[chi] as i64;
                            }

                            if dither_scale != 0 {
                                acc += (dither_table[dither_index & dither_index_mask] as i64)
                                    << (11 + dither_scale);
                            }

                            rematrix_buffer[matrix_ch] = (((acc >> 18) as i32)
                                & (!((1 << quantiser_step_size[matrix_ch]) - 1)))
                                + bypassed_lsb[pmi];
                        }
                    }
                }
                0x31EC => {
                    if *decoded_sample_len == 0 {
                        dither_31eb_into(
                            dither_seed,
                            &mut dither_table[..samples_per_au.next_power_of_two()],
                        );
                    }

                    let dither_index_mask = samples_per_au.next_power_of_two() - 1;

                    let samples_per_au_recip = (1 << 16) / samples_per_au as i64;

                    for blki in 0..block_size {
                        let rematrix_buffer = &mut rematrix_buffer[blki];
                        let bypassed_lsb = &mut bypassed_lsb[blki];
                        let blki_abs = blki + *decoded_sample_len;

                        for pmi in 0..primitive_matrices {
                            let mut acc = 0;
                            let mut acc_delta = 0;
                            let dither_scale = dither_scale[pmi] as u64;
                            let matrix_ch = matrix_ch[pmi] as usize;
                            let m_coeff = &m_coeff[pmi];
                            let delta_cf = &delta_cf[pmi];

                            let dither_index =
                                (primitive_matrices - pmi) * (2 * blki_abs + 1) + blki_abs;

                            for chi in 0..=max_matrix_chan {
                                acc += rematrix_buffer[chi] as i64 * m_coeff[chi] as i64;
                                acc_delta += rematrix_buffer[chi] as i64 * delta_cf[chi] as i64;
                            }

                            if dither_scale != 0 {
                                acc += (dither_table[dither_index & dither_index_mask] as i64)
                                    << (11 + dither_scale);
                            }

                            acc +=
                                (acc_delta >> 18) * (blki_abs as i64) * (samples_per_au_recip << 2);

                            rematrix_buffer[matrix_ch] = (((acc >> 18) as i32)
                                & (!((1 << quantiser_step_size[matrix_ch]) - 1)))
                                + bypassed_lsb[pmi];
                        }
                    }

                    if *decoded_sample_len + block_size == samples_per_au {
                        for pmi in 0..primitive_matrices {
                            let m_coeff = &mut m_coeff[pmi];
                            let delta_cf = &delta_cf[pmi];
                            for chi in 0..=max_matrix_chan {
                                m_coeff[chi] += delta_cf[chi];
                            }
                        }
                    }
                }
                _ => {}
            }

            // remap
            {
                let output_buffer = &mut ss_state.output_buffer[*decoded_sample_len..];

                if *decoded_sample_len == 0 {
                    ss_state.lossless_check_i32 = 0;
                    ss_state.output_bits = 0;
                }

                let mut lossless_check_data = 0;
                let mut output_bits = 0u32;

                for blki in 0..block_size {
                    let sample = rematrix_buffer[blki];
                    let mut output = [0; 16];

                    for chi in 0..=max_matrix_chan {
                        let ch_assign = ch_assign[chi];
                        let output = &mut output[ch_assign];

                        *output = sample[chi];

                        let output_shift = output_shift[chi];
                        if output_shift < 0 {
                            *output >>= -output_shift;
                        } else {
                            *output <<= output_shift;
                        }

                        lossless_check_data ^= (*output & 0xFFFFFF) << (chi & 7);
                        output_bits |= (*output ^ (*output >> 31)) as u32;
                    }

                    output_buffer[blki] = output;
                }

                ss_state.output_rows = ss_state.output_rows.max(*decoded_sample_len + block_size);

                ss_state.output_bits |= output_bits;
                ss_state.lossless_check_i32 ^= lossless_check_data;
                ss_state.lossless_check_i32_accum ^= lossless_check_data;

                if *decoded_sample_len + block_size == samples_per_au {
                    trace!(
                        "AU {}: lossless_check_i32: {:08X}, lossless_check_i32_prev_au {:08X}",
                        self.counter,
                        ss_state.lossless_check_i32,
                        ss_state.lossless_check_i32_prev_au
                    );

                    if self.has_duplicate_timing
                        && ss_state.lossless_check_i32 == ss_state.lossless_check_i32_prev_au
                    {
                        self.has_duplicate_sample = true;
                        info!(
                            "AU {}: duplicate samples at branch, should be discarded",
                            self.counter
                        );
                    }

                    ss_state.lossless_check_i32_prev_au = ss_state.lossless_check_i32;
                }
            }
        }

        // The restart header states how many bits the substream's outputs use, sign apart,
        // and the widest of them is only known once the access unit is complete. It is a
        // property of the decoded samples, so it cannot be checked while parsing, and a
        // per-block check would report the same violation up to four times over.
        let ss_state = self.substream_state()?;

        if self.effective_presentations[current_substream_index]
            && ss_state.decoded_sample_len + block_size == samples_per_au
            && ss_state.output_bits >> ss_state.max_bits != 0
        {
            let max_bits = ss_state.max_bits;

            log_or_err!(
                self,
                log::Level::Warn,
                anyhow!(DecodeError::OutputsExceedMaxBits {
                    substream: current_substream_index,
                    max_bits,
                })
            );
        }

        self.substream_state_mut()?.decoded_sample_len += block_size;

        Ok(())
    }

    /// The same as [`Self::create_decoded_result`], into one made before: its buffers are
    /// reused.
    fn update_decoded_result(&self, presentation_idx: usize, decoded: &mut DecodedAccessUnit) {
        let ss_state = &self.substream_state[presentation_idx];
        decoded.channel_labels.clone_from(&ss_state.channel_labels);
        decoded.sampling_frequency = self.sampling_frequency;
        decoded.sample_length = self.samples_per_au - ss_state.zero_samples;
        decoded.channel_count = ss_state.max_matrix_chan + 1;
        // the rows either may hold: the rest is zero in both (`pcm_rows`)
        let rows = ss_state.output_rows.max(decoded.pcm_rows).min(160);
        decoded.pcm_data[..rows].copy_from_slice(&ss_state.output_buffer[..rows]);
        decoded.pcm_rows = ss_state.output_rows;
        decoded.oamd.clear();
        if presentation_idx == 3 && self.effective_presentations[3] {
            decoded.oamd.extend(self.oamd.iter().cloned());
        }
        decoded.is_duplicate = self.has_duplicate_timing && self.has_duplicate_sample;
        decoded.substream_info_changed = self.substream_info_changed;
    }

    fn create_decoded_result(&self, presentation_idx: usize) -> Result<DecodedAccessUnit> {
        let decoded = DecodedAccessUnit {
            channel_labels: self.substream_state[presentation_idx]
                .channel_labels
                .clone(),
            sampling_frequency: self.sampling_frequency,
            sample_length: self.samples_per_au
                - self.substream_state[presentation_idx].zero_samples,
            channel_count: self.substream_state[presentation_idx].max_matrix_chan + 1,
            pcm_data: *self.substream_state[presentation_idx].output_buffer,
            oamd: if presentation_idx == 3 && self.effective_presentations[3] {
                self.oamd.iter().cloned().collect::<Vec<_>>()
            } else {
                vec![]
            },
            is_duplicate: self.has_duplicate_timing && self.has_duplicate_sample,
            substream_info_changed: self.substream_info_changed,
            pcm_rows: self.substream_state[presentation_idx].output_rows,
        };

        Ok(decoded)
    }
}

/// The two noise channels of a 0x31EA substream for `seed`, shifted by the
/// restart header's `dither_shift`.
fn noise_31ea(seed: u32, dither_shift: u32) -> [i32; 2] {
    [
        ((seed >> 15) as i8 as i32) << dither_shift,
        ((seed >> 7) as i8 as i32) << dither_shift,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_channels_keep_their_bits_when_shifted() {
        // seed >> 15 = 0x40 (64), seed >> 7 as i8 = 0x80 (-128)
        let seed = (0x40 << 15) | (0x80 << 7);
        assert_eq!(noise_31ea(seed, 0), [64, -128]);
        assert_eq!(noise_31ea(seed, 1), [128, -256]);
        assert_eq!(noise_31ea(seed, 15), [64 << 15, -128 << 15]);
    }

    /// The rows copied out are the whole buffer as it stands: after a unit
    /// of more rows (a higher rate), after one of fewer, after a reset.
    #[test]
    fn a_result_updated_is_the_whole_buffer() {
        let mut d = DecoderState::default();
        let mut v = 7i32;
        let mut write = |d: &mut DecoderState, rows: usize| {
            let ss = &mut d.substream_state[0];
            for r in 0..rows {
                for c in 0..16 {
                    v = v.wrapping_mul(1103515245).wrapping_add(12345);
                    ss.output_buffer[r][c] = v >> 8;
                }
            }
            ss.output_rows = ss.output_rows.max(rows);
        };
        write(&mut d, 40);
        let mut out = d.create_decoded_result(0).unwrap();
        assert_eq!(out.pcm_data, *d.substream_state[0].output_buffer);
        for (rows, reset) in [(80, false), (40, false), (160, false), (40, true), (20, false), (80, true)] {
            if reset {
                d.substream_state[0].clear();
            }
            write(&mut d, rows);
            d.update_decoded_result(0, &mut out);
            assert_eq!(out.pcm_data, *d.substream_state[0].output_buffer, "{rows} rows, reset {reset}");
        }
    }
}
