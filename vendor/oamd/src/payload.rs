// Modified 2026-12 by the bitstream-decoders contributors: see VENDORED.md.

//! Object Audio Metadata (OAMD) structures
//!
//! This module contains structures for handling Object Audio Metadata,
//! which provides spatial audio information for immersive audio playback.

use std::default::Default;

use crate::bitstream::SliceReader;
use anyhow::{Result, bail, ensure};
use log::{trace, warn};

pub const MAX_OBJECT_COUNT: usize = 159;
/// Upper bound of `num_obj_info_blocks`, which is coded as a 3-bit minus-1 field.
pub const MAX_OBJ_INFO_BLOCKS: usize = 8;
pub const GAIN_MINUS_INFINITY: i8 = -128; // -inf gain

#[derive(Clone, Debug)]
#[repr(C)]
struct OAMDParserState {
    object_count: usize,
    program_assignment: ProgramAssignment,
    b_alternate_object_data_present: bool,

    /// Predictor for `object_gain_code == 0b11`, holding the last gain decoded at
    /// each block index (i.e. the previous object's gain at that block).
    prev_object_gain: [i8; MAX_OBJ_INFO_BLOCKS],
    prev_object_basic_info: ObjectBasicInfo,
    prev_object_render_info: ObjectRenderInfo,

    object_element: Option<ObjectElement>,
    trim_element: Option<TrimElement>,
    extended_object_element: Option<ExtendedObjectElement>,
    headphone_element: Option<HeadphoneElement>,
    object_description_element: Option<ObjectDescriptionElement>,
    bed_object_element: Option<BedObjectElement>,
    /// Where an extended object element that came before the object element
    /// starts and ends (bits): it is read once the object element is.
    deferred_extended: Option<(u64, u64)>,
    /// Objects' block lists to read into, kept from payloads read before
    /// ([`ObjectAudioMetadataPayload::read_reusing`]).
    spare: Vec<ObjectData>,
}

impl Default for OAMDParserState {
    fn default() -> Self {
        Self {
            object_count: 0,
            program_assignment: ProgramAssignment::default(),
            b_alternate_object_data_present: false,
            prev_object_gain: [0; MAX_OBJ_INFO_BLOCKS],
            prev_object_basic_info: ObjectBasicInfo::default(),
            prev_object_render_info: ObjectRenderInfo::default(),
            object_element: None,
            trim_element: None,
            extended_object_element: None,
            headphone_element: None,
            object_description_element: None,
            bed_object_element: None,
            deferred_extended: None,
            spare: Vec::new(),
        }
    }
}

/// Speaker bed assignment for spatial audio channels
#[derive(Copy, Clone, Debug, Default, PartialEq)]
#[repr(C)]
pub struct BedAssignment(pub [bool; 17]);

impl BedAssignment {
    pub fn from_non_std(value: u32) -> Self {
        let mut ret = Self::default();

        ret.0
            .iter_mut()
            .enumerate()
            .for_each(|(i, x)| *x = (value >> i) & 1 == 1);

        ret
    }

    pub fn from_std(value: u16) -> Self {
        let mut ret = Self::default();

        for (i, &bed) in STD_BED_LIST.iter().enumerate() {
            if (value >> i) & 1 == 1 {
                for &n in bed {
                    ret.0[n] = true
                }
            }
        }

        ret
    }

    pub fn with_lfe_only() -> Self {
        let mut ret = Self::default();
        ret.0[SpeakerLabels::LFE as usize] = true;

        ret
    }

    pub fn to_index_vec(&self) -> Vec<usize> {
        self.0
            .iter()
            .enumerate()
            .filter_map(|(i, &sign)| if sign { Some(i) } else { None })
            .collect()
    }

    pub fn is_lfe_only(&self) -> bool {
        *self == Self::with_lfe_only()
    }

    pub fn count_beds(&self) -> usize {
        self.0.iter().fold(0, |count, &sign| count + sign as usize)
    }
}

pub const STD_BED_LIST: [&[usize]; 10] = [
    &[0, 1],
    &[2],
    &[3],
    &[4, 5],
    &[6, 7],
    &[8, 9],
    &[10, 11],
    &[12, 13],
    &[14, 15],
    &[16],
];

/// Indexed by the 3-bit `intermediate_spatial_format_idx`. Indices 6 and 7 are
/// reserved and yield zero objects.
pub const ISF_COUNT_LIST: [usize; 8] = [4, 8, 10, 14, 15, 30, 0, 0];

#[derive(Clone, Debug, Default)]
#[repr(C)]
pub struct ProgramAssignment {
    pub b_bed_chan_distribute: bool,
    pub bed_assignment: Vec<BedAssignment>,
    pub num_bed_objects: usize,
    pub num_isf_objects: usize,
    pub num_dynamic_objects: usize,
}

impl ProgramAssignment {
    pub fn b_dyn_object_only_program(&self) -> bool {
        self.num_bed_objects <= 1 && self.num_dynamic_objects == 0 && self.num_isf_objects > 0
    }

    pub fn beds_or_isf_count(&self) -> usize {
        self.num_bed_objects + self.num_isf_objects
    }

    fn read(state: &mut OAMDParserState, reader: &mut SliceReader) -> Result<Self> {
        let mut prog = Self::default();

        // b_dyn_object_only_program
        if reader.get()? {
            prog.num_dynamic_objects = state.object_count;

            let b_lfe_present = reader.get()?;

            if b_lfe_present {
                prog.bed_assignment.push(BedAssignment::with_lfe_only());
                prog.num_dynamic_objects -= 1;
            }
        } else {
            let content_description = reader.get_n::<u8>(4)?;

            // object(s) with speaker-anchored coordinate(s) (bed objects)
            if content_description & 1 != 0 {
                prog.b_bed_chan_distribute = reader.get()?;

                // b_multiple_bed_instances_present
                let num_bed_instances = if reader.get()? {
                    // num_bed_instances_bits
                    reader.get_n::<u8>(3)? + 2
                } else {
                    1
                };

                for _ in 0..num_bed_instances {
                    // b_lfe_only
                    let bed_assignment = if reader.get()? {
                        BedAssignment::with_lfe_only()
                    } else {
                        // b_standard_chan_assign
                        if reader.get()? {
                            BedAssignment::from_std(reader.get_n::<u16>(10)?)
                        } else {
                            BedAssignment::from_non_std(reader.get_n::<u32>(17)?)
                        }
                    };

                    prog.bed_assignment.push(bed_assignment)
                }
            }

            // intermediate spatial format (ISF)
            if content_description & 2 != 0 {
                let intermediate_spatial_format_idx = reader.get_n::<u8>(3)?;
                prog.num_isf_objects = ISF_COUNT_LIST[intermediate_spatial_format_idx as usize];
            }

            // object(s) with room-anchored or screen-anchored coordinates
            if content_description & 4 != 0 {
                let mut num_dynamic_objects = reader.get_n::<u8>(5)?;
                if num_dynamic_objects == 31 {
                    num_dynamic_objects += reader.get_n::<u8>(7)?;
                };

                prog.num_dynamic_objects = num_dynamic_objects as usize + 1;
            }

            // reserved
            if content_description & 8 != 0 {
                let reserved_data_size = (reader.get_n::<u32>(4)? + 1) << 3;
                reader.skip_n(reserved_data_size)?;
            }
        };

        for &a in prog.bed_assignment.iter() {
            prog.num_bed_objects += a.count_beds();
        }

        Ok(prog)
    }
}

#[derive(Clone, Debug, Default)]
#[repr(C)]
pub struct ObjectAudioMetadataPayload {
    pub evo_sample_offset: u64,
    pub oamd_version: u8,
    pub object_count: usize,
    pub program_assignment: ProgramAssignment,
    pub b_alternate_object_data_present: bool,

    pub object_element: Option<ObjectElement>,
    pub trim_element: Option<TrimElement>,
    pub extended_object_element: Option<ExtendedObjectElement>,
    pub headphone_element: Option<HeadphoneElement>,
    pub object_description_element: Option<ObjectDescriptionElement>,
    pub bed_object_element: Option<BedObjectElement>,
    pub oa_element_md: Vec<OAElementMD>,
}

impl ObjectAudioMetadataPayload {
    pub fn read(bytes: &[u8]) -> Result<Self> {
        Self::read_with(bytes, &mut OAMDParserState::default())
    }

    /// [`Self::read`], each object's block list taken from `spare` while it has one (its
    /// room kept, its blocks those read here): the same payload, without making the lists
    /// again. What [`Self::give_back`] returns goes on to the next read.
    pub fn read_reusing(bytes: &[u8], spare: &mut Vec<ObjectData>) -> Result<Self> {
        let state = &mut OAMDParserState { spare: std::mem::take(spare), ..OAMDParserState::default() };
        let read = Self::read_with(bytes, state);
        *spare = std::mem::take(&mut state.spare);
        read
    }

    /// The most block lists [`Self::give_back`] keeps: a payload's most objects (5 + 7 bits, plus one).
    pub const SPARE_MOST: usize = 159;

    /// The objects' block lists of a payload done with, to `spare` for [`Self::read_reusing`].
    pub fn give_back(self, spare: &mut Vec<ObjectData>) {
        if let Some(e) = self.object_element {
            let room = Self::SPARE_MOST.saturating_sub(spare.len());
            spare.extend(e.object_data.into_iter().take(room));
        }
    }

    fn read_with(bytes: &[u8], state: &mut OAMDParserState) -> Result<Self> {
        let reader = &mut SliceReader::new(bytes);

        let mut oamd_version = reader.get_n::<u8>(2)?;

        if oamd_version == 3 {
            oamd_version += reader.get_n::<u8>(3)?;
        }

        // Field layout below is only defined for version 0.
        if oamd_version != 0 {
            bail!("unsupported OAMD version {oamd_version}");
        }

        let mut object_count_bits = reader.get_n::<u8>(5)?;

        if object_count_bits == 31 {
            object_count_bits += reader.get_n::<u8>(7)?;
        }

        let object_count = (object_count_bits + 1) as usize;
        state.object_count = object_count;

        state.program_assignment = ProgramAssignment::read(state, reader)?;

        let b_alternate_object_data_present = reader.get()?;
        state.b_alternate_object_data_present = b_alternate_object_data_present;

        let mut oa_element_count = reader.get_n::<u8>(4)?;
        if oa_element_count == 15 {
            oa_element_count += reader.get_n::<u8>(5)?;
        }

        let oa_element_md = (0..oa_element_count)
            .map(|_| OAElementMD::read(state, reader))
            .collect::<Result<Vec<_>>>()?;

        if let Some((start, end)) = state.deferred_extended.take()
            && state.object_element.is_some()
        {
            let reader = &mut SliceReader::new(bytes);
            reader.skip_n(start as u32)?;
            reader.replace_limit(end);
            state.extended_object_element = Some(ExtendedObjectElement::read(state, reader)?);
        }

        if let (Some(object), Some(extended)) =
            (&state.object_element, &state.extended_object_element)
        {
            let blocks = object.md_update_info.num_obj_info_blocks;
            ensure!(
                extended
                    .object_div_block
                    .iter()
                    .map(Vec::len)
                    .chain(extended.ext_prec_pos_block.iter().map(Vec::len))
                    .all(|len| len == blocks),
                "extended metadata block counts do not match the object metadata"
            );
        }

        let payload = Self {
            evo_sample_offset: 0,
            oamd_version,
            object_count,
            // the state is this read's own: its elements are the payload's
            program_assignment: std::mem::take(&mut state.program_assignment),
            b_alternate_object_data_present,
            object_element: state.object_element.take(),
            trim_element: state.trim_element.take(),
            extended_object_element: state.extended_object_element.take(),
            headphone_element: state.headphone_element.take(),
            object_description_element: state.object_description_element.take(),
            bed_object_element: state.bed_object_element.take(),
            oa_element_md,
        };

        Ok(payload)
    }

