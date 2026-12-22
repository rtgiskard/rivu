//! Shared metadata readers and explicit, atomic file edits.

#[cfg(feature = "artwork")]
pub mod artwork;

mod dsd;
mod writer;
mod xattrs;

#[cfg(any(test, feature = "test-support"))]
mod fixtures;

#[cfg(test)]
mod tests;

pub use writer::{
    EditFailure, EditFailureOutcome, EditOutcome, EditReport, JsonPath, TagPatch, WrittenSource,
    edit_file, edit_file_with_source,
};

use serde::{Deserialize, Serialize};

pub use rivu_format::tags::{TagEncoding, TagValues};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Tags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub release_date: Option<String>,
    pub track_number: Option<u32>,
    pub disc_number: Option<u32>,
    pub replaygain_track_gain: Option<f64>,
}

use anyhow::Result;
use lofty::{
    config::{GlobalOptions, ParseOptions, ParsingMode, apply_global_options},
    file::{FileType, TaggedFileExt},
    probe::Probe,
    tag::{ItemKey, Tag},
};
use rivu_utils::regular_file::RegularFile;
use std::{
    fs::File,
    io::{BufRead, BufReader, Seek, SeekFrom},
};

pub(crate) fn configure_lofty(preserve_format_items: bool) {
    apply_global_options(
        GlobalOptions::new()
            .allocation_limit(128 * 1024 * 1024)
            .preserve_format_specific_items(preserve_format_items),
    );
}

pub(crate) fn options(pictures: bool) -> ParseOptions {
    ParseOptions::new()
        .read_properties(false)
        .read_cover_art(pictures)
        .parsing_mode(ParsingMode::Strict)
        .implicit_conversions(false)
}

pub(crate) fn detect(mut file: &File) -> Result<Option<FileType>> {
    file.rewind()?;
    let probe = Probe::new(file).guess_file_type()?;
    Ok(probe.file_type())
}

fn text_values(tag: &Tag, key: ItemKey) -> impl Iterator<Item = &str> {
    tag.get_strings(key)
        .flat_map(|s| s.split('\0'))
        .map(str::trim)
}

fn first(tag: &Tag, key: ItemKey) -> Option<&str> {
    text_values(tag, key).find(|s| !s.is_empty())
}

fn positive(value: &str) -> Option<u32> {
    value.trim().parse().ok().filter(|&n| n > 0)
}

fn number_pair(tag: &Tag, key: ItemKey) -> Option<(u32, Option<&str>)> {
    text_values(tag, key).find_map(|value| {
        let mut parts = value.split('/');
        Some((positive(parts.next()?)?, parts.next()))
    })
}

fn positive_number(tag: &Tag, key: ItemKey) -> Option<u32> {
    number_pair(tag, key).map(|(number, _)| number)
}

const DATE_KEYS: [ItemKey; 3] = [ItemKey::ReleaseDate, ItemKey::RecordingDate, ItemKey::Year];

fn release_date(tag: &Tag) -> Option<(usize, &str)> {
    DATE_KEYS
        .into_iter()
        .enumerate()
        .find_map(|(rank, key)| first(tag, key).map(|value| (rank, value)))
}

fn finite_number(value: &str) -> Option<f64> {
    value.parse::<f64>().ok().filter(|value| value.is_finite())
}

fn replaygain_number(tag: &Tag) -> Option<f64> {
    text_values(tag, ItemKey::ReplayGainTrackGain).find_map(|value| {
        let value = if value
            .as_bytes()
            .last_chunk::<2>()
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b"db"))
        {
            value[..value.len() - 2].trim_end()
        } else {
            value
        };
        finite_number(value)
    })
}

fn fill_descriptive(result: &mut Tags, tag: &Tag) {
    if result.title.is_none() {
        result.title = first(tag, ItemKey::TrackTitle).map(str::to_owned);
    }
    if result.artist.is_none() {
        result.artist = first(tag, ItemKey::TrackArtist).map(str::to_owned);
    }
    if result.album.is_none() {
        result.album = first(tag, ItemKey::AlbumTitle).map(str::to_owned);
    }
    if result.release_date.is_none() {
        result.release_date = release_date(tag).map(|(_, value)| value.to_owned());
    }
    if result.replaygain_track_gain.is_none() {
        result.replaygain_track_gain = replaygain_number(tag);
    }
}

/// Content-detected descriptive tags; `None` means Lofty does not support this
/// container, not that tags are absent. Audio properties and pictures are skipped.
/// The encoding override applies only to ID3 text marked Latin-1. Invalid byte
/// sequences in that text are errors.
pub fn read_tags(file: &RegularFile, encoding: TagEncoding) -> Result<Option<Tags>> {
    read_descriptive_tags(file.as_file(), encoding)
}

fn read_descriptive_tags(file: &File, encoding: TagEncoding) -> Result<Option<Tags>> {
    let mut tags = Tags::default();
    Ok(read_tags_and_peak(file, encoding, Some(&mut tags), false)?.map(|_| tags))
}

