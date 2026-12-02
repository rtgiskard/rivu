use super::paths::{is_audio_path, is_cue_path, logical_path};
use super::source::{
    CueRecord, KnownFile, SOURCE_BATCH_SIZE, ScanRecord, ScanTrack, SourceError,
    prepare_source_batch, prepare_sources,
};
use crate::execution::BlockingExecutor;
use anyhow::{Context, Result, anyhow, bail};
use rivu_protocol::model::ScanPhase;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Cooperative cancellation shared by the scan owner and its async preparation.
#[derive(Clone, Debug, Default)]
pub struct ScanCancellation {
    state: Arc<ScanCancellationState>,
}

#[derive(Debug, Default)]
struct ScanCancellationState {
    cancelled: AtomicBool,
    event: event_listener::Event,
}

impl ScanCancellation {
    pub fn cancel(&self) {
        if !self.state.cancelled.swap(true, Ordering::AcqRel) {
            self.state.event.notify(usize::MAX);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::Acquire)
    }

    pub(crate) async fn cancelled(&self) {
        while !self.is_cancelled() {
            let listener = self.state.event.listen();
            // Register before checking again so cancellation cannot be missed.
            if self.is_cancelled() {
                return;
            }
            listener.await;
        }
    }

    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            bail!("scan cancelled");
        }
        Ok(())
    }
}

pub(super) const MAX_REPORTED_SCAN_ERRORS: usize = 256;
pub(super) const MAX_RECORDED_SKIPPED_DIRECTORIES: usize = 256;
pub(super) const MAX_RECORDED_SCAN_UNCERTAINTIES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedDirectory {
    /// Index of the requested root in `ScanResult::roots` that excluded this path.
    pub root_index: usize,
    pub path: PathBuf,
}

/// An area whose absence could not be established by this scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScanUncertainty {
    /// Metadata for a requested root failed for a reason other than NotFound.
    Root { root_index: usize },
    /// Traversal failed within this requested root, including transient NotFound.
    Subtree { root_index: usize, path: PathBuf },
    /// A whole source could not be read, probed or hashed.
    File(PathBuf),
    /// A sheet failed atomically; none of its track identities were established.
    CueSheet(PathBuf),
}

#[derive(Clone, Debug, Default)]
pub struct ScanResult {
    /// Normalized, absolute UTF-8 scopes accepted for reconciliation coverage.
    pub roots: Vec<PathBuf>,
    /// Visible whole-file identities, shared with any CUE segments.
    pub records: Vec<Arc<ScanRecord>>,
    pub segments: Vec<CueRecord>,
    /// Import-only source/segment payload budget; transaction workspace is scoped.
    pub(crate) retained_budget: Option<super::import_budget::ImportBudget>,
    /// Admission threshold captured when the scan starts; zero disables filtering.
    /// Keep admitted records so storage can resolve existing identities first.
    pub min_duration_secs: u32,
    pub errors: Vec<String>,
    /// Directories excluded because they exceed the configured scan depth.
    pub skipped_directories: Vec<SkippedDirectory>,
    /// Additional skipped-directory paths were omitted after the memory bound.
    pub skipped_directories_truncated: bool,
    /// Failed filesystem, source and sheet scopes; bounded independently of diagnostics.
    pub uncertainties: Vec<ScanUncertainty>,
    /// Bounded metadata omitted details: preserve absent identities and disable relocation.
    pub scan_incomplete: bool,
    /// Sorted sources referenced by at least one successfully prepared sheet.
    pub(crate) duration_exempt_sources: Vec<PathBuf>,
}

impl ScanResult {
    pub fn track_count(&self) -> usize {
        self.records.len() + self.segments.len()
    }

