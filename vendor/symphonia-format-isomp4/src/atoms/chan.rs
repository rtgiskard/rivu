// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use symphonia_core::audio::Position;

use crate::atoms::{Atom, AtomHeader, AtomIterator, ReadAtom, Result};

const USE_DESCRIPTIONS: u32 = 0;
const USE_BITMAP: u32 = 1 << 16;
const MONO: u32 = (100 << 16) | 1;
const DESCRIPTION_SIZE: u64 = 20;

/// QuickTime audio channel layout atom.
pub(super) struct ChanAtom {
    pub(super) mono_position: Option<Position>,
}

impl Atom for ChanAtom {
    fn read<R: ReadAtom>(it: &mut AtomIterator<R>, header: &AtomHeader) -> Result<Self> {
        Ok(Self { mono_position: read_mono_position(it, header.data_size().unwrap_or(0))? })
    }
}

fn read_mono_position<R: ReadAtom>(it: &mut AtomIterator<R>, size: u64) -> Result<Option<Position>> {
    const FIXED_SIZE: u64 = 16;
    if size < FIXED_SIZE {
        return Ok(None);
    }
    let (version, _) = it.read_extended_header()?;
    if version != 0 {
        return Ok(None);
    }

    let tag = it.read_u32()?;
    let bitmap = it.read_u32()?;
    let count = it.read_u32()?;
    if u64::from(count) * DESCRIPTION_SIZE > size - FIXED_SIZE {
        return Ok(None);
    }

    Ok(match tag {
        MONO => Some(Position::FRONT_CENTER),
        USE_BITMAP if bitmap.is_power_of_two() => bitmap_position(bitmap),
        USE_DESCRIPTIONS if count == 1 => {
            let label = it.read_u32()?;
            // Consume the flags and coordinates of the complete description.
            it.ignore_bytes(DESCRIPTION_SIZE - 4)?;
            label_position(label)
        }
        _ => None,
    })
}

fn bitmap_position(bitmap: u32) -> Option<Position> {
    // Core Audio and WAVE assign the first 18 positions to the same bits.
    match bitmap.trailing_zeros() {
        21 => Some(Position::TOP_SIDE_LEFT),
        23 => Some(Position::TOP_SIDE_RIGHT),
        24 => Some(Position::TOP_REAR_LEFT),
        25 => Some(Position::TOP_REAR_CENTER),
        26 => Some(Position::TOP_REAR_RIGHT),
        _ => Position::from_wave_channel_mask(bitmap),
    }
}

fn label_position(label: u32) -> Option<Position> {
    match label {
        1..=18 => Position::from_wave_channel_mask(1 << (label - 1)),
        33 => Some(Position::REAR_LEFT),
        34 => Some(Position::REAR_RIGHT),
        35 => Some(Position::FRONT_LEFT_WIDE),
        36 => Some(Position::FRONT_RIGHT_WIDE),
        37 => Some(Position::LFE2),
        42 => Some(Position::FRONT_CENTER),
        49 => Some(Position::TOP_SIDE_LEFT),
        51 => Some(Position::TOP_SIDE_RIGHT),
        52 => Some(Position::TOP_REAR_LEFT),
        53 => Some(Position::TOP_REAR_CENTER),
        54 => Some(Position::TOP_REAR_RIGHT),
        57 => Some(Position::BOTTOM_FRONT_LEFT),
        58 => Some(Position::BOTTOM_FRONT_RIGHT),
        59 => Some(Position::BOTTOM_FRONT_CENTER),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use symphonia_core::io::{MediaSourceStream, MediaSourceStreamOptions};

    use super::*;

    fn read_chan(payload: &[u32]) -> Option<Position> {
        let atom_size = 8 + 4 * payload.len() as u32;
        let mut data = Vec::from(atom_size.to_be_bytes());
        data.extend_from_slice(b"chan");
        data.extend(payload.iter().flat_map(|word| word.to_be_bytes()));
        let stream = MediaSourceStream::new(
            Box::new(Cursor::new(data)),
            MediaSourceStreamOptions::default(),
        );
        let mut it = AtomIterator::new(stream, Some(u64::from(atom_size)));
        assert!(matches!(it.next_header(), Ok(Some(_))));
        it.read_atom::<ChanAtom>().ok().expect("valid chan atom").mono_position
    }

    #[test]
    fn reads_mono_tag_and_loudspeaker_description() {
        assert_eq!(read_chan(&[0, (100 << 16) | 1, 0, 0]), Some(Position::FRONT_CENTER));
        assert_eq!(read_chan(&[0, 0, 0, 1, 2, 0, 0, 0, 0]), Some(Position::FRONT_RIGHT));
        assert_eq!(read_chan(&[0, 0, 0, 1, 33, 0, 0, 0, 0]), Some(Position::REAR_LEFT));
        assert_eq!(read_chan(&[0, 0, 0, 1, 34, 0, 0, 0, 0]), Some(Position::REAR_RIGHT));
        assert_eq!(read_chan(&[0, 0, 0, 1, 42, 0, 0, 0, 0]), Some(Position::FRONT_CENTER));
    }

    #[test]
    fn ignores_layouts_without_one_recognized_speaker() {
        assert_eq!(read_chan(&[0, 0, 0, 1, 100, 1, 0, 0, 0]), None);
        assert_eq!(read_chan(&[0, 1 << 16, 3, 0]), None);
        assert_eq!(read_chan(&[0, 1 << 16, 1 << 22, 0]), None);
    }

    #[test]
    fn ignores_truncated_layouts() {
        assert_eq!(read_chan(&[0, (100 << 16) | 1, 0]), None);
        assert_eq!(read_chan(&[0, 0, 0, 1, 2, 0, 0, 0]), None);
        assert_eq!(read_chan(&[0, (100 << 16) | 1, 0, u32::MAX]), None);
    }
}
