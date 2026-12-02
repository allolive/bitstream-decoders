// SPDX-License-Identifier: LGPL-3.0-or-later
//! Object metadata of E-AC-3 (EMDF payload 11): the same
//! `object_audio_metadata_payload` syntax as TrueHD's (TS 103 420 clause 5),
//! so `truehd`'s parser reads it. The EMDF sample offset plus the QMF bank's
//! delay go into `evo_sample_offset`; a renderer reads each update
//! block at `sample_offset + 32 * block_offset_factor` (clause 5.3.2).

use truehd::structs::oamd::{BedAssignment, ObjectAudioMetadataPayload, SpeakerLabels};

/// Parses a payload. Should the parser panic on one, a corrupt payload is
/// just lost (`panics::quietly`).
pub fn parse(bytes: &[u8]) -> Option<ObjectAudioMetadataPayload> {
    crate::panics::quietly(|| ObjectAudioMetadataPayload::read(bytes)).ok()?.ok()
}

/// `parse`, the objects' block lists taken from `spare` (`ObjectAudioMetadataPayload::read_reusing`).
pub fn parse_reusing(bytes: &[u8], spare: &mut Vec<truehd::structs::oamd::ObjectData>) -> Option<ObjectAudioMetadataPayload> {
    crate::panics::quietly(|| ObjectAudioMetadataPayload::read_reusing(bytes, spare)).ok()?.ok()
}

/// For each OAMD element, whether it is the LFE bed (which JOC leaves out of
/// its objects: the core's LFE plays it).
pub fn lfe_elements(p: &ObjectAudioMetadataPayload) -> Vec<bool> {
    let mut v = Vec::new();
    lfe_elements_into(p, usize::MAX, &mut v);
    v
}

/// The same for the first `most` elements, into `out` (its room kept).
pub fn lfe_elements_into(p: &ObjectAudioMetadataPayload, most: usize, out: &mut Vec<bool>) {
    out.clear();
    out.extend(bed_labels(p).take(most).map(|bed| bed == Some(SpeakerLabels::LFE as usize)));
}

/// For each OAMD element, the speaker it is the bed of, if it is one: beds
/// carry no position of their own (TS 103 420 5.3), their speaker places them.
pub fn bed_speakers(p: &ObjectAudioMetadataPayload) -> Vec<Option<SpeakerLabels>> {
    bed_labels(p).map(|bed| bed.and_then(|i| SpeakerLabels::from_u8(i as u8))).collect()
}

/// The speaker label code of each element that is a bed, in element order:
/// the beds come first, their speakers those of the bed assignments in order.
fn bed_labels(p: &ObjectAudioMetadataPayload) -> impl Iterator<Item = Option<usize>> + '_ {
    let pa = &p.program_assignment;
    let mut beds = pa.bed_assignment.iter().flat_map(|b: &BedAssignment| b.0.iter().enumerate().filter_map(|(i, &on)| on.then_some(i)));
    (0..p.object_count).map(move |i| if i < pa.num_bed_objects { beds.next() } else { None })
}

#[cfg(test)]
mod tests {
    use super::*;
    use truehd::structs::oamd::ProgramAssignment;

    /// Beds C and LFE (one assignment), then the second assignment's L, then
    /// dynamic objects: the LFE bed is the element marked.
    fn beds_then_objects() -> ObjectAudioMetadataPayload {
        let mut a = BedAssignment::default();
        a.0[SpeakerLabels::C as usize] = true;
        a.0[SpeakerLabels::LFE as usize] = true;
        let mut b = BedAssignment::default();
        b.0[SpeakerLabels::L as usize] = true;
        ObjectAudioMetadataPayload {
            object_count: 5,
            program_assignment: ProgramAssignment { bed_assignment: vec![a, b], num_bed_objects: 3, num_dynamic_objects: 2, ..Default::default() },
            ..Default::default()
        }
    }

    #[test]
    fn the_lfe_bed_is_the_element_it_is_assigned_to() {
        let p = beds_then_objects();
        assert_eq!(lfe_elements(&p), [false, true, false, false, false]);
        let mut v = vec![true; 9];
        lfe_elements_into(&p, 2, &mut v);
        assert_eq!(v, [false, true], "the first two only, the room kept");
        let objects = ObjectAudioMetadataPayload { object_count: 2, ..Default::default() };
        assert_eq!(lfe_elements(&objects), [false, false]);
        assert_eq!(bed_speakers(&p), [Some(SpeakerLabels::C), Some(SpeakerLabels::LFE), Some(SpeakerLabels::L), None, None]);
    }

    /// A payload that does not read is none, never a panic.
    #[test]
    fn a_payload_that_does_not_read_is_none() {
        assert!(parse(&[]).is_none());
        assert!(parse(&[0xff; 3]).is_none());
        // version 0, one object, dynamic only without LFE, no element
        let p = parse(&[0x01, 0x00]).expect("it reads");
        assert_eq!(p.object_count, 1);
    }
}