    pub fn get_damf_pos(&self) -> Vec<Vec<[f64; 3]>> {
        let mut damf_pos = vec![vec![]; self.object_count];

        if let Some(object_element) = &self.object_element {
            for (object_index, object_data) in object_element.object_data.iter().enumerate() {
                for block in object_data {
                    damf_pos[object_index].push(block.object_render_info.pos3d);
                }
            }
        }

        if let Some(extended_object_element) = &self.extended_object_element {
            for (object_index, object) in extended_object_element
                .ext_prec_pos_block
                .iter()
                .enumerate()
            {
                let pos3d_object = &mut damf_pos[object_index];
                for (block_index, block) in object.iter().enumerate() {
                    let pos3d = &mut pos3d_object[block_index];

                    pos3d[0] += block.ext_prec_pos3d_x;
                    pos3d[1] += block.ext_prec_pos3d_y;
                    pos3d[2] += block.ext_prec_pos3d_z;
                }
            }
        }

        damf_pos.iter_mut().for_each(|pos3d_object| {
            pos3d_object.iter_mut().for_each(|pos3d| {
                pos3d[0] = (pos3d[0].clamp(0.0, 1.0) - 0.5) * 2.0;
                pos3d[1] = (0.5 - pos3d[1].clamp(0.0, 1.0)) * 2.0;
                pos3d[2] = pos3d[2].clamp(-1.0, 1.0);
            })
        });

        damf_pos
    }
}

#[derive(Clone, Debug, Default)]
#[repr(C)]
pub struct OAElementMD {
    pub oa_element_id_idx: u8,
    pub alternate_object_data_id_idx: Option<u8>,
    pub b_discard_unknown_element: bool,
    // pub reserved_data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
#[repr(u8)]
pub enum OAElementType {
    Object = 1,
    Trim = 2,
    Headphone = 3,
    ObjectDescription = 4,
    ExtendObject = 5,
    BedObject = 6,
    Reserved(u8),
}

impl OAElementType {
    pub fn from_u8(n: u8) -> Self {
        match n {
            1 => Self::Object,
            2 => Self::Trim,
            3 => Self::Headphone,
            4 => Self::ObjectDescription,
            5 => Self::ExtendObject,
            6 => Self::BedObject,
            _ => Self::Reserved(n),
        }
    }
}

impl OAElementMD {
    fn read(state: &mut OAMDParserState, reader: &mut SliceReader) -> Result<Self> {
        let mut md = OAElementMD {
            oa_element_id_idx: reader.get_n::<u8>(4)?,
            ..Default::default()
        };

        let oa_element_size_bits = reader.get_variable_bits_max(4, 4)? as u64;
        let oa_element_size = (oa_element_size_bits + 1) << 3;

        let pos_start = reader.position()?;
        let truncated = oa_element_size > reader.available()?;
        let pos_end = if truncated {
            warn!("Truncated oa_element_md with id {}", md.oa_element_id_idx);
            pos_start + reader.available()?
        } else {
            pos_start + oa_element_size
        };
        let payload_end = reader.replace_limit(pos_end);

        if state.b_alternate_object_data_present {
            md.alternate_object_data_id_idx = Some(reader.get_n::<u8>(4)?);
        }

        md.b_discard_unknown_element = reader.get()?;

        // only the default alternate data (id 0) is defined (TS 103 420 table
        // 27): another is skipped by its size, never taken for the default
        let alternate = md.alternate_object_data_id_idx.is_some_and(|alt| alt != 0);
        let kind = if alternate {
            OAElementType::Reserved(md.oa_element_id_idx)
        } else {
            OAElementType::from_u8(md.oa_element_id_idx)
        };

        match kind {
            OAElementType::Object => {
                // Encoders are seen to declare a short size at a seamless branch.
                reader.replace_limit(payload_end);
                let object_element = ObjectElement::read(state, reader)?;
                state.object_element = Some(object_element);
            }
            OAElementType::Trim => {
                let trim_element = TrimElement::read(state, reader)?;
                state.trim_element = Some(trim_element);
            }
            // it describes the object element's objects and blocks: one that
            // comes first is read after it
            OAElementType::ExtendObject if state.object_element.is_none() => {
                state.deferred_extended = Some((reader.position()?, pos_end));
            }
            OAElementType::ExtendObject => {
                let extended_object_element = ExtendedObjectElement::read(state, reader)?;
                state.extended_object_element = Some(extended_object_element);
            }
            OAElementType::Headphone => {
                state.headphone_element = Some(HeadphoneElement::read(state, reader)?);
            }
            OAElementType::BedObject => {
                if truncated {
                    warn!("Skipping truncated bed object element");
                } else if state.bed_object_element.is_some() {
                    warn!("Duplicate bed object element, keeping the first");
                } else {
                    match BedObjectElement::read(&state.program_assignment, reader, pos_end) {
                        Ok(element) => state.bed_object_element = Some(element),
                        Err(e) => warn!("Skipping malformed bed object element: {e}"),
                    }
                }
            }
            OAElementType::ObjectDescription => {
                state.object_description_element =
                    Some(ObjectDescriptionElement::read(state, reader)?);
            }
            _ if alternate => {}
            _ => {
                warn!(
                    "Unimplemented oa_element_md type {} with size={oa_element_size}, pos_end={pos_end}, please submit a sample",
                    md.oa_element_id_idx
                )
            }
        }

        // Padding
        let pos_current = reader.position()?;
        if pos_end > pos_current {
            reader.skip_n((pos_end - pos_current) as u32)?;
        }
        reader.replace_limit(payload_end);

        trace!(
            "OAMD Element ID: {}, size: {}, start: {}, expected_end: {}, actual_end: {}",
            md.oa_element_id_idx, oa_element_size, pos_start, pos_end, pos_current
        );

        Ok(md)
    }
}

pub type ObjectData = Vec<ObjectInfoBlock>;

#[derive(Clone, Debug)]
#[repr(C)]
pub struct ObjectElement {
    pub md_update_info: MDUpdateInfo,
    pub b_reserved_data_not_present: bool,
    pub reserved_data: u8,
    pub object_data: Vec<ObjectData>,
}

impl Default for ObjectElement {
    fn default() -> Self {
        Self {
            md_update_info: MDUpdateInfo::default(),
            b_reserved_data_not_present: false,
            reserved_data: 32, // TODO: investigate
            object_data: Vec::new(),
        }
    }
}

impl ObjectElement {
    fn read(state: &mut OAMDParserState, reader: &mut SliceReader) -> Result<Self> {
        let mut element = Self {
            md_update_info: MDUpdateInfo::read(reader)?,
            b_reserved_data_not_present: reader.get()?,
            object_data: Vec::with_capacity(state.object_count),
            ..Default::default()
        };

        if !element.b_reserved_data_not_present {
            element.reserved_data = reader.get_n::<u8>(5)?;
        }

        let block_count = element.md_update_info.num_obj_info_blocks;

        for object_index in 0..state.object_count {
            let mut object_data = match state.spare.pop() {
                Some(mut v) => {
                    v.clear();
                    v.reserve(block_count);
                    v
                }
                None => ObjectData::with_capacity(block_count),
            };

            for block_index in 0..block_count {
                object_data.push(ObjectInfoBlock::read(
                    state,
                    reader,
                    object_index,
                    block_index,
                )?);
            }
            element.object_data.push(object_data);
        }

        Ok(element)
    }
}

#[derive(Clone, Debug, Default)]
#[repr(C)]
pub struct MDUpdateInfo {
    pub sample_offset: usize,
    pub num_obj_info_blocks: usize,
    pub block_update_info: Vec<BlockUpdateInfo>,
}

impl MDUpdateInfo {
    pub(crate) fn read(reader: &mut SliceReader) -> Result<Self> {
        // sample_offset_code
        let sample_offset = match reader.get_n::<u8>(2)? {
            0 => 0,
            // sample_offset_idx
            1 => match reader.get_n::<u8>(2)? {
                0 => 8,
                1 => 16,
                2 => 18,
                3 => 24,
                _ => unreachable!(),
            },
            // sample_offset_bits
            2 => reader.get_n::<u8>(5)? as usize,
            // 3 is reserved, and a corrupt stream can code it
            code => bail!("reserved sample_offset_code {code}"),
        };

        let num_obj_info_blocks = (reader.get_n::<u8>(3)? + 1) as usize;

        let mut info = Self {
            sample_offset,
            num_obj_info_blocks,
            block_update_info: Vec::with_capacity(num_obj_info_blocks),
        };

        for _block in 0..num_obj_info_blocks {
            info.block_update_info.push(BlockUpdateInfo::read(reader)?);
        }

        Ok(info)
    }
}

#[derive(Clone, Debug, Default)]
#[repr(C)]
pub struct BlockUpdateInfo {
    pub block_offset_factor_bits: u8,
    pub ramp_duration_code: u8,
    pub ramp_duration: u16,
}

impl BlockUpdateInfo {
    pub const RAMP_DURATION_LIST: [u16; 16] = [
        32, 64, 128, 256, 320, 480, 1000, 1001, 1024, 1600, 1601, 1602, 1920, 2000, 2002, 2048,
    ];

