// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use symphonia_common::xiph::audio::flac::{MetadataBlockHeader, MetadataBlockType, StreamInfo};
use symphonia_core::codecs::audio::VerificationCheck;
use symphonia_core::codecs::audio::well_known::CODEC_ID_FLAC;
use symphonia_core::io::{BufReader, ScopedStream};
use symphonia_metadata::embedded::flac::{FlacChannelMasks, read_flac_channel_masks};

use crate::atoms::stsd::AudioSampleEntry;
use crate::atoms::{
    Atom, AtomHeader, AtomIterator, ReadAtom, Result, decode_error, unsupported_error,
};

/// FLAC atom.
#[allow(dead_code)]
#[derive(Debug)]
pub struct FlacAtom {
    /// FLAC stream info block.
    stream_info: StreamInfo,
    /// FLAC extra data.
    extra_data: Box<[u8]>,
}

impl Atom for FlacAtom {
    fn read<R: ReadAtom>(it: &mut AtomIterator<R>, _header: &AtomHeader) -> Result<Self> {
        let (version, flags) = it.read_extended_header()?;

        if version != 0 {
            return unsupported_error("isomp4 (flac): unsupported flac version");
        }

        if flags != 0 {
            return decode_error("isomp4 (flac): flags not zero");
        }

        // The first block must be the stream information block.
        let mut block_header =
            MetadataBlockHeader::read(&mut BufReader::new(&it.read_quad_bytes()?))?;

        if block_header.block_type != MetadataBlockType::StreamInfo {
            return decode_error("isomp4 (flac): first block is not stream info");
        }

        // Ensure the block length is correct for a stream information block before allocating a
        // buffer for it.
        if !StreamInfo::is_valid_size(u64::from(block_header.block_len)) {
            return decode_error("isomp4 (flac): invalid stream info block length");
        }

        let extra_data = it.read_boxed_slice_exact(block_header.block_len as usize)?;
        let mut stream_info = StreamInfo::read(&mut BufReader::new(&extra_data))?;

        let mut masks = FlacChannelMasks::default();
        while !block_header.is_last && it.data_left()?.is_some_and(|remaining| remaining != 0) {
            block_header = MetadataBlockHeader::read(&mut BufReader::new(&it.read_quad_bytes()?))?;
            let len = u64::from(block_header.block_len);

            if block_header.block_type == MetadataBlockType::VorbisComment {
                // Check the atom bound before constraining reads to the comment block itself.
                it.ensure_parent_atom_data(len)?;
                let mut block = ScopedStream::new(&mut it.reader, len);
                read_flac_channel_masks(&mut block, &mut masks)?;
                block.ignore()?;
            }
            else {
                it.ignore_bytes(len)?;
            }
        }
        if let Some(layout) = masks.layout(stream_info.channels.count()) {
            stream_info.channels = layout;
        }

        Ok(FlacAtom { stream_info, extra_data })
    }
}

impl FlacAtom {
    pub fn fill_audio_sample_entry(self, entry: &mut AudioSampleEntry) {
        entry.codec_id = CODEC_ID_FLAC;
        entry.sample_rate = self.stream_info.sample_rate as f64;
        entry.bits_per_sample = Some(self.stream_info.bits_per_sample);
        entry.channels = Some(self.stream_info.channels);
        entry.extra_data = Some(self.extra_data);

        if let Some(md5) = self.stream_info.md5 {
            entry.verification_check = Some(VerificationCheck::Md5(md5));
        }
    }
}
