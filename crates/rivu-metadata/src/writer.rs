mod id3;

use crate::{Tags, configure_lofty, detect, options};
use anyhow::{Context, Result, ensure};
use id3::normalize_id3;
use lofty::{
    config::WriteOptions,
    file::{FileType, TaggedFile, TaggedFileExt},
    id3::v2::Id3v2Tag,
    tag::{ItemKey, Tag, TagExt, TagType},
};
use rivu_format::tags::TagValuesRef;
use serde::Serialize;
use std::{
    fs::{self, File, Metadata},
    io::{self, Read, Seek, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

/// Lossless JSON representation for offline source-tag paths.
/// UTF-8 paths remain strings; other Unix paths expose their original bytes.
pub struct JsonPath<'a>(pub &'a Path);

impl Serialize for JsonPath<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        if let Some(path) = self.0.to_str() {
            serializer.serialize_str(path)
        } else {
            use serde::ser::SerializeStruct;
            let mut value = serializer.serialize_struct("UnixPath", 1)?;
            value.serialize_field("unix_bytes", self.0.as_os_str().as_bytes())?;
            value.end()
        }
    }
}

fn serialize_path<S: serde::Serializer>(
    path: &Path,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    JsonPath(path).serialize(serializer)
}

/// `None` leaves a field untouched; an empty string removes a text field.
/// For numeric fields, `Some(None)` clears and `Some(Some(n))` sets a value.
/// Track/disc numbers are positive; ReplayGain track gain is finite.
#[derive(Clone, Debug, Default)]
pub struct TagPatch {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub release_date: Option<String>,
    pub track_number: Option<Option<u32>>,
    pub disc_number: Option<Option<u32>>,
    pub replaygain_track_gain: Option<Option<f64>>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum EditOutcome {
    Unchanged,
    Replaced,
}

#[derive(Clone, Debug)]
pub struct WrittenSource {
    pub fingerprint: [u8; 32],
    pub file_size: u64,
    pub modified_ns: i64,
}

impl WrittenSource {
    fn new(metadata: &Metadata, fingerprint: [u8; 32]) -> Result<Self> {
        let modified_ns = rivu_utils::regular_file::modified_unix_ns(metadata.modified()?)
            .context("Written metadata timestamp is outside signed Unix nanoseconds")?;
        Ok(Self {
            fingerprint,
            file_size: metadata.len(),
            modified_ns,
        })
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct EditReport {
    #[serde(serialize_with = "serialize_path")]
    pub path: PathBuf,
    #[serde(flatten)]
    pub outcome: EditOutcome,
    pub tags: crate::Tags,
}

impl EditReport {
    pub fn changed(&self) -> bool {
        matches!(self.outcome, EditOutcome::Replaced)
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum EditFailureOutcome {
    BeforeReplace,
}

#[derive(Debug, Serialize)]
pub struct EditFailure {
    #[serde(serialize_with = "serialize_path")]
    pub path: PathBuf,
    #[serde(flatten)]
    pub outcome: EditFailureOutcome,
    #[serde(serialize_with = "serialize_edit_error")]
    error: anyhow::Error,
}

fn serialize_edit_error<S: serde::Serializer>(
    error: &anyhow::Error,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_str(&format!("{error:#}"))
}

impl std::fmt::Display for EditFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: {:#}; source was not replaced",
            self.path.display(),
            self.error
        )
    }
}

impl std::error::Error for EditFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error.as_ref())
    }
}

fn text(value: &str) -> &str {
    value.trim_matches('\0').trim()
}

fn validate_patch(patch: &TagPatch, current: &Tags) -> Result<()> {
    if let Some(value) = patch
        .release_date
        .as_deref()
        .map(text)
        .filter(|s| !s.is_empty() && Some(*s) != current.release_date.as_deref())
    {
        ensure!(
            matches!(value.len(), 4 | 7 | 10),
            "Release date must be YYYY, YYYY-MM, or YYYY-MM-DD"
        );
        let date: lofty::tag::items::Timestamp = value.parse().context("Invalid release date")?;
        ensure!(
            date.to_string() == value,
            "Release date must be YYYY, YYYY-MM, or YYYY-MM-DD"
        );
    }
    for number in [patch.track_number, patch.disc_number]
        .into_iter()
        .flatten()
        .flatten()
    {
        ensure!(number > 0, "Track and disc numbers must be positive");
    }
    if let Some(Some(value)) = patch.replaygain_track_gain {
        ensure!(value.is_finite(), "ReplayGain gain must be finite");
    }
    Ok(())
}