    pub(crate) fn read(reader: &mut SliceReader) -> Result<Self> {
        let mut info = Self {
            block_offset_factor_bits: reader.get_n(6)?,
            ramp_duration_code: reader.get_n(2)?,
            ..Default::default()
        };

        info.ramp_duration = match info.ramp_duration_code {
            0 => 0,
            1 => 512,
            2 => 1536,
            3 => {
                // b_use_ramp_duration_idx
                if reader.get()? {
                    // ramp_duration_idx, four bits, so it cannot leave the table
                    Self::RAMP_DURATION_LIST[reader.get_n::<u8>(4)? as usize]
                } else {
                    // ramp_duration_bits
                    reader.get_n(11)?
                }
            }
            _ => unreachable!(),
        };

        Ok(info)
    }
}

#[derive(Clone, Debug, Default)]
#[repr(C)]
pub struct ObjectInfoBlock {
    pub b_object_not_active: bool,
    pub object_basic_info: ObjectBasicInfo,
    pub b_object_in_bed_or_isf: bool,
    pub object_render_info: ObjectRenderInfo,
}

impl ObjectInfoBlock {
    fn read(
        state: &mut OAMDParserState,
        reader: &mut SliceReader,
        object_index: usize,
        block_index: usize,
    ) -> Result<Self> {
        let mut info = Self {
            b_object_not_active: reader.get()?,
            ..Default::default()
        };

        let object_basic_info_status_idx = if info.b_object_not_active {
            0
        } else if block_index == 0 {
            1
        } else {
            reader.get_n::<u8>(2)?
        };

        let prev_object_basic_info = if block_index == 0 {
            ObjectBasicInfo::default()
        } else {
            state.prev_object_basic_info.clone()
        };

        info.object_basic_info = match object_basic_info_status_idx {
            0 => ObjectBasicInfo::default(),
            1 | 3 => ObjectBasicInfo::read(
                &prev_object_basic_info,
                state,
                reader,
                object_index,
                block_index,
                object_basic_info_status_idx,
            )?,
            _ => prev_object_basic_info,
        };

        state.prev_object_basic_info = info.object_basic_info.clone();
        // Whatever the block ended up with is what the next object's `object_gain_idx` 3
        // takes, an inactive object's -inf and a reused gain included.
        state.prev_object_gain[block_index] = info.object_basic_info.object_gain;

        info.b_object_in_bed_or_isf = object_index < state.program_assignment.beds_or_isf_count();

        let object_render_info_status_idx = if info.b_object_not_active {
            0
        } else if !info.b_object_in_bed_or_isf {
            if block_index == 0 {
                1
            } else {
                reader.get_n(2)?
            }
        } else {
            0
        };

        let prev_object_render_info = if block_index == 0 {
            ObjectRenderInfo::default()
        } else {
            state.prev_object_render_info.clone()
        };

        info.object_render_info = match object_render_info_status_idx {
            0 => ObjectRenderInfo::default(),
            1 | 3 => ObjectRenderInfo::read(
                &prev_object_render_info,
                reader,
                object_render_info_status_idx,
                block_index,
            )?,
            _ => prev_object_render_info,
        };

        state.prev_object_render_info = info.object_render_info.clone();

        // b_additional_table_data_exists
        if reader.get()? {
            // additional_table_data_size_bits
            let additional_table_data_size = (reader.get_n::<u32>(4)? + 1) << 3;
            reader.skip_n(additional_table_data_size)?;
        }

        Ok(info)
    }
}

#[derive(Clone, Debug)]
#[repr(C)]
pub struct ObjectBasicInfo {
    pub object_gain: i8,
    pub object_priority: f64,
}

impl Default for ObjectBasicInfo {
    fn default() -> Self {
        Self {
            object_gain: GAIN_MINUS_INFINITY,
            object_priority: 0.0,
        }
    }
}

impl ObjectBasicInfo {
    pub fn gain_string(&self) -> String {
        match self.object_gain {
            GAIN_MINUS_INFINITY => "-inf".to_string(),
            _ => format!("{}", self.object_gain),
        }
    }

    fn read(
        prev: &Self,
        state: &mut OAMDParserState,
        reader: &mut SliceReader,
        object_index: usize,
        block_index: usize,
        object_basic_info_status_idx: u8,
    ) -> Result<Self> {
        let mut basic = prev.clone();

        let obj_basic_info_bits = if object_basic_info_status_idx == 1 {
            3u8
        } else {
            reader.get_n(2)?
        };

        if obj_basic_info_bits & 2 != 0 {
            let prev_object_gain = if object_index == 0 {
                0
            } else {
                state.prev_object_gain[block_index]
            };

            // object_gain_idx
            basic.object_gain = match reader.get_n::<u8>(2)? {
                0 => 0,
                1 => GAIN_MINUS_INFINITY,
                2 => {
                    let object_gain_idx = reader.get_n::<u8>(6)?;

                    if object_gain_idx <= 14 {
                        15 - object_gain_idx as i8
                    } else {
                        14 - object_gain_idx as i8
                    }
                }
                3 => prev_object_gain,
                _ => unreachable!(),
            };
        }

        if obj_basic_info_bits & 1 != 0 {
            // b_default_object_priority
            basic.object_priority = if reader.get()? {
                1.0
            } else {
                reader.get_n::<u8>(5)? as f64 / 32.0
            }
        }

        Ok(basic)
    }
}

#[derive(Clone, Debug)]
#[repr(C)]
pub struct ObjectRenderInfo {
    pub b_differential_position_specified: bool,
    pub pos3d: [f64; 3],
    pub b_object_distance_specified: bool,
    /// Distance factor, resolved from [`DISTANCE_FACTORS`] at parse time. It moves
    /// the object out along the ray from the room centre through its position, 1
    /// being the room boundary. `None` when unspecified, `f64::INFINITY` for
    /// objects at infinity.
    pub distance_factor: Option<f64>,
    pub zone_constraints_idx: u8,
    pub b_enable_elevation: bool,
    pub object_size: [f64; 3],
    pub b_object_use_screen_ref: bool,
    pub screen_factor: f64,
    pub depth_factor: f64,
    pub b_object_snap: bool,
}

impl Default for ObjectRenderInfo {
    fn default() -> Self {
        Self {
            b_differential_position_specified: false,
            pos3d: [0.5, 0.5, 0.0],
            b_object_distance_specified: false,
            distance_factor: None,
            zone_constraints_idx: 0,
            b_enable_elevation: true,
            object_size: [0.0, 0.0, 0.0],
            b_object_use_screen_ref: false,
            screen_factor: 0.0,
            depth_factor: 0.25,
            b_object_snap: false,
        }
    }
}

impl ObjectRenderInfo {
    fn read(
        prev: &Self,
        reader: &mut SliceReader,
        object_render_info_status_idx: u8,
        block_index: usize,
    ) -> Result<Self> {
        let mut render = prev.clone();
        let object_render_info_bits = if object_render_info_status_idx == 1 {
            15
        } else {
            reader.get_n::<u8>(4)?
        };

        if object_render_info_bits & 1 != 0 {
            render.b_differential_position_specified = if block_index == 0 {
                false
            } else {
                reader.get()?
            };

            let [x, y, z] = if render.b_differential_position_specified {
                let (prev_x, prev_y, prev_z) = (prev.pos3d[0], prev.pos3d[1], prev.pos3d[2]);

                let x = prev_x + reader.get_s::<i8>(3)? as f64 / 62.0;
                let y = prev_y + reader.get_s::<i8>(3)? as f64 / 62.0;
                let z = prev_z + reader.get_s::<i8>(3)? as f64 / 15.0;

                [x, y, z]
            } else {
                let x = reader.get_n::<u64>(6)? as f64 / 62.0;
                let y = reader.get_n::<u64>(6)? as f64 / 62.0;

                let sign_z = if reader.get()? { 1.0 } else { -1.0 };
                let z = reader.get_n::<u64>(4)? as f64 / 15.0 * sign_z;

                [x, y, z]
            };

            // Each coordinate is a code clamped to its own range, and it is the clamped code
            // the next block's differential applies to.
            render.pos3d = [x.clamp(0.0, 1.0), y.clamp(0.0, 1.0), z.clamp(-1.0, 1.0)];

            render.b_object_distance_specified = reader.get()?;

            render.distance_factor = if render.b_object_distance_specified {
                // b_object_at_infinity
                if reader.get()? {
                    Some(f64::INFINITY)
                } else {
                    let idx = reader.get_n::<u8>(4)? as usize;
                    Some(DISTANCE_FACTORS[idx])
                }
            } else {
                None
            };
        }

        if object_render_info_bits & 2 != 0 {
            // 7 is not a zone constraint; it is read and stored as 0.
            render.zone_constraints_idx = match reader.get_n(3)? {
                7 => 0,
                idx => idx,
            };
            render.b_enable_elevation = reader.get()?;
        }

        if object_render_info_bits & 4 != 0 {
            // object_size_idx
            render.object_size = match reader.get_n::<u8>(2)? {
                1 => {
                    let object_size = reader.get_n::<u8>(5)? as f64 / 31.0;
                    [object_size; 3]
                }
                2 => {
                    // seems not allowed in Atmos
                    let width = reader.get_n::<u8>(5)? as f64 / 31.0;
                    let depth = reader.get_n::<u8>(5)? as f64 / 31.0;
                    let height = reader.get_n::<u8>(5)? as f64 / 31.0;
                    [width, depth, height]
                }
                // 3 => // reserved
                _ => [0.0; 3],
            };
        }

        if object_render_info_bits & 8 != 0 {
            render.b_object_use_screen_ref = reader.get()?;

            if render.b_object_use_screen_ref {
                render.screen_factor = (reader.get_n::<u8>(3)? + 1) as f64 / 8.0;
                render.depth_factor = DEPTH_FACTORS[reader.get_n::<u8>(2)? as usize];
            } else {
                render.screen_factor = 0.0
            }
        }

        render.b_object_snap = reader.get()?;

        Ok(render)
    }
}

pub const NUM_TRIM_CONFIGS: usize = 9;

/// Maps a 2-bit depth_factor_idx to the exponent of the screen anchoring depth curve.
pub const DEPTH_FACTORS: [f64; 4] = [0.25, 0.5, 1.0, 2.0];

/// Maps a 4-bit distance_factor_idx to the distance factor, a ratio and not a length.
#[rustfmt::skip]
pub const DISTANCE_FACTORS: [f64; 16] = [
    1.1, 1.3, 1.6, 2.0, 2.5, 3.2, 4.0, 5.0, 6.3, 7.9, 10.0, 12.6, 15.8, 20.0, 25.1, 50.1,
];

#[rustfmt::skip]
pub const TRIM_LUT: [f64; 16] = [
    6.0, 3.0, 1.5, 0.75, -0.75, -1.5, -3.0, -4.5, -6.0, -7.5, -9.0, -10.5, -12.0, -13.5, -15.0, -36.0,
];

// TODO: TrimElement & ExtendObjectElement
/// One object's headphone rendering intent at one block, from `oa_element_id` 3.
#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub struct HeadphoneBlock {
    /// 0, 1 or 2. Values above 2 are not defined and are read as 2.
    pub hp_render_mode: u8,
    pub hp_head_track_disable: bool,
}

/// Headphone element, `oa_element_id` 3.
///
/// Four modes: three state one rendering intent for the whole payload, and the fourth
/// codes it per object and block. A mode above 3 is not defined and reads nothing further,
/// leaving the element empty.
#[derive(Clone, Debug, Default)]
#[repr(C)]
pub struct HeadphoneElement {
    pub hp_mode: u8,
    pub num_obj_info_blocks: usize,
    /// Indexed by object, then by block. Empty where the mode defines nothing.
    pub headphone_data: Vec<Vec<HeadphoneBlock>>,
}

impl HeadphoneElement {
    fn read(state: &mut OAMDParserState, reader: &mut SliceReader) -> Result<Self> {
        let mut element = Self {
            hp_mode: reader.get_n(3)?,
            num_obj_info_blocks: reader.get_n::<u8>(3)? as usize + 1,
            ..Default::default()
        };

        let (objects, blocks) = (state.object_count, element.num_obj_info_blocks);

        // A mode this does not define reads nothing more, and the element carries no
        // rendering intent rather than a guessed one.
        let (mode, head_track_disable) = match element.hp_mode {
            0 => (0, true),
            1 | 2 => (element.hp_mode, reader.get()?),
            3 => {
                element.headphone_data = Self::read_per_object(state, reader, blocks)?;
                return Ok(element);
            }
            _ => return Ok(element),
        };

        element.headphone_data = vec![
            vec![
                HeadphoneBlock {
                    hp_render_mode: mode,
                    hp_head_track_disable: head_track_disable,
                };
                blocks
            ];
            objects
        ];

        Ok(element)
    }