    pub fn tracks(&self) -> impl Iterator<Item = ScanTrack<'_>> {
        self.records
            .iter()
            .map(|source| {
                let mut track = source.view();
                track.duration_filter_exempt |= self
                    .duration_exempt_sources
                    .binary_search(&source.path)
                    .is_ok();
                track
            })
            .chain(self.segments.iter().map(CueRecord::view))
    }

    fn push_error(&mut self, error: impl FnOnce() -> String) {
        if self.errors.len() < MAX_REPORTED_SCAN_ERRORS - 1 {
            self.errors.push(error());
        } else if self.errors.len() == MAX_REPORTED_SCAN_ERRORS - 1 {
            self.errors.push(format!(
                "additional scan errors omitted after {} entries",
                MAX_REPORTED_SCAN_ERRORS - 1
            ));
            self.scan_incomplete = true;
        }
    }

    fn push_skipped_directory(&mut self, root_index: usize, path: &Path) -> bool {
        if self.skipped_directories_truncated {
            return false;
        }
        if self
            .skipped_directories
            .iter()
            .any(|entry| entry.root_index == root_index && entry.path == path)
        {
            return false;
        }
        if self.skipped_directories.len() == MAX_RECORDED_SKIPPED_DIRECTORIES {
            self.skipped_directories_truncated = true;
            self.scan_incomplete = true;
            return false;
        }
        self.skipped_directories.push(SkippedDirectory {
            root_index,
            path: path.to_path_buf(),
        });
        true
    }

    fn push_uncertainty(&mut self, uncertainty: ScanUncertainty) {
        if self.uncertainties.contains(&uncertainty) {
            return;
        }
        if self.uncertainties.len() == MAX_RECORDED_SCAN_UNCERTAINTIES {
            self.scan_incomplete = true;
            return;
        }
        self.uncertainties.push(uncertainty);
    }

    pub fn errors(&self) -> &[String] {
        &self.errors
    }

    pub fn summary(&self, skipped_short_tracks: usize) -> String {
        let records = self.track_count().saturating_sub(skipped_short_tracks);
        match (skipped_short_tracks, self.errors.len()) {
            (0, 0) => format!("Found {records} audio files"),
            (0, errors) => format!("Found {records} audio files ({errors} errors)"),
            (skipped, 0) => format!("Found {records} audio files ({skipped} short tracks skipped)"),
            (skipped, errors) => format!(
                "Found {records} audio files ({skipped} short tracks skipped, {errors} errors)"
            ),
        }
    }

    /// Unknown, non-finite and non-positive durations do not establish shortness.
    pub(crate) fn excludes_new_track(&self, duration: Option<f64>) -> bool {
        self.min_duration_secs != 0
            && duration.is_some_and(|duration| {
                duration.is_finite()
                    && duration > 0.0
                    && duration < f64::from(self.min_duration_secs)
            })
    }
}

/// Recheck only the supplied physical sources, without traversing directories or
/// expanding playlists/CUE sheets. Roots record confirmed absence only; failed
/// opens, probes and permission checks never authorize missing reconciliation.
/// Callers supply distinct, normalized catalog paths; reuse that selection rather
/// than materializing, normalizing and sorting the full catalog again.
pub(crate) async fn recheck_sources<Fut>(
    workers: &BlockingExecutor,
    paths: &[PathBuf],
    mut known_sources: impl FnMut(Vec<PathBuf>) -> Fut,
    ffmpeg_enabled: bool,
    cancellation: &ScanCancellation,
    mut progress: impl FnMut(ScanPhase, usize, Option<usize>, usize, Option<&Path>),
) -> Result<ScanResult>
where
    Fut: Future<Output = Result<Vec<Option<KnownFile>>>>,
{
    cancellation.check()?;
    let total = paths.len();
    let mut result = ScanResult::default();
    let mut scratch = Vec::new();
    let mut processed = 0;
    progress(ScanPhase::ReadingMetadata, 0, Some(total), 0, None);
    for chunk in paths.chunks(SOURCE_BATCH_SIZE) {
        cancellation.check()?;
        let outcomes = prepare_source_batch(
            workers,
            chunk.to_vec(),
            &mut known_sources,
            ffmpeg_enabled,
            (cancellation, None),
            &mut scratch,
        )
        .await?;
        for (path, outcome) in chunk.iter().zip(outcomes) {
            cancellation.check()?;
            match outcome {
                Ok(record) => result.records.push(Arc::new(record)),
                Err((
                    _,
                    SourceError {
                        not_found: true, ..
                    },
                )) => result.roots.push(path.clone()),
                Err((_, error)) => result.push_error(|| format!("{}: {error}", path.display())),
            }
            processed += 1;
            progress(
                ScanPhase::ReadingMetadata,
                processed,
                Some(total),
                result.errors.len(),
                Some(path),
            );
        }
    }
    cancellation.check()?;
    Ok(result)
}

/// Scan directories, audio files and CUE sheets without touching audio output.
/// CUE metadata is always reread; only unchanged full-source probe results may
/// be reused. Failed sheets contribute no partial tracks or source exemptions.
/// `known_sources` looks up only the admitted sources in a bounded batch.
/// `library_roots` are normalized absolute logical paths, as published by the core.
/// `max_depth` is relative to each requested directory, which is itself depth 0.
/// Cancellation returns an error, never a partial result. Checks surround blocking
/// probes and lookups, but an in-flight probe itself is not interruptible.
#[cfg(test)]
pub fn scan_paths(
    paths: &[PathBuf],
    mut known_sources: impl FnMut(&[PathBuf]) -> Result<Vec<Option<KnownFile>>>,
    ffmpeg_enabled: bool,
    library_roots: &[PathBuf],
    max_depth: u32,
    cancellation: &ScanCancellation,
    progress: impl FnMut(ScanPhase, usize, Option<usize>, usize, Option<&Path>),
) -> Result<ScanResult> {
    let workers = &BlockingExecutor::new(4);
    futures::executor::block_on(scan_paths_with_cues(
        workers,
        paths,
        |paths| std::future::ready(known_sources(&paths)),
        ScanSettings {
            ffmpeg_enabled,
            library_roots,
            max_depth,
        },
        (cancellation, None),
        progress,
    ))
}

