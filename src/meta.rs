// SPDX-License-Identifier: LGPL-3.0-or-later
//! Object metadata (OAMD: Dolby's object audio metadata, carried by TrueHD and by E-AC-3 JOC,
//! ETSI TS 103 420) read into what each element is at each update: its state and when it
//! changes, as plain values a renderer schedules. Nothing is placed here: positions stay in
//! the stream's own convention (x 0 left .. 1 right, y 0 front .. 1 back, z 0 .. 1 up, the
//! extended precision added), beds stay labels, ISF elements stay slots of their format.
//!
//! A `Meta` holds the payloads of one unit, flat and reused unit after unit (nothing
//! allocated once its vectors have grown): each payload's update blocks, and per block one
//! `Element` per element the payload describes.

use truehd::structs::oamd::{GAIN_MINUS_INFINITY, ObjectAudioMetadataPayload};

/// The bed labels in OAMD's `BedAssignment` order (TS 103 420 table 25), by their usual names
/// (Lrs and Rrs, a 7.1 bed's rear pair, as Lb and Rb).
pub const BED: [&str; 17] = ["L", "R", "C", "LFE", "Ls", "Rs", "Lb", "Rb", "Tfl", "Tfr", "Tml", "Tmr", "Trl", "Trr", "Lw", "Rw", "LFE2"];

/// What an element is in one update block.
pub mod what {
    /// The payload says nothing of the element in this block.
    pub const NONE: u8 = 0;
    /// Not active, or at minus infinity.
    pub const OFF: u8 = 1;
    /// A bed element at its label (`Element::bed`).
    pub const BED: u8 = 2;
    /// An element of an intermediate spatial format (`isf_count`, `isf_slot`).
    pub const ISF: u8 = 3;
    /// An object (`object`).
    pub const OBJECT: u8 = 4;
}

/// An object's render information as the stream gives it (TS 103 420 Annex B's inputs).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Object {
    /// x, y, z in the stream's room (y 0 at the front), the extended precision added; not clamped.
    pub pos: [f64; 3],
    pub size: [f64; 3],
    /// 0 when the stream gives none.
    pub divergence: f64,
    pub snap: u8,
    pub zone: u8,
    pub elevation: u8,
}

/// One element in one update block.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Element {
    /// `what::*`.
    pub what: u8,
    /// A bed element's label, one more than its index into `BED` (0: not a bed element, or
    /// one without a label); given whatever `what` is.
    pub bed: u8,
    /// The element's gain code (`object_gain`, dB; -128 minus infinity).
    pub gain: i8,
    pub isf_count: u16,
    pub isf_slot: u16,
    pub object: Object,
}

/// One update block: when it applies, frames from the first sample of the unit that carried
/// the payload (the payload's sample offset, the update's, and its block's), and over how many
/// frames the change is made.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Block {
    pub offset: u64,
    pub ramp: u64,
}

/// One payload: its element count, whether it describes elements at all (a payload of trims
/// only does not), and where its blocks and elements are in the unit's `Meta`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Payload {
    pub object_count: u64,
    pub has_objects: u8,
    pub first_block: u32,
    pub blocks: u32,
    /// Elements per block; block `k`'s are `first_element + k * elements ..`.
    pub elements: u32,
    pub first_element: u32,
    /// The program assignment as the stream gives it: bed, ISF and dynamic object counts,
    /// the bed instances, every bed label of them in order (`Meta::beds`), whether the
    /// beds are distributed.
    pub num_bed: u32,
    pub num_isf: u32,
    pub num_dynamic: u32,
    pub bed_instances: u32,
    pub first_bed: u32,
    pub n_beds: u32,
    pub bed_distribute: u8,
    /// Alternate object data present; any object divergence block above 0.
    pub alternate: u8,
    pub divergence_any: u8,
    /// The payload's own sample offset (EMDF's or the evolution frame's) and its update's.
    pub evo_offset: u64,
    pub sample_offset: u64,
}

/// The payloads of one unit.
#[derive(Default)]
pub struct Meta {
    pub payloads: Vec<Payload>,
    /// The bed labels of each payload's program assignment (indices into `BED`).
    pub beds: Vec<u8>,
    pub blocks: Vec<Block>,
    pub elements: Vec<Element>,
}

impl Meta {
    pub fn clear(&mut self) {
        self.payloads.clear();
        self.beds.clear();
        self.blocks.clear();
        self.elements.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.payloads.is_empty()
    }

    /// Payload `p`'s blocks, and the elements of block `k` of it.
    pub fn blocks(&self, p: &Payload) -> &[Block] {
        &self.blocks[p.first_block as usize..][..p.blocks as usize]
    }
    pub fn elements(&self, p: &Payload, k: usize) -> &[Element] {
        &self.elements[p.first_element as usize + k * p.elements as usize..][..p.elements as usize]
    }

