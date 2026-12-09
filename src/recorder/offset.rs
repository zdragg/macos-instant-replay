use std::{ops::Deref, range::Range};

use shiguredo_mp4::{BoxHeader, Decode, Encode, boxes::MoofBox};

use crate::recorder::writer::SegmentData;

enum Mp4Box {
    PatchedMoof {
        bytes: Vec<u8>,
    },
    Other {
        data: SegmentData,
        range: Range<usize>,
    },
}

impl AsRef<[u8]> for Mp4Box {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl Deref for Mp4Box {
    type Target = [u8];
    fn deref(&self) -> &Self::Target {
        match self {
            Mp4Box::PatchedMoof { bytes } => bytes,
            Mp4Box::Other { data, range } => &data.as_ref()[*range],
        }
    }
}

pub(super) fn rebase_timestamps(
    fmp4: Vec<SegmentData>,
) -> impl Iterator<Item = impl AsRef<[u8]> + Deref<Target = [u8]>> {
    let mut first_dts = None;
    fmp4.into_iter()
        .flat_map(get_boxes)
        .map(move |(is_moof, data, range)| {
            if !is_moof {
                Mp4Box::Other { data, range }
            } else {
                let moof_bytes = &data.as_ref()[range];
                Mp4Box::PatchedMoof {
                    bytes: patch(&mut first_dts, moof_bytes),
                }
            }
        })
}

/// (is_moof, segment, byte_range)
fn get_boxes(segment: SegmentData) -> impl Iterator<Item = (bool, SegmentData, Range<usize>)> {
    let mut pos: usize = 0;

    std::iter::from_fn(move || {
        let bytes = segment.as_ref();
        if pos == bytes.len() {
            // The bytes are all read
            return None;
        }
        let (box_header, box_payload_bytes) = BoxHeader::decode_header_and_payload(&bytes[pos..])
            .expect("fmp4 segment should be valid");

        // length of box = length of header + length of bytes
        let box_len = box_header.external_size() + box_payload_bytes.len();
        let start = pos;
        pos += box_len;

        let is_moof = box_header.box_type == MoofBox::TYPE;
        let byte_range = (start..pos).into();
        Some((is_moof, segment.clone(), byte_range))
    })
}

fn patch(first_dts: &mut Option<u64>, moof_bytes: &[u8]) -> Vec<u8> {
    let (mut moof, _) = MoofBox::decode(moof_bytes).expect("moof should be valid");
    let first_dts = *first_dts.get_or_insert_with(|| {
        moof.traf_boxes
            .iter()
            .map(|traf_box| {
                let tfdt_box = traf_box
                    .tfdt_box
                    .as_ref()
                    .expect("tfdt box should exist in traf");
                tfdt_box.base_media_decode_time
            })
            .min()
            .expect("traf boxes should exist in moof")
    });

    for traf_box in &mut moof.traf_boxes {
        let tfdt_box = traf_box
            .tfdt_box
            .as_mut()
            .expect("tfdt box should exist in traf");
        tfdt_box.base_media_decode_time -= first_dts;
    }

    // total length shouldn't change
    let mut out = vec![0; moof_bytes.len()];
    let written = moof
        .encode(&mut out)
        .expect("modified moof should be valid");
    assert_eq!(
        moof_bytes.len(),
        written,
        "modified moof should have same length as original"
    );

    out
}