pub(crate) struct ScanSettings<'a> {
    pub(crate) ffmpeg_enabled: bool,
    /// Normalized absolute logical paths published by the core.
    pub(crate) library_roots: &'a [PathBuf],
    /// Depth relative to each requested directory, which is depth zero.
    pub(crate) max_depth: u32,
}

pub(crate) async fn scan_paths_with_cues<Fut>(
    workers: &BlockingExecutor,
    paths: &[PathBuf],
    mut known_sources: impl FnMut(Vec<PathBuf>) -> Fut,
    ScanSettings {
        ffmpeg_enabled,
        library_roots,
        max_depth,
    }: ScanSettings<'_>,
    (cancellation, mut sheets): (&ScanCancellation, Option<super::playlist_io::ImportSheets>),
    mut progress: impl FnMut(ScanPhase, usize, Option<usize>, usize, Option<&Path>),
) -> Result<ScanResult>
where
    Fut: Future<Output = Result<Vec<Option<KnownFile>>>>,
{
    cancellation.check()?;
    let budget = sheets.as_ref().map(|sheets| sheets.budget.clone());
    let importing = sheets.is_some();
    if max_depth == 0 {
        bail!("scan max depth must be at least 1");
    }
    let mut files = HashSet::new();
    let mut result = ScanResult {
        retained_budget: budget.clone(),
        ..Default::default()
    };
    let mut roots = Vec::new();
    let mut seen_requests = HashSet::with_capacity(paths.len());
    for requested in paths {
        cancellation.check()?;
        let root = logical_path(requested)?;
        if !seen_requests.insert(root.clone()) {
            continue;
        }
        // Only persistable scopes may authorize reconciliation. Descendants of a
        // valid scope are still handled as local source/sheet errors below.
        if root.to_str().is_none() {
            result.push_error(|| format!("{}: Scan scope path is not UTF-8", root.display()));
            progress(
                ScanPhase::Discovering,
                files.len(),
                None,
                result.errors.len(),
                Some(root.as_path()),
            );
            continue;
        }
        if !importing
            && !library_roots
                .iter()
                .any(|allowed| root.starts_with(allowed))
        {
            result.push_error(|| {
                format!("{} is outside the configured library roots", root.display())
            });
            progress(
                ScanPhase::Discovering,
                files.len(),
                None,
                result.errors.len(),
                Some(root.as_path()),
            );
            continue;
        }
        roots.push(root);
    }
    drop(seen_requests);
    // Every explicit request owns its own reconciliation/depth boundary. Only
    // recursive scans need the set of roots to skip during ancestor traversal.
    let requested_roots = (!importing).then(|| Arc::new(roots.iter().cloned().collect()));
    let batch_size = if importing { SOURCE_BATCH_SIZE } else { 1 };
    let mut metadata_batch = Vec::with_capacity(batch_size.min(roots.len()));
    for start in (0..roots.len()).step_by(batch_size) {
        cancellation.check()?;
        let token = cancellation.clone();
        (roots, metadata_batch) = workers
            .execute(move || -> Result<_> {
                for (root_index, root) in roots.iter().enumerate().skip(start).take(batch_size) {
                    token.check()?;
                    let metadata = fs::metadata(root);
                    let fatal = importing && metadata.as_ref().is_ok_and(|m| !m.is_file());
                    metadata_batch.push((root_index, metadata));
                    if fatal {
                        break;
                    }
                }
                Ok((roots, metadata_batch))
            })
            .await
            .context("Scan root metadata worker failed")??;
        for (root_index, metadata) in metadata_batch.drain(..) {
            cancellation.check()?;
            let root = &roots[root_index];
            let metadata = match metadata {
                Ok(metadata) => metadata,
                Err(error) => {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        result.push_uncertainty(ScanUncertainty::Root { root_index });
                    }
                    result.push_error(|| format!("{}: {error}", root.display()));
                    progress(
                        ScanPhase::Discovering,
                        files.len(),
                        None,
                        result.errors.len(),
                        Some(root.as_path()),
                    );
                    continue;
                }
            };
            if importing && !metadata.is_file() {
                bail!("Import source is not a regular file: {}", root.display());
            }
            if !metadata.is_dir() {
                if is_audio_path(root) || is_cue_path(root) {
                    if files.insert(root.clone()) {
                        progress(
                            ScanPhase::Discovering,
                            files.len(),
                            None,
                            result.errors.len(),
                            Some(root.as_path()),
                        );
                    }
                } else {
                    result.push_error(|| {
                        format!(
                            "{} is not a supported audio file or CUE sheet",
                            root.display()
                        )
                    });
                    progress(
                        ScanPhase::Discovering,
                        files.len(),
                        None,
                        result.errors.len(),
                        Some(root.as_path()),
                    );
                }
            } else {
                discover_directory(
                    workers,
                    root,
                    metadata,
                    (
                        root_index,
                        max_depth,
                        requested_roots.as_ref().expect("directory scan"),
                    ),
                    cancellation,
                    (&mut files, &mut result),
                    &mut progress,
                )
                .await?;
            }
        }
    }
    result.roots = roots;
    drop(metadata_batch);
    drop(requested_roots);
    cancellation.check()?;
    progress(
        ScanPhase::Discovering,
        files.len(),
        None,
        result.errors.len(),
        None,
    );
    let files = workers
        .execute(move || {
            let mut files: Vec<_> = files.into_iter().collect();
            files.sort();
            files
        })
        .await
        .context("Scan discovery ordering worker failed")?;
    cancellation.check()?;
    let total = files.len();
    let mut processed = 0;
    progress(
        ScanPhase::ReadingMetadata,
        processed,
        Some(total),
        result.errors.len(),
        None,
    );
    let mut sources = HashMap::new();
    let mut cue_sources = HashSet::new();
    let mut scratch = Vec::new();
    // Sheet paths are sorted, and the parser enforces increasing track numbers.
    // Appending each successful sheet preserves final segment order across batches.
    let mut cue_paths = files.iter().filter(|path| is_cue_path(path));
    loop {
        let mut prepared = Vec::new();
        let mut pending = HashSet::new();
        for path in cue_paths.by_ref().take(SOURCE_BATCH_SIZE) {
            cancellation.check()?;
            let sheet = read_cue(workers, path, library_roots, cancellation, sheets.as_mut()).await;
            if let Ok(sheet) = &sheet {
                for track in &sheet.tracks {
                    if !sources.contains_key(&track.file) && !pending.contains(&track.file) {
                        pending.insert(track.file.clone());
                    }
                }
            }
            prepared.push((path, sheet));
        }
        if prepared.is_empty() {
            break;
        }
        let mut pending: Vec<_> = pending.into_iter().collect();
        pending.sort();
        prepare_sources(
            workers,
            pending,
            &mut known_sources,
            &mut sources,
            ffmpeg_enabled,
            (cancellation, budget.as_ref()),
            &mut scratch,
        )
        .await?;
        for (path, sheet) in prepared {
            cancellation.check()?;
            match sheet
                .and_then(|sheet| cue_records(path, sheet, &sources, cancellation, budget.as_ref()))
            {
                Ok((records, _workspace)) => {
                    for record in &records {
                        if !cue_sources.contains(&record.source.path) {
                            cue_sources.insert(record.source.path.clone());
                        }
                    }
                    if let Some(budget) = &budget {
                        budget.reserve_vec(&mut result.segments, records.len())?;
                    }
                    result.segments.extend(records);
                }
                Err(error) => {
                    cancellation.check()?;
                    if super::import_budget::ImportBudget::is_limit(&error) {
                        return Err(error);
                    }
                    result.push_uncertainty(ScanUncertainty::CueSheet(path.clone()));
                    result.push_error(|| format!("{}: {error:#}", path.display()));
                }
            }
            processed += 1;
            progress(
                ScanPhase::ReadingMetadata,
                processed,
                Some(total),
                result.errors.len(),
                Some(path.as_path()),
            );
        }
    }
    for (path, source) in &sources {
        if source.is_err() {
            result.push_uncertainty(ScanUncertainty::File(path.clone()));
        }
    }
    for chunk in files.chunks(SOURCE_BATCH_SIZE) {
        cancellation.check()?;
        let audio: [bool; SOURCE_BATCH_SIZE] =
            std::array::from_fn(|index| chunk.get(index).is_some_and(|path| is_audio_path(path)));
        let audio_paths = || {
            chunk
                .iter()
                .zip(&audio)
                .filter_map(|(path, &audio)| audio.then_some(path))
        };
        let pending = audio_paths()
            .filter(|path| !sources.contains_key(*path))
            .cloned()
            .collect();
        prepare_sources(
            workers,
            pending,
            &mut known_sources,
            &mut sources,
            ffmpeg_enabled,
            (cancellation, budget.as_ref()),
            &mut scratch,
        )
        .await?;
        for path in audio_paths() {
            cancellation.check()?;
            let record = sources
                .remove(path)
                .context("Audio source was not prepared")?;
            match record {
                Ok(record) => {
                    if let Some(budget) = &budget {
                        budget.reserve_vec(&mut result.records, 1)?;
                    }
                    result.records.push(record);
                }
                Err(error) => {
                    result.push_uncertainty(ScanUncertainty::File(path.clone()));
                    result.push_error(|| format!("{}: {error}", path.display()));
                }
            }
            processed += 1;
            progress(
                ScanPhase::ReadingMetadata,
                processed,
                Some(total),
                result.errors.len(),
                Some(path.as_path()),
            );
        }
    }
    // Only successful sheets may publish sources not independently discovered.
    // Failed-sheet cache entries stay private and release their retained payload.
    for path in cue_sources {
        cancellation.check()?;
        if let Some(Ok(source)) = sources.remove(&path) {
            if let Some(budget) = &budget {
                budget.reserve_vec(&mut result.records, 1)?;
            }
            result.records.push(source);
        }
        if let Some(budget) = &budget {
            budget.reserve_vec(&mut result.duration_exempt_sources, 1)?;
            budget.reserve(path.as_os_str().len())?;
        }
        result.duration_exempt_sources.push(path);
    }
    let unused_source_bytes = if budget.is_some() {
        sources
            .values()
            .filter_map(|source| source.as_ref().ok())
            .filter(|source| Arc::strong_count(source) == 1)
            .map(|source| source.retained_bytes())
            .sum()
    } else {
        0
    };
    drop(sources);
    if let Some(budget) = &budget {
        budget.release(unused_source_bytes);
    }
    cancellation.check()?;
    let result = workers
        .execute(move || {
            result.duration_exempt_sources.sort_unstable();
            result.skipped_directories.sort_unstable_by(|a, b| {
                a.path
                    .cmp(&b.path)
                    .then_with(|| a.root_index.cmp(&b.root_index))
            });
            result.records.sort_by(|a, b| a.path.cmp(&b.path));
            result
        })
        .await
        .context("Scan result ordering worker failed")?;
    progress(
        ScanPhase::ReadingMetadata,
        processed,
        Some(total),
        result.errors.len(),
        None,
    );
    cancellation.check()?;
    Ok(result)
}

