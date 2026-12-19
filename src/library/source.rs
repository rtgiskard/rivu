use super::ScanCancellation;
use crate::execution::BlockingExecutor;
use anyhow::{Context, Result, bail};
use rivu_audio::{
    AudioBackend, MediaInfo, ensure_ffmpeg_loaded, ffmpeg_is_loaded, probe_regular_file_details,
    source_identity_from_metadata,
};
use rivu_protocol::{audio::SourceIdentity, model::CueSegment};
use rivu_utils::regular_file::RegularFile;
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Seek};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

// Reserved in modified_ns for unavailable/out-of-range mtimes, including the
// sentinel instant itself. This key must never authorize cache reuse; epoch 0 is
// a real timestamp. All other representable signed nanoseconds remain exact.
pub(super) const UNCACHEABLE_MODIFIED_NS: i64 = i64::MIN;

pub(super) fn cache_modified_ns(modified: Option<SystemTime>) -> i64 {
    modified
        .and_then(rivu_utils::regular_file::modified_unix_ns)
        .unwrap_or(UNCACHEABLE_MODIFIED_NS)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProbeProvenance {
    #[default]
    Native,
    NativeWaveWithoutFfmpegInspection,
    Ffmpeg,
}

/// The filesystem information and cached probe result known to the database.
#[derive(Clone, Debug)]
pub struct KnownFile {
    pub size: u64,
    /// Signed Unix nanoseconds; i64::MIN is reserved for uncacheable mtimes.
    pub modified_ns: i64,
    pub fingerprint: Option<blake3::Hash>,
    pub media: Option<MediaInfo>,
    pub probe_provenance: ProbeProvenance,
    pub cue: Option<CueSegment>,
}

impl KnownFile {
    pub(super) fn matches_metadata(&self, size: u64, modified_ns: i64) -> bool {
        modified_ns != UNCACHEABLE_MODIFIED_NS
            && self.size == size
            && self.modified_ns == modified_ns
    }
}

fn cached_media_usable(media: &MediaInfo, probe: ProbeProvenance, ffmpeg_enabled: bool) -> bool {
    // MIDI has no catalog PCM format and is never an FFmpeg fallback source.
    if media.codec == "MIDI" {
        return cfg!(feature = "midi");
    }
    match probe {
        // Some FFmpeg-decoded WAVE files can also be decoded natively.
        ProbeProvenance::Ffmpeg => ffmpeg_enabled && ensure_ffmpeg_loaded().is_ok(),
        // An enabled, loaded FFmpeg runtime inspects WAVE before native probing.
        ProbeProvenance::NativeWaveWithoutFfmpegInspection if ffmpeg_enabled => {
            !ffmpeg_is_loaded() && media.channels != 0 && media.sample_rate != 0
        }
        _ => !ffmpeg_enabled || (media.channels != 0 && media.sample_rate != 0),
    }
}

#[derive(Clone, Debug)]
pub struct ScanRecord {
    pub path: PathBuf,
    pub size: u64,
    /// Signed Unix nanoseconds; i64::MIN is reserved for uncacheable mtimes.
    pub modified_ns: i64,
    pub fingerprint: Option<blake3::Hash>,
    pub media: MediaInfo,
    pub probe_provenance: ProbeProvenance,
}

/// A subtrack borrows source facts and keeps metadata in its original owner:
/// either one shared parsed sheet or the registered identity's stored labels.
#[derive(Clone, Debug)]
pub struct CueRecord {
    pub source: Arc<ScanRecord>,
    origin: CueOrigin,
    pub duration: Option<f64>,
}

#[derive(Clone, Debug)]
enum CueOrigin {
    Parsed {
        sheet: Arc<super::cue::CueSheet>,
        path: Arc<PathBuf>,
        track: usize,
    },
    // Other checks pay one allocation per registered subtrack so ordinary scans
    // do not carry the stored-label payload inline for every parsed segment.
    Registered(Box<RegisteredCue>),
}

#[derive(Clone, Debug)]
struct RegisteredCue {
    cue: CueSegment,
    metadata: RegisteredCueMetadata,
}

#[derive(Clone, Debug)]
pub struct RegisteredCueMetadata {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub track_number: Option<u32>,
    pub disc_number: Option<u32>,
    pub release_date: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub struct CueView<'a> {
    pub sheet: &'a PathBuf,
    pub number: u32,
    pub start_frame: u64,
    pub end_frame: Option<u64>,
}

impl<'a> From<&'a CueSegment> for CueView<'a> {
    fn from(cue: &'a CueSegment) -> Self {
        Self {
            sheet: &cue.sheet,
            number: cue.number,
            start_frame: cue.start_frame,
            end_frame: cue.end_frame,
        }
    }
}