    /// Reads `o` in after the payloads already held.
    pub fn push(&mut self, o: &ObjectAudioMetadataPayload) {
        let pa = &o.program_assignment;
        let mut p = Payload {
            object_count: o.object_count as u64,
            first_block: self.blocks.len() as u32,
            first_element: self.elements.len() as u32,
            num_bed: pa.num_bed_objects as u32,
            num_isf: pa.num_isf_objects as u32,
            num_dynamic: pa.num_dynamic_objects as u32,
            bed_instances: pa.bed_assignment.len() as u32,
            first_bed: self.beds.len() as u32,
            bed_distribute: pa.b_bed_chan_distribute as u8,
            alternate: o.b_alternate_object_data_present as u8,
            divergence_any: o.extended_object_element.as_ref().is_some_and(|x| x.object_div_block.iter().flatten().any(|d| d.b_object_divergence && d.object_divergence > 0.0)) as u8,
            evo_offset: o.evo_sample_offset,
            sample_offset: o.object_element.as_ref().map_or(0, |el| el.md_update_info.sample_offset as u64),
            ..Default::default()
        };
        self.beds.extend(pa.bed_assignment.iter().flat_map(|b| b.0.iter().enumerate().filter(|(_, on)| **on).map(|(l, _)| l as u8)));
        p.n_beds = self.beds.len() as u32 - p.first_bed;
        let Some(el) = &o.object_element else {
            self.payloads.push(p);
            return;
        };
        p.has_objects = 1;
        let n = el.object_data.len();
        let blocks = el.md_update_info.num_obj_info_blocks.max(1);
        (p.blocks, p.elements) = (blocks as u32, n as u32);
        // the bed labels of every bed instance, in element order
        let mut beds = pa.bed_assignment.iter().flat_map(|b| b.0.iter().enumerate().filter(|(_, on)| **on).map(|(l, _)| l));
        let first = self.elements.len();
        self.elements.resize(first + blocks * n, Element::default());
        for i in 0..n.min(pa.num_bed_objects) {
            if let Some(l) = beds.next() {
                for k in 0..blocks {
                    self.elements[first + k * n + i].bed = l as u8 + 1;
                }
            }
        }
        let x = o.extended_object_element.as_ref();
        for k in 0..blocks {
            let bu = el.md_update_info.block_update_info.get(k);
            self.blocks.push(Block {
                offset: o.evo_sample_offset + el.md_update_info.sample_offset as u64 + 32 * bu.map_or(0, |b| b.block_offset_factor_bits as u64),
                ramp: bu.map_or(0, |b| b.ramp_duration as u64),
            });
            for (i, data) in el.object_data.iter().enumerate() {
                let e = &mut self.elements[first + k * n + i];
                // the bed label read above, one more than its index (0: none)
                let label = e.bed;
                let bed = label.checked_sub(1);
                let Some(b) = data.get(k) else {
                    *e = Element { bed: label, ..Default::default() };
                    continue;
                };
                let gain = b.object_basic_info.object_gain;
                *e = Element { gain, bed: label, ..Default::default() };
                if b.b_object_not_active || gain == GAIN_MINUS_INFINITY {
                    e.what = what::OFF;
                } else if i < pa.num_bed_objects && b.b_object_in_bed_or_isf {
                    // a bed without a label is silent, never the LFE
                    e.what = if bed.is_some() { what::BED } else { what::OFF };
                } else if b.b_object_in_bed_or_isf {
                    (e.what, e.isf_count, e.isf_slot) = (what::ISF, pa.num_isf_objects as u16, (i - pa.num_bed_objects) as u16);
                } else {
                    let r = &b.object_render_info;
                    let mut pos = r.pos3d;
                    if let Some(x) = x.and_then(|x| x.ext_prec_pos_block.get(i)?.get(k)) {
                        pos[0] += x.ext_prec_pos3d_x;
                        pos[1] += x.ext_prec_pos3d_y;
                        pos[2] += x.ext_prec_pos3d_z;
                    }
                    let divergence = x.and_then(|x| x.object_div_block.get(i)?.get(k)).filter(|d| d.b_object_divergence).map_or(0.0, |d| d.object_divergence);
                    e.what = what::OBJECT;
                    e.object = Object { pos, size: r.object_size, divergence, snap: r.b_object_snap as u8, zone: r.zone_constraints_idx, elevation: r.b_enable_elevation as u8 };
                }
            }
        }
        self.payloads.push(p);
    }
}