pub(super) enum DirectoryScope {
    Library {
        max_depth: u32,
        requested_roots: Arc<HashSet<PathBuf>>,
    },
    ExternalAudio,
}

pub(super) enum Discovery {
    File(PathBuf),
    Error(PathBuf, std::io::Error),
    Depth(PathBuf),
}

async fn discover_directory(
    workers: &BlockingExecutor,
    root: &Path,
    metadata: fs::Metadata,
    (root_index, max_depth, requested_roots): (usize, u32, &Arc<HashSet<PathBuf>>),
    cancellation: &ScanCancellation,
    (files, result): (&mut HashSet<PathBuf>, &mut ScanResult),
    progress: &mut impl FnMut(ScanPhase, usize, Option<usize>, usize, Option<&Path>),
) -> Result<()> {
    walk_directory(
        workers,
        root,
        metadata,
        DirectoryScope::Library {
            max_depth,
            requested_roots: Arc::clone(requested_roots),
        },
        cancellation,
        |discoveries| {
            for discovery in discoveries {
                match discovery {
                    Discovery::Error(path, error) => {
                        traversal_error(root_index, &path, error, files.len(), result, progress);
                    }
                    Discovery::Depth(path) => {
                        if result.push_skipped_directory(root_index, &path) {
                            tracing::warn!(path = %path.display(), max_depth, "scan_depth_limit_reached");
                        }
                        result.push_error(|| {
                            format!(
                                "{}: directory exceeds scan depth limit {max_depth}",
                                path.display()
                            )
                        });
                        progress(
                            ScanPhase::Discovering,
                            files.len(),
                            None,
                            result.errors.len(),
                            Some(&path),
                        );
                    }
                    Discovery::File(path) => {
                        if files.insert(path.clone()) {
                            progress(
                                ScanPhase::Discovering,
                                files.len(),
                                None,
                                result.errors.len(),
                                Some(&path),
                            );
                        }
                    }
                }
            }
        },
    )
    .await
}