// Capture the effective values before merging native tags. Merging can itself
// change precedence, so the merged Tag is not a trustworthy verification baseline.
#[derive(Default)]
struct EditValues {
    tags: Tags,
    track_total: Option<u32>,
    disc_total: Option<u32>,
    peak: Option<f64>,
}

fn numbers(tag: &Tag, number: ItemKey, total: ItemKey) -> (Option<u32>, Option<u32>) {
    let pair = crate::number_pair(tag, number);
    let count = crate::positive_number(tag, total).or_else(|| crate::positive(pair?.1?));
    (pair.map(|(n, _)| n), count)
}

impl EditValues {
    fn read(parsed: &TaggedFile) -> Self {
        let mut values = Self::default();
        for tag in crate::ordered_tags(parsed) {
            crate::fill_descriptive(&mut values.tags, tag);
            let (track, tracks) = numbers(tag, ItemKey::TrackNumber, ItemKey::TrackTotal);
            let (disc, discs) = numbers(tag, ItemKey::DiscNumber, ItemKey::DiscTotal);
            values.tags.track_number = values.tags.track_number.or(track);
            values.tags.disc_number = values.tags.disc_number.or(disc);
            values.track_total = values.track_total.or(tracks);
            values.disc_total = values.disc_total.or(discs);
            values.peak = values.peak.or_else(|| crate::playback_peak(tag));
        }
        values
    }

    fn view(&self) -> TagValuesRef<'_> {
        let tags = &self.tags;
        TagValuesRef {
            title: tags.title.as_deref().unwrap_or_default(),
            artist: tags.artist.as_deref().unwrap_or_default(),
            album: tags.album.as_deref().unwrap_or_default(),
            release_date: tags.release_date.as_deref(),
            track_number: tags.track_number,
            disc_number: tags.disc_number,
            replaygain_track_gain: tags.replaygain_track_gain,
        }
    }
}

fn edited<'a>(old: TagValuesRef<'a>, patch: &'a TagPatch) -> TagValuesRef<'a> {
    TagValuesRef {
        title: patch.title.as_deref().map_or(old.title, text),
        artist: patch.artist.as_deref().map_or(old.artist, text),
        album: patch.album.as_deref().map_or(old.album, text),
        release_date: patch
            .release_date
            .as_deref()
            .map(text)
            .or(old.release_date)
            .filter(|s| !s.is_empty()),
        track_number: patch.track_number.unwrap_or(old.track_number),
        disc_number: patch.disc_number.unwrap_or(old.disc_number),
        replaygain_track_gain: patch
            .replaygain_track_gain
            .unwrap_or(old.replaygain_track_gain),
    }
}

fn patch_tag(tag: &mut Tag, before: &EditValues, expected: TagValuesRef<'_>, merged: bool) {
    let old = before.view();
    for (original, value, key) in [
        (old.title, expected.title, ItemKey::TrackTitle),
        (old.artist, expected.artist, ItemKey::TrackArtist),
        (old.album, expected.album, ItemKey::AlbumTitle),
    ] {
        if original != value {
            tag.remove_key(key);
            if !value.is_empty() {
                tag.insert_text(key, value.to_owned());
            }
        }
    }
    if expected.release_date != old.release_date {
        for key in crate::DATE_KEYS {
            tag.remove_key(key);
        }
        if let Some(value) = expected.release_date {
            tag.insert_text(ItemKey::RecordingDate, value.to_owned());
        }
    }
    // Vorbis accepts ordered raw values, including "03/12". Only split them
    // when replacing the number or converting to a single-valued native pair.
    let canonicalize = tag.tag_type() == TagType::Ape;
    for (number, count, original, wanted, total) in [
        (
            ItemKey::TrackNumber,
            ItemKey::TrackTotal,
            old.track_number,
            expected.track_number,
            before.track_total,
        ),
        (
            ItemKey::DiscNumber,
            ItemKey::DiscTotal,
            old.disc_number,
            expected.disc_number,
            before.disc_total,
        ),
    ] {
        let (current, current_total) = if merged {
            numbers(tag, number, count)
        } else {
            (original, total)
        };
        let replace = canonicalize || current != wanted;
        if replace {
            if let Some(value) = wanted {
                tag.insert_text(number, value.to_string());
            } else if current.is_some() {
                tag.remove_key(number);
            }
        }
        if let Some(value) = total
            && (canonicalize
                || current_total != total
                || (replace && crate::positive_number(tag, count).is_none()))
        {
            tag.insert_text(count, value.to_string());
        }
    }
    if expected.replaygain_track_gain != old.replaygain_track_gain {
        tag.remove_key(ItemKey::ReplayGainTrackGain);
        if let Some(value) = expected.replaygain_track_gain {
            tag.insert_text(ItemKey::ReplayGainTrackGain, format!("{value} dB"));
        }
    }
}