/// Read descriptive tags and the separate runtime playback peak.
/// Unsupported containers return None.
pub fn read_playback_tags(file: &RegularFile) -> Result<Option<(Tags, Option<f64>)>> {
    let mut tags = Tags::default();
    Ok(
        read_tags_and_peak(file.as_file(), TagEncoding::Declared, Some(&mut tags), true)?
            .map(|peak| (tags, peak)),
    )
}

/// Read only the runtime peak. Unsupported containers and missing peaks return None.
pub fn read_playback_peak(file: &RegularFile) -> Result<Option<f64>> {
    Ok(read_tags_and_peak(file.as_file(), TagEncoding::Declared, None, true)?.flatten())
}

// Primary format wins; other native tags fill only missing fields.
fn ordered_tags(parsed: &lofty::file::TaggedFile) -> impl Iterator<Item = &Tag> {
    parsed.primary_tag().into_iter().chain(
        parsed
            .tags()
            .iter()
            .filter(|t| t.tag_type() != parsed.primary_tag_type()),
    )
}

fn playback_peak(tag: &Tag) -> Option<f64> {
    text_values(tag, ItemKey::ReplayGainTrackPeak)
        .find_map(|value| finite_number(value).filter(|peak| *peak > 0.0))
}

fn read_tags_and_peak(
    file: &File,
    encoding: TagEncoding,
    mut descriptive: Option<&mut Tags>,
    read_peak: bool,
) -> Result<Option<Option<f64>>> {
    configure_lofty(false);
    let Some(kind) = detect(file)? else {
        return Ok(None);
    };
    let parsed = read_with_encoding(file, kind, encoding, descriptive.is_some(), false)?;
    let mut peak = None;
    for tag in ordered_tags(&parsed) {
        if let Some(tags) = descriptive.as_deref_mut() {
            fill_descriptive(tags, tag);
            tags.track_number = tags
                .track_number
                .or_else(|| positive_number(tag, ItemKey::TrackNumber));
            tags.disc_number = tags
                .disc_number
                .or_else(|| positive_number(tag, ItemKey::DiscNumber));
        }
        if read_peak && peak.is_none() {
            peak = playback_peak(tag);
            if peak.is_some() && descriptive.is_none() {
                break;
            }
        }
    }
    Ok(Some(peak))
}

fn read_with_encoding(
    mut file: &File,
    kind: FileType,
    encoding: TagEncoding,
    preserve_order: bool,
    pictures: bool,
) -> Result<lofty::file::TaggedFile> {
    use lofty::file::AudioFile;
    file.rewind()?;
    let reader = &mut BufReader::new(file);
    if kind == FileType::Flac && preserve_order {
        return read_flac_tags(reader, encoding, pictures);
    }
    // Vorbis numbering conversions overwrite duplicate values. Keep legacy
    // date conversion enabled for containers that carry ID3 tags.
    let options = options(pictures).implicit_conversions(!matches!(
        kind,
        FileType::Opus | FileType::Vorbis | FileType::Speex
    ));
    if encoding == TagEncoding::Declared {
        return Ok(Probe::with_file_type(reader, kind)
            .options(options)
            .read()?);
    }
    macro_rules! read {
        ($ty:ty) => {{
            let mut parsed = <$ty>::read_from(reader, options)?;
            if let Some(id3) = parsed.id3v2_mut() {
                recover_id3_text(id3, encoding)?;
            }
            parsed.into()
        }};
    }
    Ok(match kind {
        FileType::Mpeg => read!(lofty::mpeg::MpegFile),
        FileType::Aac => read!(lofty::aac::AacFile),
        FileType::Wav => read!(lofty::iff::wav::WavFile),
        FileType::Aiff => read!(lofty::iff::aiff::AiffFile),
        FileType::Dsf => read!(lofty::dsf::DsfFile),
        FileType::Dff => read!(lofty::iff::dff::DffFile),
        FileType::Ape => read!(lofty::ape::ApeFile),
        FileType::Mpc => read!(lofty::musepack::MpcFile),
        _ => Probe::with_file_type(reader, kind)
            .options(options)
            .read()?,
    })
}