/// One sequential DFS per root. Each worker lease covers a bounded batch, and
/// inode ancestry detects loops without suppressing distinct logical paths.
pub(super) async fn walk_directory(
    workers: &BlockingExecutor,
    root: &Path,
    metadata: fs::Metadata,
    scope: DirectoryScope,
    cancellation: &ScanCancellation,
    mut on_batch: impl FnMut(std::vec::Drain<'_, Discovery>),
) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    struct Directory {
        path: PathBuf,
        identity: (u64, u64),
        entries: fs::ReadDir,
    }

    let library_scan = matches!(&scope, DirectoryScope::Library { .. });
    let (max_depth, requested_roots) = match scope {
        DirectoryScope::Library {
            max_depth,
            requested_roots,
        } => (Some(max_depth as usize), Some(requested_roots)),
        DirectoryScope::ExternalAudio => (None, None),
    };

    let root_path = root.to_path_buf();
    let entries = workers
        .execute(move || fs::read_dir(root_path))
        .await
        .context("Scan directory admission worker failed")?;
    let mut discoveries = Vec::new();
    let entries = match entries {
        Ok(entries) => entries,
        Err(error) => {
            discoveries.push(Discovery::Error(root.to_path_buf(), error));
            on_batch(discoveries.drain(..));
            return cancellation.check();
        }
    };
    let mut stack = vec![Directory {
        path: root.to_path_buf(),
        identity: (metadata.dev(), metadata.ino()),
        entries,
    }];
    while !stack.is_empty() {
        cancellation.check()?;
        let token = cancellation.clone();
        let requested_roots = requested_roots.clone();
        (stack, discoveries) = workers
            .execute(move || {
                // Count reader exhaustion/errors too, so a deep unwind is bounded.
                for _ in 0..DIRECTORY_BATCH_SIZE {
                    token.check()?;
                    let Some(directory) = stack.last_mut() else {
                        break;
                    };
                    let entry = match directory.entries.next() {
                        Some(Ok(entry)) => entry,
                        None => {
                            stack.pop();
                            continue;
                        }
                        Some(Err(error)) => {
                            let path = directory.path.clone();
                            stack.pop();
                            discoveries.push(Discovery::Error(path, error));
                            continue;
                        }
                    };
                    let path = entry.path();
                    if requested_roots
                        .as_ref()
                        .is_some_and(|roots| roots.contains(&path))
                    {
                        continue;
                    }
                    let file_type = match entry.file_type() {
                        Ok(file_type) => file_type,
                        Err(error) => {
                            discoveries.push(Discovery::Error(path, error));
                            continue;
                        }
                    };
                    if !library_scan && !(file_type.is_dir() || file_type.is_file()) {
                        continue;
                    }
                    let metadata = if file_type.is_dir() || file_type.is_symlink() {
                        match fs::metadata(&path) {
                            Ok(metadata) => Some(metadata),
                            Err(error) => {
                                discoveries.push(Discovery::Error(path, error));
                                continue;
                            }
                        }
                    } else {
                        None
                    };
                    token.check()?;
                    if let Some(metadata) = metadata.filter(fs::Metadata::is_dir) {
                        if max_depth.is_some_and(|limit| stack.len() > limit) {
                            discoveries.push(Discovery::Depth(path));
                            continue;
                        }
                        let identity = (metadata.dev(), metadata.ino());
                        if stack.iter().any(|directory| directory.identity == identity) {
                            discoveries.push(Discovery::Error(
                                path,
                                std::io::Error::other("filesystem loop detected"),
                            ));
                            continue;
                        }
                        match fs::read_dir(&path) {
                            Ok(entries) => stack.push(Directory {
                                path,
                                identity,
                                entries,
                            }),
                            Err(error) => discoveries.push(Discovery::Error(path, error)),
                        }
                    } else if is_audio_path(&path) || (library_scan && is_cue_path(&path)) {
                        discoveries.push(Discovery::File(path));
                    }
                }
                token.check()?;
                Ok::<_, anyhow::Error>((stack, discoveries))
            })
            .await
            .context("Scan directory batch worker failed")??;
        cancellation.check()?;
        on_batch(discoveries.drain(..));
    }
    cancellation.check()
}