    /// Mode 3 codes every object, except that a run of consecutive ISF objects is coded
    /// once and repeated: the objects of one ISF group share a rendering intent.
    fn read_per_object(
        state: &mut OAMDParserState,
        reader: &mut SliceReader,
        blocks: usize,
    ) -> Result<Vec<Vec<HeadphoneBlock>>> {
        let prog = &state.program_assignment;
        let isf = prog.num_bed_objects..prog.num_bed_objects + prog.num_isf_objects;

        let mut data: Vec<Vec<HeadphoneBlock>> = Vec::with_capacity(state.object_count);

        for object_index in 0..state.object_count {
            if isf.contains(&object_index)
                && object_index != isf.start
                && let Some(first) = data.get(isf.start).cloned()
            {
                data.push(first);
                continue;
            }

            let mut object = Vec::with_capacity(blocks);
            for _ in 0..blocks {
                object.push(HeadphoneBlock {
                    hp_render_mode: reader.get_n::<u8>(2)?.min(2),
                    hp_head_track_disable: reader.get()?,
                });
            }
            data.push(object);
        }

        Ok(data)
    }
}

/// Object description element, `oa_element_id` 4, which says which objects are dialogue.
#[derive(Clone, Debug, Default)]
#[repr(C)]
pub struct ObjectDescriptionElement {
    pub num_obj_info_blocks: usize,
    pub b_present: bool,
    pub sub_mode: u8,
    /// Indexed by object, then by block. Empty where the element states nothing.
    pub object_dialog_indication: Vec<Vec<u8>>,
}

impl ObjectDescriptionElement {
    /// The 2-bit code of sub-mode 1 is not the indication itself.
    const DIALOG_MAP: [u8; 4] = [2, 1, 3, 0];

    fn read(state: &mut OAMDParserState, reader: &mut SliceReader) -> Result<Self> {
        let mut element = Self {
            num_obj_info_blocks: reader.get_n::<u8>(3)? as usize + 1,
            b_present: reader.get()?,
            ..Default::default()
        };

        if !element.b_present {
            return Ok(element);
        }

        element.sub_mode = reader.get_n(2)?;
        let (objects, blocks) = (state.object_count, element.num_obj_info_blocks);

        match element.sub_mode {
            0 => {
                element.object_dialog_indication = Self::per_object(
                    objects,
                    blocks,
                    |r| Ok(if r.get()? { 1 } else { 2 }),
                    reader,
                )?;
            }
            1 => {
                let b_extra = reader.get()?;
                element.object_dialog_indication = Self::per_object(
                    objects,
                    blocks,
                    |r| {
                        let code = r.get_n::<u8>(2)? as usize;
                        // Only that one code carries the five further bits, whose meaning is
                        // not stated anywhere this was read from.
                        if code == 2 && b_extra {
                            r.skip_n(5)?;
                        }
                        Ok(Self::DIALOG_MAP[code])
                    },
                    reader,
                )?;
            }
            // Reserved data rather than indications, so every object reads as 0.
            _ => {
                let mut size = reader.get_n::<u32>(5)? + 1;
                if reader.get()? {
                    size += reader.get_variable_bits_max(2, 3)?;
                }

                element.object_dialog_indication = vec![vec![0; blocks]; objects];
                reader.skip_n(size * 8)?;
            }
        }

        Ok(element)
    }

    fn per_object(
        objects: usize,
        blocks: usize,
        mut one: impl FnMut(&mut SliceReader) -> Result<u8>,
        reader: &mut SliceReader,
    ) -> Result<Vec<Vec<u8>>> {
        (0..objects)
            .map(|_| (0..blocks).map(|_| one(reader)).collect())
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DownmixRoute {
    /// 0=front, 1=side, 2=rear surround (only for the three-way tool).
    pub destination: u8,
    pub gain_code: u8,
}

/// Bed object element, `oa_element_id` 6, which says how a bed folds down to fewer outputs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct BedObjectElement {
    pub is_channels: bool,
    /// Top front, top back, top pair, back pair, wides and LFE, derived from the
    /// program assignment rather than read from the element.
    pub presence: [bool; 6],
    /// Center and surround gain codes.
    pub loro: Option<[u8; 2]>,
    pub ltrt: Option<[u8; 2]>,
    pub preferred_downmix: Option<u8>,
    pub lfe_gain: Option<u8>,
    pub custom_downmix: bool,
    pub wide_to_front: Option<u8>,
    pub back4_to_back2: Option<u8>,
    /// The top pair, top back and top front routes, in that order.
    pub to_7_1: [Option<DownmixRoute>; 3],
    pub to_5_1: [Option<DownmixRoute>; 3],
    pub top4_to_top2: Option<u8>,
}

impl BedObjectElement {
    fn read(program: &ProgramAssignment, reader: &mut SliceReader, end: u64) -> Result<Self> {
        let mask = program.bed_assignment.iter().fold(0u32, |mask, bed| {
            bed.0
                .iter()
                .enumerate()
                .fold(mask, |m, (i, &on)| m | ((on as u32) << i))
        });
        let mut element = Self {
            presence: [0x300, 0x3000, 0xc00, 0xc0, 0xc000, 0x10008].map(|m| mask & m != 0),
            ..Self::default()
        };
        let mut read = |n: u32| -> Result<u8> {
            ensure!(
                reader.position()? + n as u64 <= end,
                "bed object field crosses the element boundary"
            );
            Ok(reader.get_n::<u8>(n)?)
        };
        element.is_channels = read(1)? != 0;
        if !element.is_channels {
            return Ok(element);
        }
        if read(1)? != 0 {
            element.loro = Some([read(3)?, read(3)?]);
        }
        if read(1)? != 0 {
            element.ltrt = Some([read(3)?, read(3)?]);
        }
        // The surround code has two reserved values, unlike the center code.
        for gains in [element.loro, element.ltrt].into_iter().flatten() {
            if gains[1] < 2 {
                warn!("Reserved bed object surround gain code {}", gains[1]);
            }
        }
        if element.loro.is_some() || element.ltrt.is_some() {
            element.preferred_downmix = Some(read(2)?);
        }
        if element.presence[5] && read(1)? != 0 {
            element.lfe_gain = Some(read(5)?);
        }
        element.custom_downmix = read(1)? != 0;
        if !element.custom_downmix {
            return Ok(element);
        }
        if element.presence[4] && read(1)? != 0 {
            element.wide_to_front = Some(read(3)?);
        }
        if element.presence[3] && read(1)? != 0 {
            element.back4_to_back2 = Some(read(3)?);
        }
        for (i, p) in [2, 1, 0].into_iter().enumerate() {
            if !element.presence[p] {
                continue;
            }
            if read(1)? != 0 {
                let destination = if read(1)? != 0 {
                    0
                } else if read(1)? != 0 {
                    1
                } else {
                    2
                };
                element.to_7_1[i] = Some(DownmixRoute {
                    destination,
                    gain_code: read(3)?,
                });
            }
            if read(1)? != 0 {
                let destination = if read(1)? != 0 { 0 } else { 1 };
                element.to_5_1[i] = Some(DownmixRoute {
                    destination,
                    gain_code: read(3)?,
                });
            }
        }
        if (element.presence[0] || element.presence[1]) && read(1)? != 0 {
            element.top4_to_top2 = Some(read(3)?);
        }
        Ok(element)
    }
}

#[derive(Clone, Debug, Default)]
#[repr(C)]
pub struct TrimElement {
    pub warp_mode: u8,
    pub reserved: u8,
    pub global_trim_mode: u8,
    pub trims: [Option<Trim>; NUM_TRIM_CONFIGS],
    pub b_disable_trim_per_obj: bool,
    pub b_disable_trim: Vec<bool>,
}

#[derive(Clone, Debug)]
#[repr(C)]
pub struct Trim {
    pub b_default_trim: bool,
    pub b_disable_trim: bool,

    pub trim_centre: Option<f64>,
    pub trim_surround: Option<f64>,
    pub trim_height: Option<f64>,
    pub bal3d_y_tb: Option<f64>,
    pub bal3d_y_lis: Option<f64>,
}

impl Default for Trim {
    fn default() -> Trim {
        Trim {
            b_default_trim: true,
            b_disable_trim: false,
            trim_centre: None,
            trim_surround: None,
            trim_height: None,
            bal3d_y_tb: None,
            bal3d_y_lis: None,
        }
    }
}

impl TrimElement {
    fn read(state: &OAMDParserState, reader: &mut SliceReader) -> Result<Self> {
        let mut element = Self {
            warp_mode: reader.get_n(2)?,
            reserved: reader.get_n(2)?,
            global_trim_mode: reader.get_n(2)?,
            ..Default::default()
        };

        if element.global_trim_mode == 2 {
            for trim in &mut element.trims {
                let mut t = Trim {
                    b_default_trim: reader.get()?,
                    ..Default::default()
                };

                if t.b_default_trim {
                    // Renderer derives this trim itself. Distinct from "disabled" and
                    // from "element absent", so record it rather than leaving it None.
                    *trim = Some(t);
                    continue;
                }

                t.b_disable_trim = reader.get()?;
                if !t.b_disable_trim {
                    let trim_balance_presence = reader.get_n::<u8>(5)?;

                    if trim_balance_presence & 0x1 != 0 {
                        t.trim_centre = Some(TRIM_LUT[reader.get_n::<u8>(4)? as usize]);
                    }

                    if trim_balance_presence & 0x2 != 0 {
                        t.trim_surround = Some(TRIM_LUT[reader.get_n::<u8>(4)? as usize]);
                    }

                    if trim_balance_presence & 0x4 != 0 {
                        t.trim_height = Some(TRIM_LUT[reader.get_n::<u8>(4)? as usize]);
                    }

                    if trim_balance_presence & 0x8 != 0 {
                        let sign = if reader.get()? { 1.0 } else { -1.0 };
                        t.bal3d_y_tb = Some((reader.get_n::<u8>(4)? + 1) as f64 / 16.0 * sign);
                    }

                    if trim_balance_presence & 0x10 != 0 {
                        let sign = if reader.get()? { 1.0 } else { -1.0 };
                        t.bal3d_y_lis = Some((reader.get_n::<u8>(4)? + 1) as f64 / 16.0 * sign);
                    }
                }

                *trim = Some(t)
            }
        }

        element.b_disable_trim_per_obj = reader.get()?;
        if element.b_disable_trim_per_obj {
            for _ in 0..state.object_count {
                element.b_disable_trim.push(reader.get()?);
            }
        }

        Ok(element)
    }
}

#[derive(Clone, Debug, Default)]
#[repr(C)]
pub struct ExtendedObjectElement {
    pub b_obj_div_block: bool,
    pub object_div_block: Vec<Vec<ObjectDivergenceBlock>>,