#[derive(Debug)]
pub struct ScanTrack<'a> {
    pub source: &'a ScanRecord,
    pub media: MediaView<'a>,
    pub cue: Option<CueView<'a>>,
    /// A successful CUE establishes this segment or its referenced whole source.
    pub duration_filter_exempt: bool,
}

#[derive(Debug)]
pub struct MediaView<'a> {
    pub title: &'a str,
    pub artist: &'a str,
    pub album: &'a str,
    pub duration: Option<f64>,
    pub track_number: Option<u32>,
    pub disc_number: Option<u32>,
    pub release_date: Option<&'a str>,
    pub source: &'a MediaInfo,
}

impl ScanRecord {
    pub fn view(&self) -> ScanTrack<'_> {
        ScanTrack {
            source: self,
            media: MediaView {
                title: &self.media.title,
                artist: &self.media.artist,
                album: &self.media.album,
                duration: self.media.duration,
                track_number: self.media.track_number,
                disc_number: self.media.disc_number,
                release_date: self.media.release_date.as_deref(),
                source: &self.media,
            },
            cue: None,
            duration_filter_exempt: false,
        }
    }

    // Media buffers are charged as soon as the probe is retained. These are
    // the remaining costs when the record is published under shared ownership.
    fn shared_storage_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + 2 * std::mem::size_of::<usize>() + self.path.capacity()
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.shared_storage_bytes() + media_retained_bytes(&self.media)
    }

    pub(crate) fn cue_segment_duration(
        &self,
        number: u32,
        start_frame: u64,
        end_frame: Option<u64>,
    ) -> Result<f64> {
        let duration = self
            .media
            .duration
            .filter(|duration| duration.is_finite() && *duration > 0.0)
            .with_context(|| {
                format!("CUE source {} has no finite duration", self.path.display())
            })?;
        let start = start_frame as f64 / 75.0;
        let end = end_frame.map_or(duration, |frame| frame as f64 / 75.0);
        if start >= duration || end <= start || end > duration + 1.0 / 75.0 {
            bail!(
                "CUE track {number} has invalid boundaries {start}..{end} for source duration {duration}"
            );
        }
        Ok(end.min(duration) - start)
    }
}

fn media_retained_bytes(media: &MediaInfo) -> usize {
    media.title.capacity()
        + media.artist.capacity()
        + media.album.capacity()
        + media.codec.capacity()
        + media.release_date.as_ref().map_or(0, String::capacity)
}

impl CueRecord {
    pub(super) fn parsed(
        source: Arc<ScanRecord>,
        sheet: Arc<super::cue::CueSheet>,
        path: Arc<PathBuf>,
        track: usize,
        duration: Option<f64>,
    ) -> Self {
        Self {
            source,
            origin: CueOrigin::Parsed { sheet, path, track },
            duration,
        }
    }

    pub fn registered(
        source: Arc<ScanRecord>,
        cue: CueSegment,
        metadata: RegisteredCueMetadata,
        duration: Option<f64>,
    ) -> Self {
        Self {
            source,
            origin: CueOrigin::Registered(Box::new(RegisteredCue { cue, metadata })),
            duration,
        }
    }