fn traversal_error(
    root_index: usize,
    path: &Path,
    error: std::io::Error,
    processed: usize,
    result: &mut ScanResult,
    progress: &mut impl FnMut(ScanPhase, usize, Option<usize>, usize, Option<&Path>),
) {
    result.push_uncertainty(ScanUncertainty::Subtree {
        root_index,
        path: path.to_path_buf(),
    });
    result.push_error(|| format!("{}: {error}", path.display()));
    progress(
        ScanPhase::Discovering,
        processed,
        None,
        result.errors.len(),
        Some(path),
    );
}

async fn read_cue(
    workers: &BlockingExecutor,
    path: &Path,
    library_roots: &[PathBuf],
    cancellation: &ScanCancellation,
    sheets: Option<&mut super::playlist_io::ImportSheets>,
) -> Result<super::cue::CueSheet> {
    cancellation.check()?;
    path.to_str().context("CUE sheet path is not UTF-8")?;
    let importing = sheets.is_some();
    let sheet = match sheets {
        Some(sheets) => sheets
            .sheets
            .remove(path)
            .context("Import CUE sheet was not prepared"),
        None => {
            let bytes = super::input::read_input_async(
                workers,
                path,
                super::input::MAX_CUE_BYTES,
                cancellation,
            )
            .await
            .with_context(|| format!("Reading CUE {}", path.display()))?;
            let path = path.to_path_buf();
            let cancellation = cancellation.clone();
            workers
                .execute(move || super::cue::parse_input(&bytes, &path, &cancellation))
                .await
                .context("CUE parser worker failed")?
        }
    };
    cancellation.check()?;
    let mut sheet = sheet?;
    for track in &mut sheet.tracks {
        cancellation.check()?;
        let old_bytes = track.file.as_os_str().len();
        if let Some(retained) = &mut sheet.retained {
            retained.reserve(old_bytes)?;
        }
        track.file = logical_path(&track.file)
            .with_context(|| format!("resolve CUE source {}", track.file.display()))?;
        if let Some(retained) = &mut sheet.retained {
            // Prepared FILE paths are absolute: normalization cannot grow them.
            retained.release(old_bytes + old_bytes.saturating_sub(track.file.as_os_str().len()));
        }
        if !importing
            && !library_roots
                .iter()
                .any(|root| track.file.starts_with(root))
        {
            bail!(
                "CUE source {} is outside the configured library roots",
                track.file.display()
            );
        }
    }
    Ok(sheet)
}