    pub b_ext_prec_pos_block: bool,
    pub ext_prec_pos_block: Vec<Vec<ExtendedPrecisionPositionBlock>>,
}

impl ExtendedObjectElement {
    fn read(state: &mut OAMDParserState, reader: &mut SliceReader) -> Result<Self> {
        let mut element = Self {
            b_obj_div_block: reader.get()?,
            ..Default::default()
        };

        let object_count = state.object_count;
        let Some(object_element) = &state.object_element else {
            return Ok(element);
        };

        let block_count = object_element.md_update_info.num_obj_info_blocks;

        if element.b_obj_div_block {
            let mut obj_blk = Vec::with_capacity(object_count);

            for (object_index, object_data) in object_element.object_data[..object_count]
                .iter()
                .enumerate()
            {
                let mut blk_blk = Vec::with_capacity(block_count);

                for (block_index, object_info_block) in object_data.iter().enumerate() {
                    let mut blk = ObjectDivergenceBlock::default();

                    if !object_info_block.b_object_not_active
                        && !object_info_block.b_object_in_bed_or_isf
                    {
                        blk.b_object_divergence = reader.get()?;

                        if blk.b_object_divergence {
                            // object_div_mode
                            match reader.get_n::<u8>(2)? {
                                0 => {
                                    blk.object_divergence =
                                        // object_div_table
                                        ObjectDivergenceBlock::OBJECT_DIV_TABLE_TABLE
                                            [reader.get_n::<u8>(2)? as usize];
                                }
                                1 => {
                                    if let Some(prev_blk) = blk_blk.last().cloned() {
                                        blk = prev_blk;
                                    } else {
                                        warn!(
                                            "No previous block for object {object_index} block {block_index}"
                                        );
                                    }
                                }
                                3 => {
                                    // reserved mode: its six bits are read and dropped
                                    reader.skip_n(6)?;
                                }
                                _ => {
                                    blk.object_div_code = reader.get_n(6)?;
                                    if let Some(div) = ObjectDivergenceBlock::OBJECT_DIV_CODE_TABLE
                                        [blk.object_div_code as usize]
                                    {
                                        blk.object_divergence = div;
                                    } else {
                                        warn!(
                                            "Invalid object_div_code for object {object_index} block {block_index}"
                                        )
                                    }
                                }
                            }
                        }
                    }

                    blk_blk.push(blk);
                }

                obj_blk.push(blk_blk);
            }

            element.object_div_block = obj_blk;
        }

        element.b_ext_prec_pos_block = reader.get()?;

        if element.b_ext_prec_pos_block {
            let mut pos_blk = Vec::with_capacity(object_count);

            // each object's data has length == block_count
            for object_data in &object_element.object_data[..object_count] {
                let mut blk_blk = Vec::with_capacity(block_count);

                for object_info_block in object_data.iter() {
                    let mut blk = ExtendedPrecisionPositionBlock::default();

                    if !object_info_block.b_object_not_active {
                        // b_ext_prec_pos
                        if !object_info_block.b_object_in_bed_or_isf && reader.get()? {
                            let ext_prec_pos_presence = reader.get_n::<u8>(3)?;

                            if ext_prec_pos_presence & 1 != 0 {
                                blk.ext_prec_pos3d_x =
                                    ExtendedPrecisionPositionBlock::EXT_PREC_POS3D_LUT
                                        [reader.get_n::<u8>(2)? as usize]
                                        / 310.0;
                            }

                            if ext_prec_pos_presence & 2 != 0 {
                                blk.ext_prec_pos3d_y =
                                    ExtendedPrecisionPositionBlock::EXT_PREC_POS3D_LUT
                                        [reader.get_n::<u8>(2)? as usize]
                                        / 310.0;
                            }

                            if ext_prec_pos_presence & 4 != 0 {
                                blk.ext_prec_pos3d_z =
                                    ExtendedPrecisionPositionBlock::EXT_PREC_POS3D_LUT
                                        [reader.get_n::<u8>(2)? as usize]
                                        / 75.0;
                            }
                        }
                    }

                    blk_blk.push(blk);
                }

                pos_blk.push(blk_blk);
            }

            element.ext_prec_pos_block = pos_blk;
        }

        Ok(element)
    }
}

#[derive(Clone, Debug, Default)]
#[repr(C)]
pub struct ObjectDivergenceBlock {
    pub object_divergence: f64,
    pub b_object_divergence: bool,
    pub object_div_mode: u8,
    pub object_div_table: u8,
    pub object_div_code: u8,
}

impl ObjectDivergenceBlock {
    pub const OBJECT_DIV_TABLE_TABLE: [f64; 4] = [0.500755, 0.608529, 0.704833, 1.0]; // 26, 29, 32, 63

    pub const OBJECT_DIV_CODE_TABLE: [Option<f64>; 64] = [
        Some(0.0),      // 0
        Some(0.0),      // 1
        Some(0.004026), // 2
        Some(0.00716),  // 3
        Some(0.012731), // 4
        Some(0.020173), // 5
        Some(0.028485), // 6
        Some(0.04021),  // 7
        Some(0.050582), // 8
        Some(0.063601), // 9
        Some(0.079914), // 10
        Some(0.100299), // 11
        Some(0.125666), // 12
        Some(0.140532), // 13
        Some(0.157027), // 14
        Some(0.175282), // 15
        Some(0.195417), // 16
        Some(0.217536), // 17
        Some(0.241718), // 18
        Some(0.268002), // 19
        Some(0.296377), // 20
        Some(0.326766), // 21
        Some(0.359017), // 22
        Some(0.392895), // 23
        Some(0.428081), // 24
        Some(0.464184), // 25
        Some(0.500755), // 26
        Some(0.537316), // 27
        Some(0.573389), // 28
        Some(0.608529), // 29
        Some(0.642346), // 30
        Some(0.674524), // 31
        Some(0.704833), // 32
        Some(0.733123), // 33
        Some(0.75932),  // 34
        Some(0.783416), // 35
        Some(0.805451), // 36
        Some(0.825506), // 37
        Some(0.843686), // 38
        Some(0.860112), // 39
        Some(0.874914), // 40
        Some(0.888222), // 41
        Some(0.900168), // 42
        Some(0.910875), // 43
        Some(0.920461), // 44
        Some(0.929035), // 45
        Some(0.936698), // 46
        Some(0.943544), // 47
        Some(0.949656), // 48
        Some(0.955112), // 49
        Some(0.95998),  // 50
        Some(0.964322), // 51
        Some(0.968195), // 52
        Some(0.974729), // 53
        Some(0.979923), // 54
        Some(0.98405),  // 55
        Some(0.98733),  // 56
        Some(0.989935), // 57
        Some(0.992874), // 58
        Some(0.994955), // 59
        Some(0.996817), // 60
        Some(0.99821),  // 61
        Some(0.998993), // 62
        Some(1.0),      // 63
    ];
}

#[derive(Clone, Debug, Default)]
#[repr(C)]
pub struct ExtendedPrecisionPositionBlock {
    pub ext_prec_pos3d_x: f64,
    pub ext_prec_pos3d_y: f64,
    pub ext_prec_pos3d_z: f64,
}

impl ExtendedPrecisionPositionBlock {
    pub const EXT_PREC_POS3D_LUT: [f64; 4] = [1.0, 2.0, -1.0, -2.0];
}

#[allow(clippy::upper_case_acronyms)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SpeakerLabels {
    L,
    R,
    C,
    LFE,
    Lss,
    Rss,
    Lrs,
    Rrs,
    Lfh,
    Rfh,
    Lts,
    Rts,
    Lrh,
    Rrh,
    Lw,
    Rw,
    LFE2,
}

impl SpeakerLabels {
    const W: f32 = 42.0 / 62.0;

    #[rustfmt::skip]
    const POSITIONS: [[f32; 3]; 17] = [
        [-1.0,      1.0,      0.0],
        [ 1.0,      1.0,      0.0],
        [ 0.0,      1.0,      0.0],
        [-1.0,      1.0,     -1.0],
        [-1.0,      0.0,      0.0],
        [ 1.0,      0.0,      0.0],
        [-1.0,     -1.0,      0.0],
        [ 1.0,     -1.0,      0.0],
        [-1.0,      1.0,      1.0],
        [ 1.0,      1.0,      1.0],
        [-1.0,      0.0,      1.0],
        [ 1.0,      0.0,      1.0],
        [-1.0,     -1.0,      1.0],
        [ 1.0,     -1.0,      1.0],
        [-1.0,  Self::W,      0.0],
        [ 1.0,  Self::W,      0.0],
        [ 1.0,      1.0,     -1.0],
    ];

    /// In the order the label codes are assigned, so the index is the code.
    pub const ALL: [Self; 17] = [
        Self::L,
        Self::R,
        Self::C,
        Self::LFE,
        Self::Lss,
        Self::Rss,
        Self::Lrs,
        Self::Rrs,
        Self::Lfh,
        Self::Rfh,
        Self::Lts,
        Self::Rts,
        Self::Lrh,
        Self::Rrh,
        Self::Lw,
        Self::Rw,
        Self::LFE2,
    ];

    pub fn from_u8(n: u8) -> Option<Self> {
        Self::ALL.get(n as usize).copied()
    }

    pub fn pos(&self) -> &[f32; 3] {
        &Self::POSITIONS[*self as usize]
    }
}

/// `STD_BED_LIST` is a bit-indexed partition of the speaker labels: bit *n* of a standard bed
/// assignment turns on group *n*. It must cover every label exactly once, because a gap would
/// silently drop a speaker from a bed and an overlap would let two bits fight over one.
#[test]
fn std_bed_list_partitions_the_speaker_labels() {
    let mut seen = vec![0usize; SpeakerLabels::LFE2 as usize + 1];
    for group in STD_BED_LIST {
        for &n in group {
            seen[n] += 1;
        }
    }
    assert!(
        seen.iter().all(|&c| c == 1),
        "each label must appear in exactly one group, got {seen:?}"
    );

    // the groups are pairs in label order, with the three mono speakers alone
    assert_eq!(
        STD_BED_LIST[0],
        &[SpeakerLabels::L as usize, SpeakerLabels::R as usize]
    );
    assert_eq!(STD_BED_LIST[1], &[SpeakerLabels::C as usize]);
    assert_eq!(STD_BED_LIST[2], &[SpeakerLabels::LFE as usize]);
    assert_eq!(STD_BED_LIST[9], &[SpeakerLabels::LFE2 as usize]);
}

/// The two ways to build an LFE-only bed must agree. `from_std` walks `STD_BED_LIST` while
/// `with_lfe_only` sets the label directly, so a reordering of the table would make them
/// disagree with nothing else to notice. An LFE-only bed is the common Atmos shape, not a
/// corner case.
#[test]
fn lfe_only_bed_agrees_between_both_constructors() {
    let from_bit = BedAssignment::from_std(1 << 2);
    let direct = BedAssignment::with_lfe_only();
    assert_eq!(
        from_bit.0, direct.0,
        "bit 2 of a standard bed assignment is the LFE group"
    );
    assert_eq!(direct.0.iter().filter(|&&b| b).count(), 1);
}

/// Distances are a fixed ladder resolved by a 4-bit index, so an out-of-order or truncated
/// table would place objects at the wrong distance with no error anywhere.
#[test]
fn distance_factors_are_a_rising_ladder_of_sixteen() {
    assert_eq!(DISTANCE_FACTORS.len(), 16);
    assert!(
        DISTANCE_FACTORS.windows(2).all(|w| w[0] < w[1]),
        "must be strictly increasing: {DISTANCE_FACTORS:?}"
    );
    assert_eq!(DISTANCE_FACTORS[0], 1.1);
    assert_eq!(DISTANCE_FACTORS[15], 50.1);
}

/// The ISF table is indexed by a 3-bit field, so it needs eight entries even though only six
/// are defined. Indexing a six-entry table panicked on the reserved values until 0.6.4.
#[test]
fn isf_count_list_covers_the_full_three_bit_index() {
    assert_eq!(ISF_COUNT_LIST.len(), 8);
    assert_eq!(&ISF_COUNT_LIST[..6], &[4, 8, 10, 14, 15, 30]);
    assert_eq!(
        &ISF_COUNT_LIST[6..],
        &[0, 0],
        "reserved indices carry no objects"
    );
    assert!(ISF_COUNT_LIST[..6].windows(2).all(|w| w[0] < w[1]));
}