    pub fn cue(&self) -> CueView<'_> {
        match &self.origin {
            CueOrigin::Parsed { sheet, path, track } => {
                let track = &sheet.tracks[*track];
                CueView {
                    sheet: path,
                    number: track.number,
                    start_frame: track.start_frame,
                    end_frame: track.end_frame,
                }
            }
            CueOrigin::Registered(registered) => (&registered.cue).into(),
        }
    }

    pub fn view(&self) -> ScanTrack<'_> {
        let mut view = self.source.view();
        match &self.origin {
            CueOrigin::Parsed { sheet, track, .. } => {
                let track = &sheet.tracks[*track];
                view.media.title = track
                    .title
                    .as_deref()
                    .expect("CUE title resolved during preparation");
                view.media.artist = track
                    .performer
                    .as_deref()
                    .or(sheet.performer.as_deref())
                    .unwrap_or(&self.source.media.artist);
                view.media.album = sheet.title.as_deref().unwrap_or(&self.source.media.album);
                view.media.track_number = Some(track.number);
            }
            CueOrigin::Registered(registered) => {
                let metadata = &registered.metadata;
                view.media.title = &metadata.title;
                view.media.artist = &metadata.artist;
                view.media.album = &metadata.album;
                view.media.track_number = metadata.track_number;
                view.media.disc_number = metadata.disc_number;
                view.media.release_date = metadata.release_date.as_deref();
            }
        }
        view.media.duration = self.duration;
        view.cue = Some(self.cue());
        view.duration_filter_exempt = true;
        view
    }
}

pub(crate) const SOURCE_BATCH_SIZE: usize = 32;
pub(super) const HASH_CHUNK_BYTES: usize = 128 * 1024;
// One blocking turn performs at most 32 probes/read steps and hashes at most 4 MiB.
const SOURCE_STEPS_PER_TURN: usize = 32;

struct PendingSource {
    path: PathBuf,
    file: RegularFile,
    identity: SourceIdentity,
    size: u64,
    modified_ns: i64,
    known: Option<KnownFile>,
    initialized: bool,
    media: Option<MediaInfo>,
    probe_provenance: ProbeProvenance,
    fingerprint: Option<blake3::Hash>,
    hasher: Option<blake3::Hasher>,
    hashed: u64,
}

impl PendingSource {
    fn step(
        &mut self,
        ffmpeg_enabled: bool,
        cancellation: &ScanCancellation,
        scratch: &mut Vec<u8>,
        budget: Option<&super::import_budget::ImportBudget>,
    ) -> Result<Option<ScanRecord>> {
        cancellation.check()?;
        let size = self.size;
        let modified_ns = self.modified_ns;
        if !self.initialized {
            let unchanged = self
                .known
                .take()
                .filter(|known| known.matches_metadata(size, modified_ns));
            if let Some(known) = unchanged {
                self.fingerprint = known.fingerprint;
                if let Some(media) = known.media.filter(|media| {
                    known.cue.is_none()
                        && cached_media_usable(media, known.probe_provenance, ffmpeg_enabled)
                }) {
                    if let Some(budget) = budget {
                        budget.reserve(media_retained_bytes(&media))?;
                    }
                    self.probe_provenance = known.probe_provenance;
                    self.media = Some(media);
                }
            }
            if self.media.is_none() {
                let file = self.file.try_clone()?;
                let probe = probe_regular_file_details(&self.path, file, ffmpeg_enabled)
                    .context("probe audio")?;
                if let Some(budget) = budget {
                    budget.reserve(media_retained_bytes(&probe.info))?;
                }
                self.media = Some(probe.info);
                self.probe_provenance = if matches!(probe.decoder_backend, AudioBackend::Ffmpeg) {
                    ProbeProvenance::Ffmpeg
                } else if probe.native_wave_without_ffmpeg_inspection {
                    ProbeProvenance::NativeWaveWithoutFfmpegInspection
                } else {
                    ProbeProvenance::Native
                };
                cancellation.check()?;
            }
            if self.fingerprint.is_none() {
                // A duplicated probe fd shares its seek offset: rewind the same object.
                self.file
                    .as_file()
                    .rewind()
                    .with_context(|| format!("rewind {} for hashing", self.path.display()))?;
                self.hasher = Some(blake3::Hasher::new());
            }
            self.initialized = true;
        }
        if self.fingerprint.is_none() && self.hashed < size {
            if scratch.is_empty() {
                scratch.resize(HASH_CHUNK_BYTES, 0);
            }
            let length = (size - self.hashed).min(scratch.len() as u64) as usize;
            let hasher = self
                .hasher
                .as_mut()
                .context("Audio hash was not initialized")?;
            let chunk = hash_chunk(
                &mut self.file.as_file(),
                &mut scratch[..length],
                hasher,
                cancellation,
            );
            match chunk.with_context(|| format!("hash {}", self.path.display()))? {
                None => return Ok(None),
                Some(0) => self.hashed = size,
                Some(count) => {
                    self.hashed += count as u64;
                    if self.hashed < size {
                        return Ok(None);
                    }
                }
            }
        }
        cancellation.check()?;
        if source_identity_from_metadata(&self.file.as_file().metadata()?) != self.identity {
            bail!(
                "Audio source {} changed while scanning",
                self.path.display()
            );
        }
        cancellation.check()?;
        let fingerprint = match self.fingerprint.take() {
            Some(fingerprint) => fingerprint,
            None => self
                .hasher
                .as_ref()
                .context("Audio hash was not initialized")?
                .finalize(),
        };
        let record = ScanRecord {
            path: std::mem::take(&mut self.path),
            size,
            modified_ns,
            fingerprint: Some(fingerprint),
            media: self.media.take().context("Audio probe returned no media")?,
            probe_provenance: self.probe_provenance,
        };
        if let Some(budget) = budget {
            budget.reserve(record.shared_storage_bytes())?;
        }
        Ok(Some(record))
    }
}