fn cue_records(
    path: &Path,
    mut sheet: super::cue::CueSheet,
    sources: &HashMap<PathBuf, std::result::Result<Arc<ScanRecord>, SourceError>>,
    cancellation: &ScanCancellation,
    budget: Option<&super::import_budget::ImportBudget>,
) -> Result<(
    Vec<CueRecord>,
    Option<super::import_budget::ImportBudgetScope>,
)> {
    let mut workspace = budget.map(super::import_budget::ImportBudget::scoped);
    if let Some(workspace) = &mut workspace {
        workspace.reserve(sheet.tracks.len() * std::mem::size_of::<CueRecord>())?;
    }
    // Validate the complete sheet before publishing segments or source exemptions.
    let mut durations = Vec::with_capacity(sheet.tracks.len());
    for track in &mut sheet.tracks {
        cancellation.check()?;
        let source = sources
            .get(&track.file)
            .context("CUE source was not prepared")?
            .as_ref()
            .map_err(|error| anyhow!("{error}"))?;
        let duration = source
            .media
            .duration
            .filter(|duration| duration.is_finite() && *duration > 0.0)
            .with_context(|| {
                format!(
                    "CUE source {} has no finite duration",
                    source.path.display()
                )
            })?;
        let start = track.start_frame as f64 / 75.0;
        let end = track
            .end_frame
            .map_or(duration, |frame| frame as f64 / 75.0);
        if start >= duration || end <= start || end > duration + 1.0 / 75.0 {
            bail!(
                "CUE track {} has invalid boundaries {start}..{end} for source duration {duration}",
                track.number
            );
        }
        if track.title.is_none() {
            if let Some(retained) = &mut sheet.retained {
                retained.reserve(8)?;
            }
            track.title = Some(format!("Track {:02}", track.number));
        }
        durations.push(Some(end.min(duration) - start));
    }
    if let Some(retained) = &mut sheet.retained {
        retained.reserve(4 * std::mem::size_of::<usize>())?;
    }
    let sheet = Arc::new(sheet);
    let path = Arc::new(path.to_path_buf());
    let mut records = Vec::with_capacity(sheet.tracks.len());
    for (track, duration) in durations.into_iter().enumerate() {
        records.push(CueRecord::parsed(
            Arc::clone(
                sources[&sheet.tracks[track].file]
                    .as_ref()
                    .expect("validated source"),
            ),
            Arc::clone(&sheet),
            Arc::clone(&path),
            track,
            duration,
        ));
    }
    cancellation.check()?;
    Ok((records, workspace))
}

const DIRECTORY_BATCH_SIZE: usize = 64;

#[cfg(test)]
mod bound_tests {
    use super::*;

    #[test]
    fn uncertainty_overflow_alone_marks_the_scan_incomplete() {
        let mut result = ScanResult::default();
        for index in 0..MAX_RECORDED_SCAN_UNCERTAINTIES {
            result.push_uncertainty(ScanUncertainty::File(PathBuf::from(format!("/{index}"))));
        }
        result.push_uncertainty(ScanUncertainty::File(PathBuf::from("/0")));
        assert!(!result.scan_incomplete, "a duplicate is not an overflow");
        result.push_uncertainty(ScanUncertainty::File(PathBuf::from("/overflow")));
        assert_eq!(result.uncertainties.len(), MAX_RECORDED_SCAN_UNCERTAINTIES);
        assert!(result.scan_incomplete);
    }

    #[test]
    fn skipped_directory_overflow_alone_marks_the_scan_incomplete() {
        let mut result = ScanResult {
            roots: vec![PathBuf::from("/root")],
            ..ScanResult::default()
        };
        for index in 0..MAX_RECORDED_SKIPPED_DIRECTORIES {
            assert!(result.push_skipped_directory(0, Path::new(&format!("/root/{index}"))));
        }
        assert!(!result.push_skipped_directory(0, Path::new("/root/0")));
        assert!(!result.scan_incomplete, "a duplicate is not an overflow");
        assert!(!result.push_skipped_directory(0, Path::new("/root/overflow")));
        assert_eq!(
            result.skipped_directories.len(),
            MAX_RECORDED_SKIPPED_DIRECTORIES
        );
        assert!(result.skipped_directories_truncated);
        assert!(result.scan_incomplete);
        assert!(result.errors.is_empty());
    }
}

#[cfg(test)]
mod recheck_tests {
    use super::super::source::cache_modified_ns;
    use super::*;
    use rivu_audio::MediaInfo;

    fn cached(path: &Path) -> KnownFile {
        let metadata = fs::metadata(path).unwrap();
        KnownFile {
            size: metadata.len(),
            modified_ns: cache_modified_ns(metadata.modified().ok()),
            fingerprint: Some(blake3::hash(b"cached source")),
            probe_provenance: Default::default(),
            cue: None,
            media: Some(MediaInfo {
                title: "Cached".into(),
                artist: String::new(),
                album: String::new(),
                duration: Some(1.0),
                codec: "pcm".into(),
                channels: 2,
                sample_rate: 48000,
                bitrate_bps: None,
                bitrate_exact: false,
                track_number: None,
                disc_number: None,
                bits_per_sample: None,
                release_date: None,
                replaygain_track_gain: None,
            }),
        }
    }