/// The extended-precision position offsets are a 2-bit signed ladder applied on top of a
/// coarse position, so sign order matters: swapping the halves would mirror every refinement.
#[test]
fn extended_precision_offsets_pair_positive_then_negative() {
    assert_eq!(
        ExtendedPrecisionPositionBlock::EXT_PREC_POS3D_LUT,
        [1.0, 2.0, -1.0, -2.0]
    );
}

/// `POSITIONS` is already in DAMF's coordinate space, not an internal one: x runs -1 left to
/// +1 right, y **+1 front to -1 back**, and z 0 at ear level to 1 at the ceiling. Getting the
/// y sign backwards puts every object on the wrong axis, and nothing else in the crate would
/// complain. Confirmed against a master whose bed objects carry `[-1,1,0]`,
/// `[0,1,0]` and `[-1,0,0]` for L, C and Lss.
#[test]
fn speaker_positions_are_damf_coordinates() {
    use SpeakerLabels::*;

    // fronts sit at y = +1, rears at y = -1, sides at 0
    assert_eq!(L.pos(), &[-1.0, 1.0, 0.0]);
    assert_eq!(R.pos(), &[1.0, 1.0, 0.0]);
    assert_eq!(C.pos(), &[0.0, 1.0, 0.0]);
    assert_eq!(Lss.pos(), &[-1.0, 0.0, 0.0]);
    assert_eq!(Rss.pos(), &[1.0, 0.0, 0.0]);
    assert_eq!(Lrs.pos(), &[-1.0, -1.0, 0.0]);
    assert_eq!(Rrs.pos(), &[1.0, -1.0, 0.0]);

    // heights repeat the floor plan at z = 1
    assert_eq!(Lfh.pos(), &[-1.0, 1.0, 1.0]);
    assert_eq!(Rfh.pos(), &[1.0, 1.0, 1.0]);
    assert_eq!(Lts.pos(), &[-1.0, 0.0, 1.0]);
    assert_eq!(Rts.pos(), &[1.0, 0.0, 1.0]);
    assert_eq!(Lrh.pos(), &[-1.0, -1.0, 1.0]);
    assert_eq!(Rrh.pos(), &[1.0, -1.0, 1.0]);

    // the wides are the only off-axis pair, at 42/62 on the 1/62 position grid
    assert_eq!(Lw.pos(), &[-1.0, 42.0 / 62.0, 0.0]);
    assert_eq!(Rw.pos(), &[1.0, 42.0 / 62.0, 0.0]);

    // the LFEs are the only entries below ear level
    assert_eq!(LFE.pos(), &[-1.0, 1.0, -1.0]);
    assert_eq!(LFE2.pos(), &[1.0, 1.0, -1.0]);
}

/// Every label must resolve, and the discriminants must stay dense: `from_u8` gates on
/// `<= LFE2` and `pos()` indexes `POSITIONS` directly, so a gap or a reordering would index
/// the wrong row rather than fail.
#[test]
fn every_speaker_label_round_trips_to_a_position() {
    for n in 0..=SpeakerLabels::LFE2 as u8 {
        let label = SpeakerLabels::from_u8(n).unwrap_or_else(|| panic!("label {n} must map"));
        assert_eq!(label as u8, n, "discriminant {n} must round trip");
        let p = label.pos();
        assert!(
            (-1.0..=1.0).contains(&p[0]) && (-1.0..=1.0).contains(&p[1]),
            "{label:?} position {p:?} outside the DAMF range"
        );
    }
    assert!(SpeakerLabels::from_u8(SpeakerLabels::LFE2 as u8 + 1).is_none());
}

/// A small OAMD payload, for documentation examples and for a consumer's own tests.
pub const EXAMPLE_DATA: &[u8] = &[
    0x1F, 0x88, 0x4B, 0x80, 0x00, 0xA2, 0x70, 0x00, 0x80, 0x40, 0xE0, 0x01, 0x00, 0x81, 0xC0, 0x02,
    0x01, 0x03, 0x80, 0x04, 0x02, 0x07, 0x00, 0x08, 0x04, 0x0E, 0x00, 0x10, 0x08, 0x1C, 0x00, 0x20,
    0x10, 0x38, 0x00, 0x40, 0x20, 0x70, 0x00, 0x80, 0x40, 0xE0, 0x01, 0x00, 0x81, 0xC0, 0x02, 0x01,
    0x03, 0x80, 0x04, 0x02, 0x07, 0x00, 0x08, 0x04, 0x0E, 0x00, 0x10, 0x08, 0x1C, 0x00, 0x20, 0x10,
    0x02, 0x40, 0x24, 0x33, 0x33, 0xF8, 0x00,
];

#[cfg(test)]
const TEST_DATA_TRIM: &[u8] = &[
    0x1F, 0x88, 0x4B, 0x80, 0x00, 0xA2, 0x70, 0x00, 0x80, 0x40, 0xE4, 0x0B, 0x40, 0x81, 0xDF, 0x02,
    0x01, 0x03, 0x80, 0xFC, 0x02, 0x07, 0xD4, 0x5A, 0x04, 0x0F, 0xF0, 0x10, 0x08, 0x1C, 0x0F, 0xA0,
    0x10, 0x38, 0x00, 0x7C, 0x20, 0x7F, 0x9F, 0x80, 0x40, 0xFF, 0x7D, 0x00, 0x81, 0xFE, 0x03, 0xE1,
    0x03, 0x81, 0xF7, 0xC2, 0x07, 0xFB, 0xEF, 0x84, 0x0E, 0x00, 0x10, 0x08, 0x1C, 0x00, 0x20, 0x10,
    0x02, 0xB2, 0x20, 0xCC, 0xE6, 0xAB, 0xEF, 0x0C, 0xED, 0x0D, 0x29, 0x86, 0x85, 0x80,
];

#[cfg(test)]
const TEST_DATA_BED_OBJECT: &[u8] = &[
    0x12, 0x11, 0x2b, 0xc4, 0x30, 0, 0x0f, 0xf1, 0x08, 0x42, 0x10, 0x84, 0x21, 0x08, 0x62, 0x22,
    0x8b, 0x32, 0,
];