#[derive(Debug)]
pub(super) struct SourceError {
    pub(super) message: String,
    pub(super) not_found: bool,
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

pub(super) async fn prepare_sources<Fut>(
    workers: &BlockingExecutor,
    paths: Vec<PathBuf>,
    known_sources: &mut impl FnMut(Vec<PathBuf>) -> Fut,
    sources: &mut HashMap<PathBuf, std::result::Result<Arc<ScanRecord>, SourceError>>,
    ffmpeg_enabled: bool,
    (cancellation, budget): (
        &ScanCancellation,
        Option<&super::import_budget::ImportBudget>,
    ),
    scratch: &mut Vec<u8>,
) -> Result<()>
where
    Fut: Future<Output = Result<Vec<Option<KnownFile>>>>,
{
    let mut paths = paths.into_iter();
    loop {
        cancellation.check()?;
        let batch: Vec<_> = paths.by_ref().take(SOURCE_BATCH_SIZE).collect();
        if batch.is_empty() {
            return Ok(());
        }
        for outcome in prepare_source_batch(
            workers,
            batch,
            known_sources,
            ffmpeg_enabled,
            (cancellation, budget),
            scratch,
        )
        .await?
        {
            match outcome {
                Ok(record) => {
                    sources.insert(record.path.clone(), Ok(Arc::new(record)));
                }
                Err((path, error)) => {
                    sources.insert(path, Err(error));
                }
            }
        }
    }
}

/// Prepare at most one source batch in request order. The map-based scan path
/// adds shared ownership only when retaining sources for ordinary/CUE reuse.
pub(super) async fn prepare_source_batch<Fut>(
    workers: &BlockingExecutor,
    paths: Vec<PathBuf>,
    known_sources: &mut impl FnMut(Vec<PathBuf>) -> Fut,
    ffmpeg_enabled: bool,
    (cancellation, budget): (
        &ScanCancellation,
        Option<&super::import_budget::ImportBudget>,
    ),
    scratch: &mut Vec<u8>,
) -> Result<Vec<std::result::Result<ScanRecord, (PathBuf, SourceError)>>>
where
    Fut: Future<Output = Result<Vec<Option<KnownFile>>>>,
{
    debug_assert!(paths.len() <= SOURCE_BATCH_SIZE);
    cancellation.check()?;
    let token = cancellation.clone();
    let importing = budget.is_some();
    let (mut pending, lookup_paths) = workers
        .execute(move || {
            let mut pending = VecDeque::with_capacity(paths.len());
            let mut lookup_paths = Vec::with_capacity(paths.len());
            for path in paths {
                token.check()?;
                let opened = (|| {
                    path.to_str().context("Audio source path is not UTF-8")?;
                    RegularFile::open_with_metadata(&path).map_err(anyhow::Error::from)
                })();
                let source = match opened {
                    Ok((file, metadata)) => {
                        lookup_paths.push(path.clone());
                        Ok(PendingSource {
                            path,
                            file,
                            identity: source_identity_from_metadata(&metadata),
                            size: metadata.len(),
                            modified_ns: cache_modified_ns(metadata.modified().ok()),
                            known: None,
                            initialized: false,
                            media: None,
                            probe_provenance: ProbeProvenance::Native,
                            fingerprint: None,
                            hasher: None,
                            hashed: 0,
                        })
                    }
                    Err(error) => {
                        let kind = error.downcast_ref::<std::io::Error>().map(|e| e.kind());
                        if importing && kind == Some(std::io::ErrorKind::InvalidInput) {
                            token.check()?;
                            return Err(error.context("Import source is not a regular file"));
                        }
                        Err((
                            path,
                            SourceError {
                                message: format!("{error:#}"),
                                not_found: kind == Some(std::io::ErrorKind::NotFound),
                            },
                        ))
                    }
                };
                pending.push_back(source);
            }
            token.check()?;
            Ok((pending, lookup_paths))
        })
        .await
        .context("Scan source admission worker failed")??;
    cancellation.check()?;
    // No blocking slot is held across this Core request. Keep the admitted fds.
    let lookup_count = lookup_paths.len();
    let known = if lookup_paths.is_empty() {
        Ok(Vec::new())
    } else {
        known_sources(lookup_paths).await
    };
    match known {
        Ok(known) => {
            anyhow::ensure!(
                known.len() == lookup_count,
                "Scan source lookup batch length mismatch"
            );
            for (source, known) in pending.iter_mut().flatten().zip(known) {
                source.known = known;
            }
        }
        Err(error) => {
            let message = format!("{error:#}");
            for entry in &mut pending {
                if let Ok(source) = entry {
                    *entry = Err((
                        std::mem::take(&mut source.path),
                        SourceError {
                            message: message.clone(),
                            not_found: false,
                        },
                    ));
                }
            }
        }
    }
    let mut outcomes = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        cancellation.check()?;
        let token = cancellation.clone();
        let mut buffer = std::mem::take(scratch);
        let retained_budget = budget.cloned();
        (pending, outcomes, buffer) = workers
            .execute(move || {
                for _ in 0..SOURCE_STEPS_PER_TURN {
                    token.check()?;
                    let source = match pending.front_mut() {
                        None => break,
                        Some(Ok(source)) => source,
                        Some(Err(_)) => {
                            if let Some(Err(error)) = pending.pop_front() {
                                outcomes.push(Err(error));
                            }
                            continue;
                        }
                    };
                    match source.step(
                        ffmpeg_enabled,
                        &token,
                        &mut buffer,
                        retained_budget.as_ref(),
                    ) {
                        Ok(Some(record)) => {
                            pending.pop_front();
                            outcomes.push(Ok(record));
                        }
                        Ok(None) => {}
                        Err(error) => {
                            token.check()?;
                            if super::import_budget::ImportBudget::is_limit(&error) {
                                return Err(error);
                            }
                            let Ok(source) = pending.pop_front().expect("front source is present")
                            else {
                                unreachable!("front source was admitted");
                            };
                            if let (Some(budget), Some(media)) =
                                (retained_budget.as_ref(), &source.media)
                            {
                                budget.release(media_retained_bytes(media));
                            }
                            outcomes.push(Err((
                                source.path,
                                SourceError {
                                    message: format!("{error:#}"),
                                    not_found: false,
                                },
                            )));
                        }
                    }
                }
                token.check()?;
                Ok::<_, anyhow::Error>((pending, outcomes, buffer))
            })
            .await
            .context("Scan source batch worker failed")??;
        *scratch = buffer;
        cancellation.check()?;
    }
    Ok(outcomes)
}

pub(super) fn hash_chunk(
    reader: &mut impl Read,
    scratch: &mut [u8],
    hasher: &mut blake3::Hasher,
    cancellation: &ScanCancellation,
) -> Result<Option<usize>> {
    cancellation.check()?;
    let read = reader.read(scratch);
    cancellation.check()?;
    let count = match read {
        Ok(count) => count,
        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    hasher.update(&scratch[..count]);
    Ok(Some(count))
}