fn read_target(file: &File, kind: FileType) -> Result<(Tag, Vec<TagType>, EditValues)> {
    configure_lofty(true);
    let mut parsed =
        crate::read_with_encoding(file, kind, crate::TagEncoding::Declared, true, true)?;
    let before = EditValues::read(&parsed);
    let target_type = kind.primary_tag_type();
    ensure!(
        kind.tag_support(target_type).is_writable(),
        "Unsupported metadata write format"
    );
    let mut target = parsed
        .remove(target_type)
        .unwrap_or_else(|| Tag::new(target_type));
    let mut secondary = Vec::new();
    while let Some(kind) = parsed.tags().first().map(Tag::tag_type) {
        let mut tag = parsed.remove(kind).expect("tag type was present");
        if !secondary.contains(&tag.tag_type()) {
            secondary.push(tag.tag_type());
        }
        // Numbers are applied from the effective pairs in patch_tag. A date
        // alias in a secondary tag must not outrank the primary date.
        let protected_dates =
            crate::release_date(&target).map_or(&[][..], |(rank, _)| &crate::DATE_KEYS[..=rank]);
        for item in tag.items() {
            if matches!(
                item.key(),
                ItemKey::TrackNumber
                    | ItemKey::DiscNumber
                    | ItemKey::TrackTotal
                    | ItemKey::DiscTotal
            ) || protected_dates.contains(&item.key())
            {
                continue;
            }
            if !target.items().any(|existing| existing == item) {
                target.push(item.clone());
            }
        }
        let mut index = 0;
        while index < tag.pictures().len() {
            if target.pictures().contains(&tag.pictures()[index]) {
                index += 1;
            } else {
                target.push_picture(tag.remove_picture(index));
            }
        }
    }
    // ID3v1 Year has no direct mapping to ID3v2.
    if let Some(date) = &before.tags.release_date
        && crate::release_date(&target).is_none()
    {
        target.insert_text(ItemKey::RecordingDate, date.clone());
    }
    Ok((target, secondary, before))
}

fn write_options() -> WriteOptions {
    WriteOptions::new()
        .use_id3v23(false)
        .lossy_text_encoding(false)
        .parse_options(options(true).implicit_conversions(true))
}

enum NativeTarget {
    Id3(Id3v2Tag),
    Other(Tag),
}

fn write_target(tag: NativeTarget, secondary: &[TagType], file: &mut File) -> Result<()> {
    let options = write_options();
    // Lofty's remove_others option currently has no writer implementation.
    // Explicit removals also cover read-only leading ID3 tags in FLAC/APE/MPC.
    for kind in secondary {
        file.rewind()?;
        kind.remove_from(file, options)?;
    }
    file.rewind()?;
    match tag {
        NativeTarget::Id3(tag) => tag.save_to(file, options)?,
        NativeTarget::Other(tag) => match tag.tag_type() {
            TagType::Ape => lofty::ape::ApeTag::from(tag).save_to(file, options)?,
            TagType::VorbisComments => {
                lofty::ogg::tag::VorbisComments::from(tag).save_to(file, options)?
            }
            TagType::Mp4Ilst => lofty::mp4::Ilst::from(tag).save_to(file, options)?,
            _ => anyhow::bail!("Unsupported native metadata target"),
        },
    }
    Ok(())
}

fn has_canonical_id3(file: &mut File, tag: &Id3v2Tag) -> Result<bool> {
    file.rewind()?;
    // Match the leading bytes using the same serializer as the native writer.
    let mut comparison = Id3Comparison {
        file,
        wrote_bytes: false,
        matches: true,
    };
    tag.dump_to(&mut comparison, write_options())?;
    Ok(comparison.matches && comparison.wrote_bytes)
}