#[cfg(test)]
const TEST_DATA_BROKEN: &[u8] = &[
    0x1F, 0x88, 0x4B, 0x80, 0x00, 0xA2, 0x70, 0x00, 0x80, 0x40, 0xE4, 0x0B, 0x40, 0x81, 0xDF, 0x02,
    0x01, 0x03, 0x80, 0xFC, 0x02, 0x07, 0xD4, 0x5A, 0x04, 0x0F, 0xF0, 0x10, 0x08, 0x1C, 0x0F, 0xA0,
    0x10, 0x38, 0x00, 0x7C, 0x20, 0x7F, 0x9F, 0x80, 0x40, 0xFF, 0x7D, 0x00, 0x81, 0xFE, 0x03, 0xE1,
    0x03, 0x81, 0xF7, 0xC2, 0x07, 0xFB, 0xEF, 0x84, 0x0E, 0x00, 0x10, 0x08, 0x1C, 0x00, 0x20, 0x10,
    0x02, 0x30, 0x20, 0xCC, 0xFF, 0xE0,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bed_object() {
        let payload = ObjectAudioMetadataPayload::read(TEST_DATA_BED_OBJECT).unwrap();
        let parsed = payload.bed_object_element.as_ref().unwrap();
        assert_eq!(parsed.presence, [true, true, false, false, false, true]);
        assert_eq!(parsed.top4_to_top2, Some(1));
        assert_eq!(
            parsed.to_5_1[1],
            Some(DownmixRoute {
                destination: 1,
                gain_code: 1
            })
        );
        assert_eq!(
            parsed.to_5_1[2],
            Some(DownmixRoute {
                destination: 0,
                gain_code: 1
            })
        );

        // No end short of the real one may be read past.
        for end in 122..143 {
            let mut reader = SliceReader::new(TEST_DATA_BED_OBJECT);
            reader.skip_n(122).unwrap();
            assert!(BedObjectElement::read(&payload.program_assignment, &mut reader, end).is_err());
            assert!(reader.position().unwrap() <= end);
        }

        let mut reader = SliceReader::new(TEST_DATA_BED_OBJECT);
        reader.skip_n(122).unwrap();
        assert_eq!(
            &BedObjectElement::read(&payload.program_assignment, &mut reader, 143).unwrap(),
            parsed
        );
        assert_eq!(reader.position().unwrap(), 143);
    }

    /// A malformed element is skipped, not fatal: the parser realigns to its boundary.
    #[test]
    fn bed_object_truncated() {
        for len in 16..TEST_DATA_BED_OBJECT.len() {
            let payload = ObjectAudioMetadataPayload::read(&TEST_DATA_BED_OBJECT[..len])
                .unwrap_or_else(|e| panic!("length {len}: {e}"));
            assert!(payload.bed_object_element.is_none(), "length {len}");
        }
    }
    use anyhow::Result;

    #[test]
    fn test1() -> Result<()> {
        let _ = ObjectAudioMetadataPayload::read(EXAMPLE_DATA)?;
        Ok(())
    }

    #[test]
    fn trim() -> Result<()> {
        let _ = ObjectAudioMetadataPayload::read(TEST_DATA_TRIM)?;

        Ok(())
    }

    #[test]
    fn broken() -> Result<()> {
        let _ = ObjectAudioMetadataPayload::read(TEST_DATA_BROKEN)?;

        Ok(())
    }

    /// Bits, most significant first, so a payload can be written the way it is read.
    #[derive(Default)]
    struct Bits {
        data: Vec<u8>,
        len: usize,
    }

    impl Bits {
        fn push(&mut self, n: usize, value: u32) {
            for i in (0..n).rev() {
                if self.len.is_multiple_of(8) {
                    self.data.push(0);
                }
                if (value >> i) & 1 == 1 {
                    let last = self.data.len() - 1;
                    self.data[last] |= 1 << (7 - (self.len & 7));
                }
                self.len += 1;
            }
        }
    }

    /// A payload carrying one element and nothing else: one dynamic object, no bed.
    /// `body` writes the element's own bits, after the id, size and discard flag.
    fn payload_with_element(id: u32, body: impl Fn(&mut Bits)) -> Vec<u8> {
        let mut element = Bits::default();
        body(&mut element);

        let mut bits = Bits::default();
        bits.push(2, 0); // oamd_version
        bits.push(5, 0); // object_count - 1
        bits.push(1, 1); // b_dyn_object_only_program
        bits.push(1, 0); // b_lfe_present
        bits.push(1, 0); // b_alternate_object_data_present
        bits.push(4, 1); // oa_element_count
        bits.push(4, id); // oa_element_id_idx

        // oa_element_size is in bytes minus one, and must cover the element's own bits
        // plus the discard flag that precedes them. It is a variable-bits field, so the
        // four bits are followed by the bit that says whether another group follows.
        let bytes = (element.len + 1).div_ceil(8) as u32;
        bits.push(4, bytes - 1);
        bits.push(1, 0); // no further size group
        bits.push(1, 0); // b_discard_unknown_element

        for i in 0..element.len {
            bits.push(1, ((element.data[i / 8] >> (7 - (i % 8))) & 1) as u32);
        }

        bits.data
    }

    /// Mode 0 states one intent for everything and reads nothing further, so a payload
    /// carrying only the two header fields is complete.
    #[test]
    fn headphone_element_mode_0_applies_to_every_object() -> Result<()> {
        let data = payload_with_element(3, |b| {
            b.push(3, 0); // hp_mode
            b.push(3, 0); // num_obj_info_blocks - 1
        });

        let payload = ObjectAudioMetadataPayload::read(&data)?;
        let element = payload.headphone_element.expect("a headphone element");

        assert_eq!(element.hp_mode, 0);
        assert_eq!(element.num_obj_info_blocks, 1);
        assert_eq!(element.headphone_data.len(), 1, "one object");
        assert_eq!(element.headphone_data[0][0].hp_render_mode, 0);
        assert!(element.headphone_data[0][0].hp_head_track_disable);

        Ok(())
    }

    /// Mode 1 reads one head-tracking bit and applies it everywhere.
    #[test]
    fn headphone_element_mode_1_reads_one_bit() -> Result<()> {
        let data = payload_with_element(3, |b| {
            b.push(3, 1); // hp_mode
            b.push(3, 1); // two blocks
            b.push(1, 0); // hp_head_track_disable
        });

        let element = ObjectAudioMetadataPayload::read(&data)?
            .headphone_element
            .expect("a headphone element");

        assert_eq!(element.num_obj_info_blocks, 2);
        assert_eq!(element.headphone_data[0].len(), 2);
        for block in &element.headphone_data[0] {
            assert_eq!(block.hp_render_mode, 1);
            assert!(!block.hp_head_track_disable);
        }

        Ok(())
    }

    /// Mode 3 codes each object and block: two bits of render mode, then the bit.
    #[test]
    fn headphone_element_mode_3_codes_each_block() -> Result<()> {
        let data = payload_with_element(3, |b| {
            b.push(3, 3); // hp_mode
            b.push(3, 1); // two blocks
            b.push(2, 2); // block 0 render mode
            b.push(1, 1); // block 0 head track disable
            b.push(2, 3); // block 1 render mode, above the defined range
            b.push(1, 0);
        });

        let element = ObjectAudioMetadataPayload::read(&data)?
            .headphone_element
            .expect("a headphone element");

        assert_eq!(element.headphone_data[0][0].hp_render_mode, 2);
        assert!(element.headphone_data[0][0].hp_head_track_disable);
        // Only three modes are defined, and a fourth code reads as the highest.
        assert_eq!(element.headphone_data[0][1].hp_render_mode, 2);
        assert!(!element.headphone_data[0][1].hp_head_track_disable);

        Ok(())
    }

    /// A mode the element does not define reads nothing further and states nothing.
    #[test]
    fn headphone_element_leaves_an_undefined_mode_empty() -> Result<()> {
        let data = payload_with_element(3, |b| {
            b.push(3, 7);
            b.push(3, 0);
        });

        let element = ObjectAudioMetadataPayload::read(&data)?
            .headphone_element
            .expect("a headphone element");

        assert_eq!(element.hp_mode, 7);
        assert!(element.headphone_data.is_empty());

        Ok(())
    }

    /// Sub-mode 0 codes one bit per object and block, and the bit is not the indication.
    #[test]
    fn object_description_sub_mode_0_maps_its_bit() -> Result<()> {
        let data = payload_with_element(4, |b| {
            b.push(3, 0); // num_obj_info_blocks - 1
            b.push(1, 1); // b_present
            b.push(2, 0); // sub_mode
            b.push(1, 1); // the object's only block
        });

        let element = ObjectAudioMetadataPayload::read(&data)?
            .object_description_element
            .expect("an object description element");

        assert!(element.b_present);
        assert_eq!(element.object_dialog_indication, vec![vec![1]]);

        Ok(())
    }

    /// Sub-mode 1 codes two bits and maps them, and code 2 carries five further bits
    /// when the element says so, which must be consumed or the next object shifts.
    #[test]
    fn object_description_sub_mode_1_maps_and_consumes_the_extra() -> Result<()> {
        let data = payload_with_element(4, |b| {
            b.push(3, 1); // two blocks
            b.push(1, 1); // b_present
            b.push(2, 1); // sub_mode
            b.push(1, 1); // b_extra
            b.push(2, 2); // block 0: the code that carries more
            b.push(5, 0x15); // and the five bits it carries
            b.push(2, 3); // block 1
        });

        let element = ObjectAudioMetadataPayload::read(&data)?
            .object_description_element
            .expect("an object description element");

        assert_eq!(element.object_dialog_indication, vec![vec![3, 0]]);

        Ok(())
    }

    /// A payload with no element at all still parses, and states nothing.
    #[test]
    fn object_description_absent_when_not_present() -> Result<()> {
        let data = payload_with_element(4, |b| {
            b.push(3, 0);
            b.push(1, 0); // b_present
        });

        let element = ObjectAudioMetadataPayload::read(&data)?
            .object_description_element
            .expect("an object description element");

        assert!(!element.b_present);
        assert!(element.object_dialog_indication.is_empty());

        Ok(())
    }

    /// `sample_offset_code` 3 is reserved: a stream that codes it is an error, not a panic.
    #[test]
    fn reserved_sample_offset_code_is_an_error() {
        let data = payload_with_element(1, |b| {
            b.push(2, 3); // sample_offset_code
            b.push(3, 0); // num_obj_info_blocks - 1
        });

        let error = ObjectAudioMetadataPayload::read(&data).expect_err("a reserved code");

        assert!(error.to_string().contains("sample_offset_code 3"));
    }

    /// A payload of `object_count` dynamic objects with one block each, `objects` writing
    /// every object's block in order.
    fn object_blocks_payload(
        object_count: u32,
        block_count: u32,
        objects: impl Fn(&mut Bits),
    ) -> Vec<u8> {
        let mut element = Bits::default();
        element.push(2, 0); // sample_offset_code
        element.push(3, block_count - 1); // num_obj_info_blocks - 1
        for _ in 0..block_count {
            element.push(6, 0); // block_offset_factor
            element.push(2, 0); // ramp_duration_code
        }
        element.push(1, 1); // b_reserved_data_not_present
        objects(&mut element);

        let mut bits = Bits::default();
        bits.push(2, 0); // oamd_version
        bits.push(5, object_count - 1);
        bits.push(1, 1); // b_dyn_object_only_program
        bits.push(1, 0); // b_lfe_present
        bits.push(1, 0); // b_alternate_object_data_present
        bits.push(4, 1); // oa_element_count
        bits.push(4, 1); // oa_element_id_idx: object
        bits.push(4, ((element.len + 1).div_ceil(8) - 1) as u32);
        bits.push(1, 0); // no further size group
        bits.push(1, 0); // b_discard_unknown_element
        for i in 0..element.len {
            bits.push(1, ((element.data[i / 8] >> (7 - (i % 8))) & 1) as u32);
        }
        bits.data
    }

    /// The first block of an active room-anchored object: gain, default priority and a
    /// centred position. `gain` writes `object_gain_idx` and what follows it, `screen` the
    /// screen anchoring bits if any.
    fn first_block(b: &mut Bits, gain: impl Fn(&mut Bits), screen: impl Fn(&mut Bits)) {
        b.push(1, 0); // b_object_not_active
        gain(b);
        b.push(1, 1); // b_default_object_priority
        b.push(6, 31); // pos_x
        b.push(6, 31); // pos_y
        b.push(1, 1); // pos_z sign
        b.push(4, 0); // pos_z
        b.push(1, 0); // b_object_distance_specified
        b.push(4, 0); // zone constraints
        b.push(2, 0); // object_size_idx
        screen(b);
        b.push(1, 0); // b_object_snap
        b.push(1, 0); // b_additional_table_data_exists
    }

    fn gains(payload: &ObjectAudioMetadataPayload) -> Vec<i8> {
        payload
            .object_element
            .as_ref()
            .expect("an object element")
            .object_data
            .iter()
            .map(|blocks| blocks[0].object_basic_info.object_gain)
            .collect()
    }

    #[test]
    fn object_gain_idx_3_takes_the_previous_objects_gain() -> Result<()> {
        let data = object_blocks_payload(2, 1, |b| {
            first_block(
                b,
                |b| {
                    b.push(2, 2);
                    b.push(6, 9);
                },
                |b| b.push(1, 0),
            );
            first_block(b, |b| b.push(2, 3), |b| b.push(1, 0));
        });

        assert_eq!(gains(&ObjectAudioMetadataPayload::read(&data)?), [6, 6]);
        Ok(())
    }

    /// An inactive object's gain is -inf, and that is what a following `object_gain_idx` 3
    /// takes, not the gain of the last object that did signal one.
    #[test]
    fn object_gain_idx_3_after_an_inactive_object_is_minus_infinity() -> Result<()> {
        let data = object_blocks_payload(3, 1, |b| {
            first_block(
                b,
                |b| {
                    b.push(2, 2);
                    b.push(6, 9);
                },
                |b| b.push(1, 0),
            );
            b.push(1, 1); // b_object_not_active, and nothing else for an inactive object
            b.push(1, 0); // b_additional_table_data_exists
            first_block(b, |b| b.push(2, 3), |b| b.push(1, 0));
        });

        assert_eq!(
            gains(&ObjectAudioMetadataPayload::read(&data)?),
            [6, GAIN_MINUS_INFINITY, GAIN_MINUS_INFINITY]
        );
        Ok(())
    }

    /// Two objects in one block, the first inactive and the second coding `object_gain_idx` 3:
    /// the second takes the first's -inf, not 0 dB.
    #[test]
    fn object_gain_idx_3_after_an_inactive_first_object() -> Result<()> {
        let data = [0x03, 0x84, 0x58, 0x70, 0x33, 0x9d, 0xf3, 0xea, 0x5c, 0x00];
        let payload = ObjectAudioMetadataPayload::read(&data)?;
        let blocks = &payload.object_element.as_ref().unwrap().object_data;

        assert!(blocks[0][0].b_object_not_active);
        assert!(!blocks[1][0].b_object_not_active);
        assert_eq!(gains(&payload), [GAIN_MINUS_INFINITY, GAIN_MINUS_INFINITY]);
        Ok(())
    }

    /// `object_div_mode` 3 is reserved: its six bits are read and the divergence stays 0.
    #[test]
    fn reserved_object_div_mode_leaves_no_divergence() -> Result<()> {
        let data = [
            0x03, 0x08, 0x54, 0xb0, 0x51, 0x87, 0xb1, 0x72, 0x80, 0xa2, 0x7b, 0xf0,
        ];
        let payload = ObjectAudioMetadataPayload::read(&data)?;
        let blocks = &payload
            .extended_object_element
            .as_ref()
            .expect("an extended object element")
            .object_div_block;

        assert!(blocks[0][1].b_object_divergence);
        assert_eq!(blocks[0][1].object_div_code, 0);
        assert_eq!(blocks[0][1].object_divergence, 0.0);
        Ok(())
    }

    #[test]
    fn depth_factor_follows_the_table() -> Result<()> {
        for (idx, expected) in [0.25, 0.5, 1.0, 2.0].into_iter().enumerate() {
            let data = object_blocks_payload(1, 1, |b| {
                first_block(
                    b,
                    |b| b.push(2, 0),
                    |b| {
                        b.push(1, 1); // b_object_use_screen_ref
                        b.push(3, 7); // screen_factor_idx
                        b.push(2, idx as u32);
                    },
                );
            });
            let payload = ObjectAudioMetadataPayload::read(&data)?;
            let render = &payload.object_element.unwrap().object_data[0][0].object_render_info;

            assert!(render.b_object_use_screen_ref);
            assert_eq!(render.screen_factor, 1.0);
            assert_eq!(render.depth_factor, expected);
        }
        Ok(())
    }

    #[test]
    fn trim_lut_values() {
        // Trim index 14 is -15.0 dB (Q12 0x02d8)
        assert_eq!(TRIM_LUT[14], -15.0);
        // -1.5 dB step progression from index 7 through 14
        for i in 7..14 {
            assert_eq!(TRIM_LUT[i] - TRIM_LUT[i + 1], 1.5);
        }
    }

    /// variable_bits(4) as `get_variable_bits_max` reads it.
    fn push_variable(bits: &mut Bits, value: u32) {
        let mut groups = vec![];
        let mut v = value;
        while v >= 16 {
            groups.push(v & 15);
            v = (v >> 4) - 1;
        }
        groups.push(v);
        groups.reverse();
        for (i, g) in groups.iter().enumerate() {
            bits.push(4, *g);
            bits.push(1, (i + 1 < groups.len()) as u32);
        }
    }

    /// A payload of `objects` dynamic objects and these elements: (id,
    /// alternate id when the payload has them, the element's own bits).
    fn payload_of(objects: u32, alternate: bool, elements: &[(u32, u32, Bits)]) -> Vec<u8> {
        let mut bits = Bits::default();
        bits.push(2, 0); // oamd_version
        bits.push(5, objects - 1);
        bits.push(1, 1); // b_dyn_object_only_program
        bits.push(1, 0); // b_lfe_present
        bits.push(1, alternate as u32);
        bits.push(4, elements.len() as u32);
        for (id, alt, body) in elements {
            bits.push(4, *id);
            let len = body.len + 1 + if alternate { 4 } else { 0 };
            let bytes = len.div_ceil(8);
            push_variable(&mut bits, bytes as u32 - 1);
            if alternate {
                bits.push(4, *alt);
            }
            bits.push(1, 0); // b_discard_unknown_element
            for i in 0..body.len {
                bits.push(1, ((body.data[i / 8] >> (7 - (i % 8))) & 1) as u32);
            }
            bits.push(bytes * 8 - len, 0);
        }
        bits.data
    }

    /// An object's gain in one block: 0 dB, a code, or the previous object's.
    #[derive(Clone, Copy)]
    enum Gain {
        Zero,
        Code(u32),
        Previous,
    }

    /// An object's info in one block: everything coded (block 0 must), or
    /// its basic info reused from its last block.
    #[derive(Clone, Copy)]
    enum Block {
        Full(Gain),
        Reuse,
    }

    /// An object element of dynamic objects, each `blocks[object]` long.
    fn object_element(blocks: &[Vec<Block>]) -> Bits {
        let mut b = Bits::default();
        b.push(2, 0); // sample_offset_code
        b.push(3, blocks[0].len() as u32 - 1);
        for _ in 0..blocks[0].len() {
            b.push(6, 0); // block_offset_factor_bits
            b.push(2, 0); // ramp_duration_code
        }
        b.push(1, 1); // b_reserved_data_not_present
        for object in blocks {
            for (k, block) in object.iter().enumerate() {
                b.push(1, 0); // b_object_not_active
                if k > 0 {
                    b.push(2, if matches!(block, Block::Full(_)) { 1 } else { 2 });
                }
                if let Block::Full(gain) = block {
                    match gain {
                        Gain::Zero => b.push(2, 0),
                        Gain::Code(c) => {
                            b.push(2, 2);
                            b.push(6, *c);
                        }
                        Gain::Previous => b.push(2, 3),
                    }
                    b.push(1, 1); // b_default_object_priority
                }
                if k == 0 {
                    b.push(6, 31); // pos3D_X_bits
                    b.push(6, 0); // pos3D_Y_bits
                    b.push(1, 1); // pos3D_Z_sign_bits
                    b.push(4, 0); // pos3D_Z_bits
                    b.push(1, 0); // b_object_distance_specified
                    b.push(3, 0); // zone_constraints_idx
                    b.push(1, 1); // b_enable_elevation
                    b.push(2, 0); // object_size_idx
                    b.push(1, 0); // b_object_use_screen_ref
                    b.push(1, 0); // b_object_snap
                } else {
                    b.push(2, 2); // object_render_info_status_idx: reuse
                }
                b.push(1, 0); // b_additional_table_data_exists
            }
        }
        b
    }

    fn object_gains(payload: &ObjectAudioMetadataPayload) -> Vec<Vec<i8>> {
        let el = payload.object_element.as_ref().expect("an object element");
        el.object_data.iter().map(|o| o.iter().map(|b| b.object_basic_info.object_gain).collect()).collect()
    }

    /// Only the default alternate object data (alternate_object_data_id_idx
    /// 0) is defined (TS 103 420 table 27); an element of a reserved one is
    /// not the default, wherever it comes in the payload.
    #[test]
    fn an_element_of_reserved_alternate_data_is_not_the_default() -> Result<()> {
        use Block::*;
        for order in [[0, 1], [1, 0]] {
            let el = |alt: u32| (1, alt, object_element(&[vec![Full(Gain::Code(if alt == 0 { 12 } else { 5 }))]]));
            let payload = ObjectAudioMetadataPayload::read(&payload_of(1, true, &[el(order[0]), el(order[1])]))?;
            assert_eq!(object_gains(&payload), vec![vec![3]], "alternate ids in the order {order:?}");
        }
        Ok(())
    }

    /// The extended object element describes the object element's objects
    /// and blocks; the payload does not order elements (TS 103 420 clause
    /// 5.5.2), and one that comes first is read all the same.
    #[test]
    fn an_extended_element_before_the_object_element_is_read() -> Result<()> {
        use Block::*;
        let mut ext = Bits::default();
        ext.push(1, 1); // b_obj_div_block
        ext.push(1, 1); // b_object_divergence
        ext.push(2, 0); // object_div_mode: table
        ext.push(2, 3); // object_div_table: 1.0
        ext.push(1, 0); // b_ext_prec_pos_block
        let el = object_element(&[vec![Full(Gain::Zero)]]);
        let payload = ObjectAudioMetadataPayload::read(&payload_of(1, false, &[(5, 0, ext), (1, 0, el)]))?;
        let x = payload.extended_object_element.expect("an extended element");
        assert!(x.b_obj_div_block && x.object_div_block[0][0].b_object_divergence);
        assert_eq!(x.object_div_block[0][0].object_divergence, 1.0);
        Ok(())
    }

    /// A payload read into block lists given back by one read before is the payload a
    /// new read gives, and takes those lists rather than making its own.
    #[test]
    fn a_read_reusing_lists_is_a_read() -> Result<()> {
        use Block::*;
        let el = object_element(&[vec![Full(Gain::Code(12)), Full(Gain::Zero)], vec![Full(Gain::Zero), Reuse]]);
        let data = payload_of(2, false, &[(1, 0, el)]);
        let mut spare = Vec::new();
        ObjectAudioMetadataPayload::read_reusing(&data, &mut spare)?.give_back(&mut spare);
        assert_eq!(spare.len(), 2);
        let lists: Vec<_> = spare.iter().map(|v| v.as_ptr()).collect();
        let again = ObjectAudioMetadataPayload::read_reusing(&data, &mut spare)?;
        assert!(spare.is_empty());
        assert_eq!(object_gains(&again), object_gains(&ObjectAudioMetadataPayload::read(&data)?));
        let used: Vec<_> = again.object_element.as_ref().unwrap().object_data.iter().map(|v| v.as_ptr()).collect();
        assert!(used.iter().all(|p| lists.contains(p)), "the lists given back were read into");
        Ok(())
    }

    /// ETSI TS 103 420 clause 5.5.4.5: `obj_basic_info_bits` carries
    /// `b_object_gain_specified` in bit 1 (`0b10`) and `b_object_priority_specified`
    /// in bit 0 (`0b01`). Partial updates (`status_idx == 3`) with `bits == 2` or `1`
    /// must read only the indicated field without desynchronising subsequent blocks.
    #[test]
    fn partial_basic_info_bits_map_gain_to_bit1_and_priority_to_bit0() -> Result<()> {
        let mut el = Bits::default();
        el.push(2, 0); // sample_offset_code
        el.push(3, 2); // 3 blocks
        for _ in 0..3 {
            el.push(6, 0); // block_offset_factor_bits
            el.push(2, 0); // ramp_duration_code
        }
        el.push(1, 1); // b_reserved_data_not_present
        // Block 0 (full): gain = 0 dB, default priority = 1.0, full render info
        el.push(1, 0); // b_object_not_active
        el.push(2, 0); // object_gain_idx = 0 (0 dB)
        el.push(1, 1); // b_default_object_priority = 1 (1.0)
        el.push(6, 31); // pos3D_X_bits
        el.push(6, 0); // pos3D_Y_bits
        el.push(1, 1); // pos3D_Z_sign_bits
        el.push(4, 0); // pos3D_Z_bits
        el.push(1, 0); // b_object_distance_specified
        el.push(3, 0); // zone_constraints_idx
        el.push(1, 1); // b_enable_elevation
        el.push(2, 0); // object_size_idx
        el.push(1, 0); // b_object_use_screen_ref
        el.push(1, 0); // b_object_snap
        el.push(1, 0); // b_additional_table_data_exists
        // Block 1 (partial): status_idx = 3, bits = 0b10 (gain only: code 12 => +3 dB)
        el.push(1, 0); // b_object_not_active
        el.push(2, 3); // object_basic_info_status_idx = 3 (partial)
        el.push(2, 0b10); // bit 1 = gain specified, bit 0 = priority omitted
        el.push(2, 2); // object_gain_idx = 2 (6-bit code follows)
        el.push(6, 12); // 15 - 12 = +3 dB
        el.push(2, 2); // object_render_info_status_idx: reuse
        el.push(1, 0); // b_additional_table_data_exists
        // Block 2 (partial): status_idx = 3, bits = 0b01 (priority only: 16/32 = 0.5)
        el.push(1, 0); // b_object_not_active
        el.push(2, 3); // object_basic_info_status_idx = 3 (partial)
        el.push(2, 0b01); // bit 1 = gain omitted, bit 0 = priority specified
        el.push(1, 0); // b_default_object_priority = 0 (5-bit priority follows)
        el.push(5, 16); // 16 / 32 = 0.5
        el.push(2, 2); // object_render_info_status_idx: reuse
        el.push(1, 0); // b_additional_table_data_exists

        let payload = ObjectAudioMetadataPayload::read(&payload_of(1, false, &[(1, 0, el)]))?;
        let blocks = &payload.object_element.as_ref().unwrap().object_data[0];
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].object_basic_info.object_gain, 0);
        assert_eq!(blocks[0].object_basic_info.object_priority, 1.0);
        assert_eq!(blocks[1].object_basic_info.object_gain, 3);
        assert_eq!(blocks[1].object_basic_info.object_priority, 1.0);
        assert_eq!(blocks[2].object_basic_info.object_gain, 3);
        assert!((blocks[2].object_basic_info.object_priority - 0.5).abs() < 1e-9);
        Ok(())
    }

}