fn read_flac_tags(
    reader: &mut (impl BufRead + Seek),
    encoding: TagEncoding,
    pictures: bool,
) -> Result<lofty::file::TaggedFile> {
    use lofty::{file::AudioFile, flac::FlacFile, id3::v2::util::synchsafe::SynchsafeInteger};

    let Some(header) = reader
        .fill_buf()?
        .first_chunk::<10>()
        .filter(|header| header.starts_with(b"ID3"))
    else {
        return Ok(FlacFile::read_from(reader, options(pictures))?.into());
    };
    // A leading ID3v2 tag needs implicit legacy date conversion. Read the
    // native FLAC stream separately to keep its Vorbis numbers in file order.
    let id3_size = u64::from(u32::from_be_bytes(header[6..].try_into()?).unsynch());
    let legacy_dates = header[3] == 3;
    let mut parsed =
        FlacFile::read_from(reader, options(pictures).implicit_conversions(legacy_dates))?;
    if let Some(mut id3) = parsed.remove_id3v2() {
        recover_id3_text(&mut id3, encoding)?;
        if legacy_dates && parsed.vorbis_comments().is_some() {
            drop(parsed);
            let footer_size = if id3.flags().footer { 10 } else { 0 };
            reader.seek(SeekFrom::Start(10 + id3_size + footer_size))?;
            parsed = FlacFile::read_from(reader, options(pictures))?;
        }
        parsed.set_id3v2(id3);
    }
    Ok(parsed.into())
}

fn recover_id3_text(tag: &mut lofty::id3::v2::Id3v2Tag, encoding: TagEncoding) -> Result<()> {
    use lofty::{TextEncoding, id3::v2::Frame};
    let codec = match encoding {
        TagEncoding::Declared => return Ok(()),
        TagEncoding::Utf8 => encoding_rs::UTF_8,
        TagEncoding::Gb18030 => encoding_rs::GB18030,
        TagEncoding::Big5 => encoding_rs::BIG5,
        TagEncoding::ShiftJis => encoding_rs::SHIFT_JIS,
        TagEncoding::EucKr => encoding_rs::EUC_KR,
        TagEncoding::Windows1252 => encoding_rs::WINDOWS_1252,
        TagEncoding::Windows1251 => encoding_rs::WINDOWS_1251,
    };
    let recover = |value: &mut std::borrow::Cow<'_, str>| -> Result<()> {
        if value.is_ascii() {
            return Ok(());
        }
        // Lofty's Latin-1 decoder maps each byte directly to its scalar.
        let bytes = value
            .chars()
            .map(|c| u8::try_from(u32::from(c)).map_err(anyhow::Error::from))
            .collect::<Result<Vec<_>>>()?;
        let decoded = codec
            .decode_without_bom_handling_and_without_replacement(&bytes)
            .ok_or_else(|| anyhow::anyhow!("Invalid {} bytes in Latin-1 ID3 text", codec.name()))?;
        *value = decoded.into_owned().into();
        Ok(())
    };
    let original = std::mem::take(tag);
    for mut frame in original {
        match &mut frame {
            Frame::Text(text) if text.encoding == TextEncoding::Latin1 => {
                recover(&mut text.value)?;
                text.encoding = TextEncoding::UTF8;
            }
            Frame::UserText(text) if text.encoding == TextEncoding::Latin1 => {
                recover(&mut text.description)?;
                recover(&mut text.content)?;
                text.encoding = TextEncoding::UTF8;
            }
            _ => {}
        }
        tag.insert(frame);
    }
    Ok(())
}

/// Read the first nonblank embedded lyric text, preferring the container's
/// primary tag. The byte limit applies to decoded UTF-8; audio properties and
/// artwork are not read. Unsupported containers return no lyrics.
pub fn read_lyrics(file: &RegularFile, limit: usize) -> Result<Option<String>> {
    configure_lofty(false);
    let file = file.as_file();
    let Some(kind) = detect(file)? else {
        return Ok(None);
    };
    let parsed = read_with_encoding(file, kind, TagEncoding::Declared, false, false)?;
    let mut oversized = false;
    for tag in ordered_tags(&parsed) {
        for key in [ItemKey::Lyrics, ItemKey::UnsyncLyrics] {
            for text in text_values(tag, key).filter(|text| !text.is_empty()) {
                if text.len() <= limit {
                    return Ok(Some(text.to_owned()));
                }
                oversized = true;
            }
        }
    }
    anyhow::ensure!(!oversized, "embedded lyrics exceed the {limit}-byte limit");
    Ok(None)
}

/// Offer front covers before other embedded pictures to `select`, returning the
/// first accepted result. Empty pictures and pictures exceeding `limit` after
/// parsing are skipped. Unsupported containers return no artwork.
pub fn read_artwork<T>(
    file: &RegularFile,
    limit: usize,
    mut select: impl FnMut(&[u8]) -> Option<T>,
) -> Result<Option<T>> {
    configure_lofty(false);
    let mut file = file.as_file();
    let Some(kind) = detect(file)? else {
        return Ok(None);
    };
    file.rewind()?;
    let parsed = Probe::with_file_type(BufReader::new(file), kind)
        .options(options(true).implicit_conversions(true))
        .read()?;
    for front in [true, false] {
        for picture in parsed.tags().iter().flat_map(|tag| tag.pictures()) {
            if (picture.pic_type() == lofty::picture::PictureType::CoverFront) != front
                || picture.data().is_empty()
                || picture.data().len() > limit
            {
                continue;
            }
            if let Some(selected) = select(picture.data()) {
                return Ok(Some(selected));
            }
        }
    }
    Ok(None)
}