struct Id3Comparison<'a> {
    file: &'a mut File,
    wrote_bytes: bool,
    matches: bool,
}

impl Write for Id3Comparison<'_> {
    fn write(&mut self, expected: &[u8]) -> io::Result<usize> {
        let len = expected.len();
        if !self.matches {
            return Ok(len);
        }
        self.wrote_bytes |= len != 0;
        let mut actual = [0; 8192];
        for bytes in expected.chunks(actual.len()) {
            let actual = &mut actual[..bytes.len()];
            if !read_probe_bytes(self.file, actual)? || actual != bytes {
                self.matches = false;
                break;
            }
        }
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn read_probe_bytes(file: &mut File, bytes: &mut [u8]) -> io::Result<bool> {
    match file.read_exact(bytes) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

fn identity(a: &Metadata, b: &Metadata) -> bool {
    a.is_file()
        && b.is_file()
        && rivu_utils::regular_file::FileStamp::from_metadata(a)
            == rivu_utils::regular_file::FileStamp::from_metadata(b)
        && a.nlink() == 1
        && b.nlink() == 1
        && a.mode() == b.mode()
        && a.uid() == b.uid()
        && a.gid() == b.gid()
}

fn validate(path: &Path, file: &File, original: &Metadata) -> Result<()> {
    ensure!(
        identity(original, &file.metadata()?) && identity(original, &fs::symlink_metadata(path)?),
        "Metadata source identity changed during edit"
    );
    Ok(())
}

fn copy_source(source: &mut File, destination: &mut File) -> Result<()> {
    use std::os::fd::AsRawFd;

    // FICLONE preserves independent file contents through copy-on-write. Both
    // descriptors stay open, and the destination is our unpublished temporary.
    if unsafe { libc::ioctl(destination.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) } == 0 {
        return Ok(());
    }
    // A failed clone must not leave data or offsets in the ordinary-copy path.
    destination.set_len(0)?;
    destination.rewind()?;
    source.rewind()?;
    std::io::copy(source, destination)?;
    Ok(())
}

fn same_bytes(a: &mut File, b: &mut File, mut hasher: Option<&mut blake3::Hasher>) -> Result<bool> {
    let mut same = a.metadata()?.len() == b.metadata()?.len();
    if !same && hasher.is_none() {
        return Ok(false);
    }
    if same {
        a.rewind()?;
    }
    b.rewind()?;
    let mut left = [0; 64 * 1024];
    let mut right = [0; 64 * 1024];
    loop {
        let len = b.read(&mut right)?;
        if len == 0 {
            return Ok(same);
        }
        if let Some(hasher) = &mut hasher {
            hasher.update(&right[..len]);
        }
        if same {
            a.read_exact(&mut left[..len])?;
            same = left[..len] == right[..len];
            if !same && hasher.is_none() {
                return Ok(false);
            }
        }
    }
}

/// Normalize to one native tag, patch descriptive and ReplayGain fields, and atomically
/// replace a same-directory temporary copy without transcoding audio or backups.
/// Conversion can discard unsupported native-only fields; requested values are
/// read back and validated before replacement.
pub fn edit_file(path: &Path, patch: &TagPatch) -> std::result::Result<EditReport, EditFailure> {
    edit_file_inner(path, patch, false)
        .map(|(report, _)| report)
        .map_err(|error| EditFailure {
            path: path.to_owned(),
            outcome: EditFailureOutcome::BeforeReplace,
            error,
        })
}

/// Edit source tags and capture the final content fingerprint for library updates.
pub fn edit_file_with_source(
    path: &Path,
    patch: &TagPatch,
) -> std::result::Result<(EditReport, WrittenSource), EditFailure> {
    edit_file_inner(path, patch, true)
        .map(|(report, source)| (report, source.expect("source capture was requested")))
        .map_err(|error| EditFailure {
            path: path.to_owned(),
            outcome: EditFailureOutcome::BeforeReplace,
            error,
        })
}

fn edit_file_inner(
    path: &Path,
    patch: &TagPatch,
    capture_source: bool,
) -> Result<(EditReport, Option<WrittenSource>)> {
    let original_path = fs::symlink_metadata(path).context("Inspecting metadata edit source")?;
    ensure!(
        original_path.is_file()
            && !original_path.file_type().is_symlink()
            && original_path.nlink() == 1,
        "Metadata editing requires an ordinary non-symlink file with one hard link"
    );
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()?;
    let target = parent.join(path.file_name().context("Missing metadata file name")?);
    let (mut file, original) = rivu_utils::regular_file::open_regular_file_with_metadata(&target)?;
    ensure!(
        !original.permissions().readonly(),
        "Metadata source is read-only"
    );
    ensure!(
        identity(&original_path, &original),
        "Metadata source changed while opening"
    );
    file.try_lock().context("Locking metadata edit source")?;
    let kind = detect(&file)?.context("Unsupported metadata write format")?;
    if kind == FileType::Dsf {
        crate::dsd::validate_dsf(&file, original.len())?;
    }
    let (mut tag, secondary, before) = read_target(&file, kind)?;
    validate_patch(patch, &before.tags)?;
    let mut hasher = capture_source.then(blake3::Hasher::new);
    let id3 = tag.tag_type() == TagType::Id3v2;
    let can_skip_write = !id3 || matches!(kind, FileType::Mpeg | FileType::Aac);
    let current = before.view();
    let expected = edited(current, patch);
    let same_requested = can_skip_write && secondary.is_empty() && expected == current;
    let native = if !id3 && same_requested {
        None
    } else {
        patch_tag(&mut tag, &before, expected, !secondary.is_empty());
        Some(if id3 {
            NativeTarget::Id3(normalize_id3(tag))
        } else {
            NativeTarget::Other(tag)
        })
    };
    let unchanged = match native.as_ref() {
        None => true,
        Some(NativeTarget::Id3(tag)) if same_requested => has_canonical_id3(&mut file, tag)?,
        _ => false,
    };
    if unchanged {
        if let Some(hasher) = &mut hasher {
            file.rewind()?;
            hasher.update_reader(&mut file)?;
        }
        let source = hasher
            .map(|hasher| WrittenSource::new(&original, *hasher.finalize().as_bytes()))
            .transpose()?;
        validate(&target, &file, &original)?;
        return Ok((
            EditReport {
                path: path.to_owned(),
                outcome: EditOutcome::Unchanged,
                tags: before.tags,
            },
            source,
        ));
    }
    validate(&target, &file, &original)?;
    let mut output = tempfile::Builder::new()
        .prefix(".rivu-metadata-")
        .tempfile_in(&parent)?;
    let output_metadata = output.as_file().metadata()?;
    ensure!(
        output_metadata.uid() == original.uid() && output_metadata.gid() == original.gid(),
        "Cannot preserve source ownership with atomic replacement"
    );
    copy_source(&mut file, output.as_file_mut())?;
    write_target(
        native.expect("changed tags have a native target"),
        &secondary,
        output.as_file_mut(),
    )
    .context("Writing native metadata to temporary copy")?;
    configure_lofty(false);
    ensure!(
        detect(output.as_file())? == Some(kind),
        "Written file changed metadata format"
    );
    let after = EditValues::read(&crate::read_with_encoding(
        output.as_file(),
        kind,
        crate::TagEncoding::Declared,
        true,
        false,
    )?);
    ensure!(
        after.view() == expected
            && after.track_total == before.track_total
            && after.disc_total == before.disc_total
            && after.peak == before.peak,
        "Written metadata does not match the requested edit"
    );
    let after = after.tags;
    validate(&target, &file, &original)?;
    let same = same_bytes(&mut file, output.as_file_mut(), hasher.as_mut())?;
    let source = hasher
        .map(|hasher| {
            let fingerprint = *hasher.finalize().as_bytes();
            if same {
                WrittenSource::new(&original, fingerprint)
            } else {
                WrittenSource::new(&output.as_file().metadata()?, fingerprint)
            }
        })
        .transpose()?;
    if same {
        validate(&target, &file, &original)?;
        return Ok((
            EditReport {
                path: path.to_owned(),
                outcome: EditOutcome::Unchanged,
                tags: after,
            },
            source,
        ));
    }
    output.as_file().set_permissions(original.permissions())?;
    crate::xattrs::copy(&file, output.as_file())?;
    validate(&target, &file, &original)?;
    output
        .persist(&target)
        .context("Replacing metadata source")?;
    Ok((
        EditReport {
            path: path.to_owned(),
            outcome: EditOutcome::Replaced,
            tags: after,
        },
        source,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_keeps_offsets_and_contents_independent_when_supported() {
        use std::{io::Write, os::fd::AsRawFd};

        // Keep anonymous temporary files on the checkout filesystem: /tmp
        // may be tmpfs even when the checkout supports reflinks.
        let cache = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut source = tempfile::tempfile_in(cache).unwrap();
        source.write_all(b"original source bytes").unwrap();
        let probe = tempfile::tempfile_in(cache).unwrap();
        if unsafe { libc::ioctl(probe.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) } != 0 {
            // Only the clone-specific assertions depend on filesystem support.
            let error = std::io::Error::last_os_error();
            assert!(
                matches!(
                    error.raw_os_error(),
                    Some(libc::EOPNOTSUPP | libc::ENOTTY | libc::EINVAL)
                ),
                "clone probe failed for a reason other than filesystem support: {error}"
            );
            return;
        }
        let mut destination = tempfile::tempfile_in(cache).unwrap();
        source.seek(std::io::SeekFrom::Start(3)).unwrap();
        copy_source(&mut source, &mut destination).unwrap();
        // Ordinary copying rewinds and consumes the source. An unchanged offset
        // proves this successful call took the real FICLONE path.
        assert_eq!(source.stream_position().unwrap(), 3);
        assert_eq!(destination.stream_position().unwrap(), 0);
        let mut bytes = Vec::new();
        destination.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"original source bytes");
        destination.rewind().unwrap();
        destination.write_all(b"modified").unwrap();
        source.rewind().unwrap();
        bytes.clear();
        source.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"original source bytes");
    }

    #[test]
    fn failed_clone_rewinds_and_truncates_before_real_copy() {
        use std::{io::Write, os::fd::AsRawFd};

        // procfs files cannot be reflinked, but support ordinary read/seek I/O.
        // This exercises a genuine kernel clone failure on every test filesystem.
        let expected = fs::read("/proc/version").unwrap();
        let mut source = File::open("/proc/version").unwrap();
        let mut destination = tempfile::tempfile().unwrap();
        destination
            .write_all(&vec![b'x'; expected.len() + 4096])
            .unwrap();
        assert_ne!(
            unsafe { libc::ioctl(destination.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) },
            0
        );
        source.seek(std::io::SeekFrom::Start(3)).unwrap();
        copy_source(&mut source, &mut destination).unwrap();
        destination.rewind().unwrap();
        let mut bytes = Vec::new();
        destination.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, expected);
    }

    #[test]
    fn comparison_without_fingerprint_stops_at_first_difference() {
        use std::io::Write;

        let len = 1024 * 1024;
        let mut source = tempfile::tempfile().unwrap();
        let mut written = tempfile::tempfile().unwrap();
        source.write_all(&vec![7; len]).unwrap();
        written.write_all(&vec![8; len]).unwrap();
        assert!(!same_bytes(&mut source, &mut written, None).unwrap());
        assert!(written.stream_position().unwrap() < len as u64);
        written.set_len(len as u64 + 1).unwrap();
        written.rewind().unwrap();
        assert!(!same_bytes(&mut source, &mut written, None).unwrap());
        assert_eq!(written.stream_position().unwrap(), 0);
    }

    #[test]
    fn comparison_hashes_all_output_bytes_after_difference() {
        use std::io::Write;

        let original = vec![7; 3 * 64 * 1024];
        for output in [
            original.clone(),
            {
                let mut bytes = original.clone();
                bytes[0] = 8;
                bytes[2 * 64 * 1024] = 9;
                bytes
            },
            vec![8; original.len() + 1],
            vec![8; original.len() - 1],
        ] {
            let mut source = tempfile::tempfile().unwrap();
            let mut written = tempfile::tempfile().unwrap();
            source.write_all(&original).unwrap();
            written.write_all(&output).unwrap();
            let mut hasher = blake3::Hasher::new();
            let same = same_bytes(&mut source, &mut written, Some(&mut hasher)).unwrap();
            assert_eq!(same, original == output);
            assert_eq!(
                hasher.finalize().as_bytes(),
                blake3::hash(&output).as_bytes()
            );
        }
    }

    #[test]
    fn descriptor_and_path_identity_must_both_match() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source");
        fs::write(&path, b"original").unwrap();
        let file = File::open(&path).unwrap();
        let original = file.metadata().unwrap();
        fs::rename(&path, dir.path().join("moved")).unwrap();
        fs::write(&path, b"original").unwrap();
        assert!(validate(&path, &file, &original).is_err());
    }
}