    #[test]
    fn exact_recheck_never_expands_inputs_and_only_confirms_absence() {
        futures::executor::block_on(async {
            let workers = &BlockingExecutor::new(4);
            let directory = tempfile::tempdir().unwrap();
            let nested = directory.path().join("nested");
            fs::create_dir(&nested).unwrap();
            fs::write(nested.join("unregistered.wav"), b"audio not requested").unwrap();
            let sheet = directory.path().join("registered.cue");
            fs::write(
                &sheet,
                b"FILE \"nested/unregistered.wav\" WAVE\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n",
            )
            .unwrap();
            let missing = directory.path().join("absent.wav");
            let invalid = directory.path().join("invalid.wav");
            fs::write(&invalid, b"not audio").unwrap();
            let mut looked_up = Vec::new();
            let result = recheck_sources(
                workers,
                &[
                    nested.clone(),
                    sheet.clone(),
                    missing.clone(),
                    invalid.clone(),
                ],
                |paths| {
                    looked_up.extend(paths.iter().cloned());
                    std::future::ready(Ok(vec![None; paths.len()]))
                },
                false,
                &ScanCancellation::default(),
                |_, _, _, _, _| {},
            )
            .await
            .unwrap();
            assert_eq!(result.roots, vec![missing]);
            assert!(result.records.is_empty());
            assert_eq!(result.errors.len(), 3);
            assert!(
                looked_up
                    .iter()
                    .all(|path| path == &sheet || path == &invalid)
            );
            assert!(!looked_up.contains(&nested.join("unregistered.wav")));
        })
    }

    #[test]
    fn exact_recheck_reuses_cache_and_force_callback_bypasses_it() {
        futures::executor::block_on(async {
            let workers = &BlockingExecutor::new(4);
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("cached.wav");
            fs::write(&path, b"intentionally unprobeable cached bytes").unwrap();
            let known = cached(&path);
            let result = recheck_sources(
                workers,
                std::slice::from_ref(&path),
                |paths| std::future::ready(Ok(vec![Some(known.clone()); paths.len()])),
                false,
                &ScanCancellation::default(),
                |_, _, _, _, _| {},
            )
            .await
            .unwrap();
            assert_eq!(result.records.len(), 1);
            assert_eq!(result.records[0].media.title, "Cached");
            assert!(result.errors.is_empty());
            let forced = recheck_sources(
                workers,
                &[path],
                |paths| std::future::ready(Ok(vec![None; paths.len()])),
                false,
                &ScanCancellation::default(),
                |_, _, _, _, _| {},
            )
            .await
            .unwrap();
            assert!(forced.records.is_empty());
            assert_eq!(forced.errors.len(), 1);
            assert!(forced.roots.is_empty());
        })
    }

    #[test]
    fn exact_recheck_hashes_each_sources_actual_bytes() {
        futures::executor::block_on(async {
            let workers = BlockingExecutor::new(4);
            let directory = tempfile::tempdir().unwrap();
            let mut paths = Vec::new();
            for value in [123_i16, 456_i16] {
                let path = directory.path().join(format!("{value}.wav"));
                rivu_audio::test_support::write_i16_wav(
                    &path,
                    1,
                    8000,
                    std::iter::repeat_n(value, 150_000),
                )
                .unwrap();
                paths.push(path);
            }
            let result = recheck_sources(
                &workers,
                &paths,
                |paths| std::future::ready(Ok(vec![None; paths.len()])),
                false,
                &ScanCancellation::default(),
                |_, _, _, _, _| {},
            )
            .await
            .unwrap();
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            let returned: Vec<_> = result.records.iter().map(|record| &record.path).collect();
            assert_eq!(returned, paths.iter().collect::<Vec<_>>());
            for record in result.records {
                let expected = blake3::hash(&fs::read(&record.path).unwrap());
                assert_eq!(record.fingerprint, Some(expected));
            }
        });
    }

    #[test]
    fn exact_recheck_reports_lookup_failures_and_observes_cancellation_after_lookup() {
        futures::executor::block_on(async {
            let workers = &BlockingExecutor::new(4);
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("probe.wav");
            fs::write(&path, b"unreadable probe").unwrap();
            let failed = recheck_sources(
                workers,
                std::slice::from_ref(&path),
                |_| std::future::ready(Err(anyhow!("injected lookup failure"))),
                false,
                &ScanCancellation::default(),
                |_, _, _, _, _| {},
            )
            .await
            .unwrap();
            assert!(failed.records.is_empty());
            assert!(failed.roots.is_empty());
            assert_eq!(
                failed.errors,
                [format!("{}: injected lookup failure", path.display())]
            );
            let cancellation = ScanCancellation::default();
            let cancelled = recheck_sources(
                workers,
                &[path],
                |paths| {
                    cancellation.cancel();
                    std::future::ready(Ok(vec![None; paths.len()]))
                },
                false,
                &cancellation,
                |_, _, _, _, _| {},
            )
            .await;
            assert!(cancelled.is_err());
        })
    }
}
