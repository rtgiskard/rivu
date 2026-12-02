use super::*;
use anyhow::bail;

/// One owner for occurrence intent, navigation and the physical listening source.
/// QueueState remains the constant-size publication; no queue is retained here.
#[derive(Default)]
pub(super) struct PlaybackOwner {
    pub(super) generation: u64,
    // Audio seek identity is independent of the published clock correction revision.
    pub(super) progress_seek_revision: u64,
    pub(super) session: Option<PlaybackSession>,
    pub(super) retired: Option<RetiredPlayback>,
    pub(super) write_deferred: bool,
    pub(super) history_pending: bool,
    pending_history_writes: Vec<(i64, i64)>, // (track_id, played_at)
    activity_error: Option<String>,
    pub(super) pending_navigation: Option<PlaybackStatus>,
    pub(super) projection_stale: bool,
    pub(super) selection_pending: bool,
    pub(super) history: Vec<u64>,
    pub(super) history_cursor: usize,
    pub(super) processing_resume_generation: Option<u64>,
    pub(super) output_prior_underruns: u64,
    pub(super) output_prior_missing_seconds: f64,
    live_source: Option<u64>,
    physically_closed_source: Option<u64>,
    autoplay: Option<Autoplay>,
}

impl PlaybackOwner {
    pub(super) fn new(generation: u64) -> Self {
        Self {
            generation,
            ..Self::default()
        }
    }

    pub(super) fn admit_source(&mut self) {
        self.processing_resume_generation = None;
        self.progress_seek_revision = 0;
        self.live_source = Some(self.generation);
        self.physically_closed_source = None;
    }

    fn confirm_source_closed(&mut self, generation: u64) {
        if self.live_source == Some(generation) {
            self.physically_closed_source = self.live_source.take();
        }
    }

    pub(super) fn reset_history(&mut self) {
        self.history.clear();
        self.history_cursor = 0;
    }

    pub(super) fn record_history(&mut self, id: u64) {
        const MAX_NAVIGATION_HISTORY: usize = 4096;
        self.history.truncate(self.history_cursor);
        self.history.push(id);
        if self.history.len() > MAX_NAVIGATION_HISTORY {
            self.history
                .drain(..self.history.len() - MAX_NAVIGATION_HISTORY);
        }
        self.history_cursor = self.history.len();
    }

    pub(super) fn select_occurrence(&mut self, id: u64, history: QueueHistory) {
        self.physically_closed_source = None;
        self.selection_pending = true;
        match history {
            QueueHistory::Record => self.record_history(id),
            QueueHistory::Preserve => {}
            QueueHistory::Restore(cursor) => self.history_cursor = cursor,
        }
    }

    pub(super) fn cancel_navigation(&mut self) {
        self.autoplay = None;
        self.pending_navigation = None;
    }

    pub(super) fn deferred_navigation_control(
        &mut self,
        command: &Command,
        displayed: PlaybackStatus,
    ) -> bool {
        let status = self.pending_navigation.as_mut().or_else(|| {
            self.autoplay
                .as_mut()?
                .scan
                .as_mut()
                .map(|scan| &mut scan.status)
        });
        let Some(status) = status else { return false };
        *status = match command {
            Command::Pause => PlaybackStatus::Paused,
            Command::Toggle if displayed == PlaybackStatus::Playing => PlaybackStatus::Paused,
            Command::Resume | Command::Toggle => PlaybackStatus::Playing,
            _ => return false,
        };
        true
    }

    pub(super) fn replace_occurrences(&mut self) {
        self.selection_pending = false;
        self.physically_closed_source = None;
        self.reset_history();
    }
}

/// Repeat All search after natural advancement. Occurrences, not tracks, are
/// excluded, so duplicates remain independent choices.
#[derive(Default)]
struct Autoplay {
    initial_revision: Option<u64>,
    attempted: std::collections::HashSet<u64>,
    skipped: usize,
    last_failure: Option<String>,
    scan: Option<AutoplayScan>,
}

struct AutoplayScan {
    structure_revision: u64,
    next: usize,
    remaining: usize,
    status: PlaybackStatus,
    previous: PreviousSource,
}

enum AutoplayStep {
    Play(u64),
    Continue(AutoplayScan),
    Exhausted,
}

impl Autoplay {
    fn notice(&self, exhausted: bool) -> Option<String> {
        self.last_failure.as_ref().map(|reason| {
            let outcome = if exhausted {
                "; no playable tracks found"
            } else {
                ""
            };
            format!(
                "Skipped {} unavailable queue occurrence(s){outcome}. Last failure: {reason}",
                self.skipped
            )
        })
    }
}

pub(super) enum QueueHistory {
    Record,
    Preserve,
    Restore(usize),
}

// An ordinary scan retains its stop acknowledgement across batches. Navigation
// deferred by database maintenance checks the worker again when it resumes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PreviousSource {
    NeedsStop,
    Stopped,
}

enum QueueStep {
    Stay,
    Stop,
    Play(u64),
    Autoplay,
}

pub(super) struct SourceReplacement {
    pub(super) generation: u64,
    pub(super) heard: f64,
    pub(super) position: f64,
    pub(super) status: PlaybackStatus,
}

pub(super) struct PlaybackSession {
    // The source admitted by Load, shared with the initial current-track projection.
    // Library refreshes may update metadata but cannot replace this session's source.
    pub(super) loaded_track: Arc<Track>,
    pub(super) source: Option<(crate::store::PlaybackSource, std::fs::Metadata)>,
    pub(super) duration: Option<f64>,
    pub(super) pending_bitrate: Option<(u64, bool)>,
    pub(super) heard: f64,
    pub(super) started: bool,
    pub(super) counted: bool,
    pub(super) last_heard_at: Option<i64>,
    pub(super) history_removed: bool,
    pub(super) paused_at: Option<i64>,
}
impl PlaybackSession {
    fn count_pending(&self, threshold_percent: f64) -> bool {
        self.started
            && !self.counted
            && self
                .duration
                .is_some_and(|duration| self.heard > duration * threshold_percent / 100.0)
    }

    fn accept_duration(&mut self, duration: Option<f64>, replace: bool) {
        if replace || self.duration.is_none() {
            self.duration = duration
                .filter(|duration| duration.is_finite() && *duration > 0.0)
                .or(self.duration);
        }
    }

    fn accept_progress(&mut self, heard: f64) -> bool {
        self.started && self.record_confirmed_heard(heard)
    }

    fn record_confirmed_heard(&mut self, heard: f64) -> bool {
        let heard_at = self.paused_at.map_or_else(now, |at| now().min(at));
        self.record_heard(heard, heard_at)
    }

    pub(super) fn record_heard(&mut self, heard: f64, heard_at: i64) -> bool {
        if !heard.is_finite() || heard <= self.heard {
            return false;
        }
        self.heard = heard;
        let next = Some(
            self.last_heard_at
                .map_or(heard_at, |previous| previous.max(heard_at)),
        );
        std::mem::replace(&mut self.last_heard_at, next) != next
    }
}
pub(super) struct RetiredPlayback {
    pub(super) stats: PlaybackSession,
    /// The fenced source still owes its final heard-time snapshot.
    pub(super) pending_close: Option<u64>,
}

fn modified_ns(metadata: &std::fs::Metadata) -> Option<i64> {
    rivu_utils::regular_file::modified_unix_ns(metadata.modified().ok()?)
        .filter(|ns| *ns != i64::MIN)
}

fn same_source_file(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    if !after.is_file()
        || before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        before.dev() == after.dev()
            && before.ino() == after.ino()
            && before.ctime() == after.ctime()
            && before.ctime_nsec() == after.ctime_nsec()
    }
    #[cfg(not(unix))]
    {
        before.created().ok() == after.created().ok()
    }
}

// Persistence takes the source's facts explicitly. Core owns publication and
// navigation, neither of which may be borrowed by a retired source.
fn accept_session_start(session: &mut PlaybackSession, info: &MediaInfo) {
    let played_at = session.paused_at.map_or_else(now, |at| now().min(at));
    session.started = true;
    session.last_heard_at = Some(played_at);
    session.accept_duration(info.duration, true);
    if let Some(bitrate) = info.bitrate_bps {
        accept_session_bitrate(session, bitrate, info.bitrate_exact);
    }
}

fn persist_session_count(
    store: &Store,
    session: &mut PlaybackSession,
    threshold_percent: f64,
) -> Result<Option<crate::store::TrackStats>> {
    if !session.count_pending(threshold_percent) {
        return Ok(None);
    }
    let stats = store.increment_play_count(session.loaded_track.id)?;
    // Commit precedes publication: projection failure must never recount.
    session.counted = true;
    Ok(Some(stats))
}

fn persist_session_bitrate(
    store: &Store,
    session: &mut PlaybackSession,
    deferred: bool,
) -> Option<(u64, bool)> {
    if deferred {
        return None;
    }
    let (bitrate, exact) = session.pending_bitrate.take()?;
    let (source, before) = session.source.as_ref()?;
    if !std::fs::metadata(&source.path).is_ok_and(|after| same_source_file(before, &after)) {
        return None;
    }
    match store.upgrade_bitrate(source, bitrate, exact) {
        Ok(true) => Some((bitrate, exact)),
        Ok(false) => None,
        Err(error) => {
            tracing::warn!(error = ?error, "playback_bitrate_not_saved");
            None
        }
    }
}

fn accept_session_bitrate(session: &mut PlaybackSession, bitrate: u64, exact: bool) {
    if bitrate > 0 && (exact || !session.pending_bitrate.is_some_and(|(_, exact)| exact)) {
        session.pending_bitrate = Some((bitrate, exact));
    }
}

fn accept_session_end(session: &mut PlaybackSession, duration: Option<f64>, bitrate: Option<u64>) {
    if !session.started {
        return;
    }
    session.accept_duration(duration, false);
    if session.loaded_track.cue.is_none()
        && let Some(bitrate) = bitrate
    {
        accept_session_bitrate(session, bitrate, true);
    }
}

impl Core {
    fn accept_output_diagnostics(
        &mut self,
        mut state: Arc<rivu_protocol::model::AudioOutputState>,
    ) {
        let current_source = state.source_generation == self.transport.generation;
        let closing_source = !state.active
            && self.state.playback.status == PlaybackStatus::Stopped
            && self.transport.live_source == Some(state.source_generation)
            && self
                .state
                .playback
                .audio_output
                .as_ref()
                .is_some_and(|old| old.source_generation == state.source_generation);
        if (!current_source && !closing_source)
            || self
                .state
                .playback
                .audio_output
                .as_ref()
                .is_some_and(|old| {
                    old.source_generation == state.source_generation
                        && (old.segment > state.segment
                            || (old.segment == state.segment && !old.active && state.active))
                })
        {
            return;
        }
        let totals = Arc::make_mut(&mut state);
        totals.session_underruns = totals
            .session_underruns
            .saturating_add(self.transport.output_prior_underruns);
        totals.session_missing_seconds += self.transport.output_prior_missing_seconds;
        self.state.playback.audio_output = Some(state);
    }

    pub(in crate::core) fn playback_metadata(track: &Track) -> Arc<audio::PlaybackMetadata> {
        Arc::new(audio::PlaybackMetadata {
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            replaygain_track_gain: track.replaygain_track_gain,
        })
    }

    fn audio_settings_failed(&mut self, event: AudioEvent) {
        match event {
            AudioEvent::OutputSettingsFailed {
                request,
                device,
                auto_mix,
                message,
            } if request == self.output_settings_request
                && device == self.preferences.live().output_device
                && auto_mix == self.preferences.settings().pipewire_auto_mix =>
            {
                self.state.system.last_error = Some(message);
            }
            AudioEvent::EqualizerSettingsFailed {
                generation,
                config,
                message,
            } if generation.is_none_or(|value| value == self.transport.generation)
                && *config == self.playback_equalizer() =>
            {
                self.state.system.last_error = Some(message);
            }
            _ => {}
        }
    }

    pub(in crate::core) fn audio_event(&mut self, event: AudioEvent) -> Result<()> {
        match event {
            AudioEvent::OutputDiagnostics(state) => self.accept_output_diagnostics(state),
            AudioEvent::Started { generation, info } if generation == self.transport.generation => {
                self.transport.processing_resume_generation = None;
                let accepting_start = self
                    .transport
                    .session
                    .as_ref()
                    .is_some_and(|session| !session.started);
                if let Err(error) = self.playback_started(info) {
                    self.stop().with_context(|| format!("{error:#}"))?;
                    return Err(error);
                }
                if accepting_start && let Some(autoplay) = self.transport.autoplay.as_mut() {
                    // A real start ends this search; a later read failure of
                    // this naturally reached track starts a fresh one.
                    *autoplay = Autoplay::default();
                }
            }
            AudioEvent::Progress {
                generation,
                seek_revision,
                position_seconds,
                listened_seconds,
            } if generation == self.transport.generation => {
                // Heard time is cumulative; only position loses authority after a seek.
                let position = (seek_revision == self.transport.progress_seek_revision)
                    .then_some(position_seconds);
                self.playback_progress(position, listened_seconds)?;
            }
            AudioEvent::Ended {
                generation,
                completed_duration,
                bitrate_bps,
            } if generation == self.transport.generation => {
                // The worker claims EOF against seek admission before closing.
                // A current-generation Ended is therefore authoritative for navigation.
                self.playback_ended(completed_duration, bitrate_bps);
                let status = self.state.playback.status;
                self.transport.autoplay = None;
                self.stop_playback()?;
                let step = self.next_queue_step(true, status)?;
                self.take_queue_step(step, status, PreviousSource::Stopped)?;
            }
            AudioEvent::SeekRejected {
                revision,
                snapshot,
                message,
            } if snapshot.generation == self.transport.generation
                && revision == self.state.playback.seek_revision =>
            {
                self.state.playback.position = snapshot.position_seconds;
                // Publish the correction to clock consumers without reusing an intent ID.
                self.state.playback.seek_revision = revision.wrapping_add(1);
                self.state.system.last_error = Some(message);
                self.playback_progress(Some(snapshot.position_seconds), snapshot.listened_seconds)?;
            }
            AudioEvent::Failed {
                generation,
                kind,
                message,
            } if generation == self.transport.generation => {
                let resume_failed = self.transport.processing_resume_generation == Some(generation);
                if kind == audio::AudioFailureKind::Source
                    && self.transport.autoplay.is_some()
                    && self.preferences.live().repeat == RepeatMode::All
                    && !resume_failed
                {
                    let status = self.state.playback.status;
                    let failed = self.state.queue.current_id;
                    let path = self.state.current_track().map(|track| track.path.clone());
                    self.stop_for_replacement(PreviousSource::NeedsStop)
                        .with_context(|| message.clone())?;
                    // An absent or empty music folder affects every track
                    // below it: stop rather than walk the queue.
                    if let Some(path) = &path
                        && let Some(root) = self.unavailable_root(path)
                    {
                        self.transport.autoplay = None;
                        self.state.system.last_error = Some(format!(
                            "Music folder unavailable: {}; cannot open {}",
                            root.display(),
                            path.display()
                        ));
                        return Ok(());
                    }
                    let autoplay = self.transport.autoplay.as_mut().expect("search is active");
                    autoplay.attempted.extend(failed);
                    autoplay.skipped += 1;
                    autoplay.last_failure = Some(path.map_or_else(
                        || message.clone(),
                        |path| format!("{message} ({})", path.display()),
                    ));
                    self.state.system.last_error = autoplay.notice(false);
                    self.continue_autoplay(status, PreviousSource::Stopped)?;
                } else {
                    self.stop().with_context(|| message.clone())?;
                    if resume_failed {
                        self.processing_bypass(true)?;
                    }
                    self.state.system.last_error = Some(message);
                }
            }
            event @ (AudioEvent::OutputSettingsFailed { .. }
            | AudioEvent::EqualizerSettingsFailed { .. }) => self.audio_settings_failed(event),
            event @ (AudioEvent::Started { generation, .. }
            | AudioEvent::Progress { generation, .. }
            | AudioEvent::Ended { generation, .. })
                if self
                    .transport
                    .retired
                    .as_ref()
                    .is_some_and(|retired| retired.pending_close == Some(generation)) =>
            {
                self.retired_audio_event(event)?;
            }
            AudioEvent::DecoderStopped { snapshot }
                if self.transport.live_source == Some(snapshot.generation) =>
            {
                // A late physical close may settle an uncertain stop. It cannot
                // retire a newer source, advance navigation or fence twice.
                self.transport.confirm_source_closed(snapshot.generation);
                if snapshot.generation == self.transport.generation {
                    self.finish_playback(Ok(Some(snapshot)), Ok(()))?;
                } else {
                    self.accept_retired_snapshot(snapshot);
                    self.state.playback.stopped_source_generation =
                        self.transport.physically_closed_source;
                    self.flush_deferred_playback()?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    pub(in crate::core) fn playback_source(
        &self,
        track: &Track,
        track_metadata: Option<std::fs::Metadata>,
    ) -> Result<Option<(crate::store::PlaybackSource, std::fs::Metadata)>> {
        if track.bitrate_bps.is_some() && track.bitrate_exact {
            return Ok(None);
        }
        let Some(source) = self.store.playback_source(track)? else {
            return Ok(None);
        };
        let metadata = track_metadata.or_else(|| std::fs::metadata(&source.path).ok());
        let Some(metadata) = metadata else {
            return Ok(None);
        };
        Ok((metadata.is_file()
            && source.file_size == metadata.len()
            && Some(source.modified_ns) == modified_ns(&metadata))
        .then_some((source, metadata)))
    }

    fn publish_playback_bitrate(&mut self, track_id: i64, bitrate: u64, exact: bool) {
        let library = &mut self.state.library;
        library.bitrate_revision = library.bitrate_revision.wrapping_add(1);
        if let Some(current) = self.state.current_track.as_mut()
            && current.id == track_id
        {
            let current = Arc::make_mut(current);
            current.bitrate_bps = Some(bitrate);
            current.bitrate_exact = exact;
        }
    }

    fn playback_ended(&mut self, duration: Option<f64>, bitrate: Option<u64>) {
        let deferred = self.database_maintenance_active();
        let Some(session) = self
            .transport
            .session
            .as_mut()
            .filter(|session| session.started)
        else {
            return;
        };
        // EOF resolves only unknown duration, never a seek or final snapshot.
        accept_session_end(session, duration, bitrate);
        self.state.playback.duration = session.duration;
        let track_id = session.loaded_track.id;
        let bitrate = persist_session_bitrate(&self.store, session, deferred);
        self.transport.write_deferred |= session.pending_bitrate.is_some();
        if let Some((bitrate, exact)) = bitrate {
            self.publish_playback_bitrate(track_id, bitrate, exact);
        }
    }

    pub(in crate::core) fn start(&mut self, queue_id: u64, history: QueueHistory) -> Result<()> {
        self.start_with_status(queue_id, history, PlaybackStatus::Playing)
    }
    pub(in crate::core) fn start_with_status(
        &mut self,
        queue_id: u64,
        history: QueueHistory,
        status: PlaybackStatus,
    ) -> Result<()> {
        self.transport.autoplay = None;
        self.start_occurrence(queue_id, history, status, true, PreviousSource::NeedsStop)
    }

    pub(super) fn play_after_queue_replacement(&mut self, first: u64) -> Result<()> {
        self.start_occurrence(
            first,
            QueueHistory::Record,
            PlaybackStatus::Playing,
            true,
            PreviousSource::Stopped,
        )
    }

    /// The configured root containing `path` when it is absent, unreadable or
    /// empty, as with an unmounted removable or network volume.
    fn unavailable_root(&self, path: &std::path::Path) -> Option<std::path::PathBuf> {
        let roots = library::normalize_roots(&self.preferences.settings().library_roots).ok()?;
        let root = roots
            .into_iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.as_os_str().len())?;
        let available = std::fs::read_dir(&root)
            .is_ok_and(|mut entries| entries.next().is_some_and(|entry| entry.is_ok()));
        (!available).then_some(root)
    }

    /// Manual starts check for a missing file up front. Autoplay leaves it to
    /// the decoder, so every source failure reaches the same `Failed` handler.
    fn start_occurrence(
        &mut self,
        queue_id: u64,
        history: QueueHistory,
        status: PlaybackStatus,
        check_missing: bool,
        previous: PreviousSource,
    ) -> Result<()> {
        self.ensure_queue_control_ready()?;
        let (track_id, position) = self
            .store
            .queue_location(queue_id)?
            .context("Queue entry not found")?;
        // Validate the destination before interrupting a source. Retiring events
        // may enrich this same track, so load its final facts after the stop.
        if previous == PreviousSource::NeedsStop {
            self.track(track_id)?;
        }
        if self.transport.retired.is_some() {
            self.flush_deferred_playback()?;
        }
        self.stop_for_replacement(previous)?;
        anyhow::ensure!(
            self.transport.retired.is_none(),
            "Previous audio source has not confirmed its final stop"
        );
        let track = Arc::new(self.track(track_id)?);
        let check_file = check_missing && status != PlaybackStatus::Stopped;
        let track_metadata = if check_file {
            std::fs::metadata(&track.path).ok()
        } else {
            None
        };
        if check_file
            && !track_metadata
                .as_ref()
                .is_some_and(std::fs::Metadata::is_file)
        {
            let path = track.path.display().to_string();
            let root = self.unavailable_root(&track.path);
            self.accept_loaded_occurrence(
                queue_id,
                position,
                track,
                PlaybackStatus::Stopped,
                history,
            )?;
            if let Some(root) = root {
                bail!(
                    "Music folder unavailable: {}; cannot open {path}",
                    root.display()
                );
            }
            bail!("Missing audio file: {path}");
        }
        if status != PlaybackStatus::Stopped {
            let source = self
                .playback_source(&track, track_metadata)
                .unwrap_or_else(|error| {
                    tracing::warn!(error = ?error, "playback_bitrate_identity_unavailable");
                    None
                });
            self.engine.send(AudioCommand::Load {
                path: track.path.clone(),
                decoder_hint: track.decoder_hint,
                metadata: Self::playback_metadata(&track),
                range: track
                    .cue
                    .as_ref()
                    .map(|cue| rivu_protocol::audio::PlaybackRange {
                        start_seconds: cue.start_seconds(),
                        end_seconds: cue.end_seconds(),
                    }),
                generation: self.transport.generation,
                start_seconds: 0.0,
                paused: status == PlaybackStatus::Paused,
            })?;
            self.transport.admit_source();
            self.transport.session = Some(PlaybackSession {
                loaded_track: Arc::clone(&track),
                source,
                duration: track
                    .duration
                    .filter(|duration| duration.is_finite() && *duration > 0.0),
                pending_bitrate: None,
                heard: 0.0,
                started: false,
                counted: false,
                last_heard_at: None,
                history_removed: false,
                paused_at: (status == PlaybackStatus::Paused).then(now),
            });
        }
        self.accept_loaded_occurrence(queue_id, position, track, status, history)
    }
    pub(in crate::core) fn count_play(&mut self) -> Result<()> {
        if self.database_maintenance_active() {
            self.transport.write_deferred = true;
            return Ok(());
        }
        let Some(session) = self.transport.session.as_mut() else {
            return Ok(());
        };
        let track_id = session.loaded_track.id;
        let stats = persist_session_count(
            &self.store,
            session,
            self.preferences.settings().play_count_threshold_percent,
        )?;
        if let Some(stats) = stats {
            self.project_playback_stats(track_id, stats);
        }
        Ok(())
    }
    pub(in crate::core) fn playback_started(&mut self, info: MediaInfo) -> Result<()> {
        let Some(session) = self
            .transport
            .session
            .as_mut()
            .filter(|session| !session.started)
        else {
            return Ok(());
        };
        accept_session_start(session, &info);
        self.state.playback.last_heard_at = session.last_heard_at;
        self.state.playback.duration = session.duration;
        let history = session_history_time(session);
        self.finish_playback_start(history)
    }
    pub(in crate::core) fn playback_progress(
        &mut self,
        position: Option<f64>,
        heard: f64,
    ) -> Result<()> {
        if let Some(session) = self.transport.session.as_mut()
            && session.started
        {
            if let Some(position) = position.filter(|position| position.is_finite()) {
                self.state.playback.position = position;
            }
            if session.accept_progress(heard) {
                self.state.playback.last_heard_at = session.last_heard_at;
                if let Some((id, at)) = session_history_time(session) {
                    self.queue_history_time(id, at);
                }
            }
            self.count_play()?;
        }
        Ok(())
    }
    fn accept_retired_snapshot(&mut self, snapshot: audio::AudioSnapshot) {
        let Some(retired) = self
            .transport
            .retired
            .as_mut()
            .filter(|retired| retired.pending_close == Some(snapshot.generation))
        else {
            return;
        };
        let changed = retired
            .stats
            .record_confirmed_heard(snapshot.listened_seconds);
        retired.pending_close = None;
        if changed {
            self.state.playback.last_heard_at = retired.stats.last_heard_at;
            if let Some((id, at)) = session_history_time(&retired.stats) {
                self.queue_history_time(id, at);
                self.update_stopped_history_time(id, at);
            }
        }
        self.transport.write_deferred = true;
    }

    fn retired_audio_event(&mut self, event: AudioEvent) -> Result<()> {
        let retired = self
            .transport
            .retired
            .as_mut()
            .expect("retired producer was checked");
        let session = &mut retired.stats;
        match event {
            AudioEvent::Started { info, .. } if !session.started => {
                accept_session_start(session, &info);
                self.state.playback.last_heard_at = session.last_heard_at;
                let history = session_history_time(session);
                self.finish_playback_start(history)
            }
            AudioEvent::Progress {
                listened_seconds, ..
            } => {
                if session.accept_progress(listened_seconds) {
                    self.state.playback.last_heard_at = session.last_heard_at;
                    if let Some((id, at)) = session_history_time(session) {
                        self.queue_history_time(id, at);
                        self.update_stopped_history_time(id, at);
                    }
                }
                Ok(())
            }
            AudioEvent::Ended {
                completed_duration,
                bitrate_bps,
                ..
            } => {
                accept_session_end(session, completed_duration, bitrate_bps);
                self.transport.write_deferred = true;
                self.flush_deferred_playback()
            }
            _ => Ok(()),
        }
    }

    pub(in crate::core) fn retiring_audio_event(
        &mut self,
        generation: u64,
        event: AudioEvent,
    ) -> Result<()> {
        match event {
            AudioEvent::OutputDiagnostics(state) => self.accept_output_diagnostics(state),
            event @ (AudioEvent::Started { generation, .. }
            | AudioEvent::Progress { generation, .. }
            | AudioEvent::Ended { generation, .. })
                if self
                    .transport
                    .retired
                    .as_ref()
                    .is_some_and(|retired| retired.pending_close == Some(generation)) =>
            {
                self.retired_audio_event(event)?
            }
            AudioEvent::DecoderStopped { snapshot } => {
                self.transport.confirm_source_closed(snapshot.generation);
                if snapshot.generation == generation {
                    self.playback_progress(
                        Some(snapshot.position_seconds),
                        snapshot.listened_seconds,
                    )?;
                } else {
                    self.accept_retired_snapshot(snapshot);
                }
            }
            AudioEvent::Started {
                generation: event_generation,
                info,
            } if event_generation == generation => self.playback_started(info)?,
            AudioEvent::Progress {
                generation: event_generation,
                position_seconds,
                listened_seconds,
                ..
            } if event_generation == generation => {
                self.playback_progress(Some(position_seconds), listened_seconds)?;
            }
            AudioEvent::Ended {
                generation: event_generation,
                completed_duration,
                bitrate_bps,
            } if event_generation == generation => {
                self.playback_ended(completed_duration, bitrate_bps);
            }
            // Settings failures describe the current desired configuration, not
            // terminal playback control. Admit them before fencing this source.
            event @ (AudioEvent::OutputSettingsFailed { .. }
            | AudioEvent::EqualizerSettingsFailed { .. }) => self.audio_settings_failed(event),
            // Retiring terminal events cannot advance, recursively stop, or revive playback.
            _ => {}
        }
        Ok(())
    }

    pub(in crate::core) fn drain_playback_events(&mut self, generation: u64) -> Result<()> {
        let mut result = Ok(());
        while let Ok(event) = self
            .engine
            .events
            .as_mut()
            .expect("Core owns audio events")
            .try_recv()
        {
            result = result.and(self.retiring_audio_event(generation, event));
        }
        result
    }
    pub(in crate::core) fn finish_playback(
        &mut self,
        snapshot: Result<Option<audio::AudioSnapshot>>,
        bookkeeping: Result<()>,
    ) -> Result<()> {
        let generation = self.transport.generation;
        // A request can beat a queued Started even though the worker has already
        // played audio. Acknowledged stops make that queued bookkeeping safe to
        // consume before generation fencing; errors still fence below.
        let bookkeeping = if snapshot.is_ok() {
            let drained = self.drain_playback_events(generation);
            bookkeeping.and(drained)
        } else {
            bookkeeping
        };
        if let Some(snapshot) = snapshot
            .as_ref()
            .ok()
            .and_then(|snapshot| snapshot.as_ref())
        {
            self.transport.confirm_source_closed(snapshot.generation);
            self.accept_retired_snapshot(*snapshot);
        }
        // A physical acknowledgement and a statistics commit are independent facts.
        // Unknown stop outcomes fence events but never manufacture a close receipt.
        let had_source = self.transport.live_source == Some(generation)
            || self.transport.session.is_some()
            || self.transport.physically_closed_source == Some(generation);
        if had_source {
            self.transport.generation = self.transport.generation.wrapping_add(1);
            self.state.playback.seek_revision = self.state.playback.seek_revision.wrapping_add(1);
        }
        self.clear_processing_audition("Audition resume cancelled because playback stopped");
        self.transport.processing_resume_generation = None;
        self.state.playback.status = PlaybackStatus::Stopped;
        self.state.playback.position = 0.0;
        self.state.playback.stopped_source_generation = self.transport.physically_closed_source;
        let pending_close = snapshot.as_ref().err().and(self.transport.live_source);
        let (snapshot, stopped) = match snapshot {
            Ok(snapshot) => (snapshot, Ok(())),
            Err(error) => (None, Err(error)),
        };
        if let Some(playback) = &mut self.transport.session
            && let Some(snapshot) = snapshot
            && snapshot.generation == generation
            && snapshot.listened_seconds.is_finite()
        {
            // Late paused confirmations still count as heard audio, but
            // their activity timestamp cannot cross the pause boundary.
            if playback.record_confirmed_heard(snapshot.listened_seconds) {
                self.state.playback.last_heard_at = playback.last_heard_at;
                if let Some((id, at)) = session_history_time(playback) {
                    self.queue_history_time(id, at);
                }
            }
        }
        if let Some(stats) = self.transport.session.take() {
            debug_assert!(self.transport.retired.is_none());
            if let Some((id, at)) = session_history_time(&stats) {
                self.update_stopped_history_time(id, at);
            }
            self.transport.retired = Some(RetiredPlayback {
                stats,
                pending_close,
            });
            self.transport.write_deferred = true;
        }
        if stopped.is_err() || bookkeeping.is_err() {
            self.transport.pending_navigation = None;
        }
        // Retain the same bounded producer owner on ordinary stop failures as
        // during maintenance. Neither a projection error nor an activity write
        // may skip an independently eligible count or discard confirmed facts.
        let statistics = self.flush_deferred_playback();
        stopped.and(bookkeeping).and(statistics)
    }
    pub(in crate::core) fn stop_playback(&mut self) -> Result<()> {
        self.cancel_pending_processing_resume("Audition resume cancelled because playback stopped");
        let mut stop = self.engine.stop_request();
        let generation = self.transport.generation;
        let mut bookkeeping = Ok(());
        // Only the persistent synchronous business owner enters this wait.
        // The application executor remains free, and the stop handle is the sole audio
        // event consumer until it returns the receiver (also on timeout).
        let snapshot = futures::executor::block_on(stop.wait(|event| {
            if let Err(error) = self.retiring_audio_event(generation, event)
                && bookkeeping.is_ok()
            {
                bookkeeping = Err(error);
            }
        }))
        .map(Some);
        self.engine.restore_events(stop.into_events());
        self.finish_playback(snapshot, bookkeeping)
    }

    pub(in crate::core) fn stop(&mut self) -> Result<()> {
        self.transport.cancel_navigation();
        self.stop_for_replacement(PreviousSource::NeedsStop)
    }

    fn stop_for_replacement(&mut self, previous: PreviousSource) -> Result<()> {
        // Stop relinquishes pending audition intent even without a physical source.
        // Prepared graph handoff consumes its intent before establishing a source.
        self.pending_processing_audition = None;
        self.transport.pending_navigation = None;
        if previous == PreviousSource::Stopped
            && self.transport.session.is_none()
            && self.transport.retired.is_none()
        {
            return Ok(());
        }
        let result = self.stop_playback();
        if result.is_err() {
            self.transport.autoplay = None;
        }
        result
    }

    pub(in crate::core) fn prepare_source_replacement(&mut self) -> Result<SourceReplacement> {
        let generation = self.transport.generation;
        let mut bookkeeping = Ok(());
        let mut stop = self.engine.stop_request();
        let snapshot = futures::executor::block_on(stop.wait(|event| {
            let result = self.retiring_audio_event(generation, event);
            if bookkeeping.is_ok() {
                bookkeeping = result;
            }
        }));
        self.engine.restore_events(stop.into_events());
        let snapshot = match snapshot {
            Ok(snapshot) if snapshot.generation == generation => {
                self.transport.confirm_source_closed(generation);
                snapshot
            }
            Ok(snapshot) => {
                self.finish_playback(
                    Ok(Some(snapshot)),
                    Err(anyhow::anyhow!(
                        "Audio stop snapshot belongs to a different playback generation"
                    )),
                )?;
                bail!("Audio source replacement was rejected");
            }
            Err(error) => {
                self.finish_playback(Err(error), bookkeeping)?;
                bail!("Audio source replacement could not stop its source");
            }
        };
        let drained = self.drain_playback_events(generation);
        let progress =
            self.playback_progress(Some(snapshot.position_seconds), snapshot.listened_seconds);
        if let Err(error) = bookkeeping.and(drained).and(progress) {
            self.finish_playback(Ok(Some(snapshot)), Err(error))?;
            bail!("Audio source replacement bookkeeping failed");
        }
        Ok(SourceReplacement {
            generation: generation.wrapping_add(1),
            heard: self
                .transport
                .session
                .as_ref()
                .map_or(0.0, |session| session.heard),
            position: self.state.playback.position,
            status: self.state.playback.status,
        })
    }

    pub(in crate::core) fn commit_source_replacement(
        &mut self,
        command: AudioCommand,
    ) -> Result<()> {
        if let Err(error) = self.engine.send_with_rejection(command, |command| {
            if let AudioCommand::GraphAudition { runner, .. } = command {
                self.processing.retire_runner(*runner);
            }
        }) {
            return self.finish_playback(Ok(None), Err(error));
        }
        if let Some(state) = self.state.playback.audio_output.take() {
            self.transport.output_prior_underruns = state.session_underruns;
            self.transport.output_prior_missing_seconds = state.session_missing_seconds;
        }
        self.transport.autoplay = None;
        self.transport.generation = self.transport.generation.wrapping_add(1);
        self.transport.admit_source();
        self.state.playback.seek_revision = self.state.playback.seek_revision.wrapping_add(1);
        self.state.playback.stopped_source_generation = None;
        Ok(())
    }

    pub(in crate::core) fn resume(&mut self) -> Result<()> {
        if self.state.playback.status == PlaybackStatus::Playing {
            return Ok(());
        }
        if self.state.playback.status == PlaybackStatus::Stopped {
            self.ensure_queue_control_ready()?;
            let id = match self.state.queue.current_id {
                Some(id) => id,
                None => match self.store.queue_id_at(0)? {
                    Some(id) => id,
                    None => return Ok(()),
                },
            };
            let history = if self
                .transport
                .history_cursor
                .checked_sub(1)
                .and_then(|index| self.transport.history.get(index))
                == Some(&id)
            {
                QueueHistory::Preserve
            } else {
                QueueHistory::Record
            };
            return self.start(id, history);
        }
        self.engine.send(AudioCommand::Pause(false))?;
        if let Some(session) = self.transport.session.as_mut() {
            session.paused_at = None;
        }
        self.state.playback.status = PlaybackStatus::Playing;
        Ok(())
    }

    pub(in crate::core) fn pause(&mut self) -> Result<()> {
        if self.state.playback.status != PlaybackStatus::Playing {
            return Ok(());
        }
        self.engine.send(AudioCommand::Pause(true))?;
        if let Some(session) = self.transport.session.as_mut() {
            session.paused_at.get_or_insert(now());
        }
        self.state.playback.status = PlaybackStatus::Paused;
        Ok(())
    }
    /// Probe one contiguous batch. A wrap starts at zero on the next dispatch.
    /// Reordering invalidates positions, while attempted occurrence IDs survive.
    fn scan_autoplay_batch(
        &mut self,
        status: PlaybackStatus,
        previous: PreviousSource,
    ) -> Result<AutoplayStep> {
        self.ensure_queue_control_ready()?;
        let total = self.state.queue.total;
        let revision = self.state.queue.structure_revision;
        let autoplay = self.transport.autoplay.as_mut().expect("search is active");
        let cursor = autoplay.scan.take();
        if total == 0
            || (*autoplay.initial_revision.get_or_insert(revision) == revision
                && autoplay.attempted.len() == total)
        {
            return Ok(AutoplayStep::Exhausted);
        }
        let mut scan = cursor
            .filter(|scan| scan.structure_revision == revision)
            .unwrap_or_else(|| AutoplayScan {
                structure_revision: revision,
                next: if autoplay.attempted.is_empty() && self.preferences.live().shuffle {
                    use rand::RngExt;
                    rand::rng().random_range(0..total)
                } else {
                    self.state
                        .queue
                        .current_position
                        .map_or(0, |i| (i + 1) % total)
                },
                remaining: total,
                status,
                previous,
            });
        let count = Store::AUTOPLAY_SCAN_ROWS
            .min(scan.remaining)
            .min(total - scan.next);
        let end = scan.next + count;
        if let Some(id) = self
            .store
            .first_untried_queue_id(scan.next..end, &autoplay.attempted)?
        {
            return Ok(AutoplayStep::Play(id));
        }
        scan.remaining -= count;
        if scan.remaining == 0 {
            Ok(AutoplayStep::Exhausted)
        } else {
            scan.next = if end == total { 0 } else { end };
            Ok(AutoplayStep::Continue(scan))
        }
    }

    pub(super) fn autoplay_scan_ready(&self) -> bool {
        self.transport
            .autoplay
            .as_ref()
            .is_some_and(|search| search.scan.is_some())
            && !self.database_maintenance_active()
    }

    pub(super) fn navigation_status(&self) -> PlaybackStatus {
        self.transport
            .autoplay
            .as_ref()
            .and_then(|search| search.scan.as_ref())
            .map_or(self.state.playback.status, |scan| scan.status)
    }

    pub(super) fn set_repeat(&mut self, mode: RepeatMode) {
        if mode != RepeatMode::All && self.transport.autoplay.is_some() {
            self.transport.cancel_navigation();
        }
        self.preferences.set_repeat(mode);
    }

    pub(super) fn resume_autoplay_scan(&mut self) -> Result<()> {
        let scan = self
            .transport
            .autoplay
            .as_ref()
            .and_then(|search| search.scan.as_ref())
            .expect("scan is ready");
        self.continue_autoplay(scan.status, scan.previous)
    }

    pub(in crate::core) fn advance_with_status(
        &mut self,
        natural: bool,
        status: PlaybackStatus,
    ) -> Result<()> {
        let step = self.next_queue_step(natural, status)?;
        self.take_queue_step(step, status, PreviousSource::NeedsStop)
    }

    fn next_queue_step(&mut self, natural: bool, status: PlaybackStatus) -> Result<QueueStep> {
        if !natural {
            self.transport.autoplay = None;
        }
        if self.database_maintenance_active() {
            if natural {
                self.transport.pending_navigation = Some(status);
                return Ok(QueueStep::Stay);
            }
            bail!("Database maintenance is in progress; navigation was not executed");
        }
        self.ensure_queue_control_ready()?;
        if self.state.queue.total == 0 {
            if natural {
                self.transport.autoplay = None;
                return Ok(QueueStep::Stop);
            }
            return Ok(QueueStep::Stay);
        }
        let current = self.state.queue.current_id;
        if natural
            && status != PlaybackStatus::Stopped
            && self.preferences.live().repeat == RepeatMode::All
        {
            // Repeat One stops on its failed source; only Repeat All skips.
            self.transport.autoplay = Some(Autoplay::default());
            return Ok(QueueStep::Autoplay);
        }
        self.transport.autoplay = None;
        let next = if natural
            && self.preferences.live().repeat == RepeatMode::One
            && let Some(id) = current
        {
            Some(id)
        } else if self.preferences.live().shuffle {
            // Every Next is an independent draw over occurrences, including current.
            Some(
                self.random_queue_id(&mut rand::rng())?
                    .context("Queue positions are inconsistent")?,
            )
        } else {
            let index = self
                .state
                .queue
                .current_position
                .map_or(0, |index| index + 1);
            match self.store.queue_id_at(index)? {
                None if self.preferences.live().repeat == RepeatMode::All => {
                    Some(self.store.queue_id_at(0)?.context("Queue is empty")?)
                }
                id => id,
            }
        };
        Ok(match next {
            Some(id) => QueueStep::Play(id),
            None if natural => QueueStep::Stop,
            None => QueueStep::Stay,
        })
    }

    fn take_queue_step(
        &mut self,
        step: QueueStep,
        status: PlaybackStatus,
        previous: PreviousSource,
    ) -> Result<()> {
        match step {
            QueueStep::Stay => Ok(()),
            QueueStep::Stop => self.stop_for_replacement(previous),
            QueueStep::Play(id) => {
                self.start_occurrence(id, QueueHistory::Record, status, true, previous)
            }
            QueueStep::Autoplay => self.continue_autoplay(status, previous),
        }
    }

    fn continue_autoplay(
        &mut self,
        status: PlaybackStatus,
        previous: PreviousSource,
    ) -> Result<()> {
        if self.database_maintenance_active() {
            self.transport.pending_navigation = Some(status);
            return Ok(());
        }
        let step = self
            .scan_autoplay_batch(status, previous)
            .inspect_err(|_| self.transport.autoplay = None)?;
        let autoplay = self.transport.autoplay.as_mut().expect("search is active");
        match step {
            AutoplayStep::Continue(scan) => autoplay.scan = Some(scan),
            AutoplayStep::Play(id) => {
                let notice = autoplay.notice(false);
                autoplay.attempted.insert(id);
                self.start_occurrence(id, QueueHistory::Record, status, false, previous)
                    .inspect_err(|_| self.transport.autoplay = None)?;
                // Selection admission clears last_error. Restore the aggregate notice.
                if notice.is_some() {
                    self.state.system.last_error = notice;
                }
            }
            AutoplayStep::Exhausted => {
                let notice = autoplay.notice(true);
                self.transport.autoplay = None;
                self.stop_for_replacement(previous)?;
                self.state.system.last_error = notice;
            }
        }
        Ok(())
    }

    pub(in crate::core) fn previous(&mut self) -> Result<()> {
        let status = self.navigation_status();
        self.transport.autoplay = None;
        self.ensure_queue_control_ready()?;
        if self.preferences.live().shuffle {
            if let Some(index) = self.transport.history_cursor.checked_sub(
                if self.state.queue.current_id.is_some() {
                    2
                } else {
                    1
                },
            ) {
                return self.start_with_status(
                    self.transport.history[index],
                    QueueHistory::Restore(index + 1),
                    status,
                );
            }
            return Ok(());
        }
        let index = self.state.queue.current_position;
        if let Some(index) = index {
            if index > 0 {
                let id = self
                    .store
                    .queue_id_at(index - 1)?
                    .context("Queue entry not found")?;
                return self.start_with_status(id, QueueHistory::Record, status);
            }
            return Ok(());
        }
        if let Some(id) = self.store.queue_id_at(0)? {
            return self.start_with_status(id, QueueHistory::Record, status);
        }
        Ok(())
    }
    pub(in crate::core) fn seek(&mut self, seconds: f64) -> Result<()> {
        audio::validate_seek_position(seconds)?;
        if self.state.playback.status == PlaybackStatus::Stopped {
            bail!("Nothing is playing");
        }
        let end = self
            .transport
            .session
            .as_ref()
            .and_then(|playback| playback.loaded_track.cue.as_ref())
            .and_then(|cue| cue.end_seconds().map(|end| end - cue.start_seconds()));
        let seconds = end.map_or(seconds, |end| seconds.min(end));
        let revision = self.state.playback.seek_revision.wrapping_add(1);
        // This can reject a physically ended traversal even while its Ended
        // event is still queued here. Publish intent only after admission.
        self.engine.send(AudioCommand::Seek { seconds, revision })?;
        // A decoder failure caused by this admitted manual seek belongs to
        // this occurrence, not to the earlier natural navigation search.
        self.transport.autoplay = None;
        self.state.playback.position = seconds;
        self.state.playback.seek_revision = revision;
        self.transport.progress_seek_revision = revision;
        Ok(())
    }

    fn finish_playback_start(&mut self, activity: Option<(i64, i64)>) -> Result<()> {
        self.transport.write_deferred = true;
        let can_save = !self.database_maintenance_active();
        if let Some((track_id, played_at)) = activity {
            let can_project = can_save
                && !self.transport.history_pending
                && self.transport.pending_history_writes.is_empty();
            self.queue_history_time(track_id, played_at);
            let entry = match self
                .state
                .current_track()
                .filter(|track| track.id == track_id && !self.projections.current_track)
            {
                Some(track) => Ok(Some(history_entry(track, played_at))),
                None => self
                    .store
                    .track(track_id)
                    .map(|track| track.map(|track| history_entry(&track, played_at))),
            };
            let projected = match entry {
                Ok(Some(entry)) => {
                    let history = &mut self.state.library.history;
                    let index = history.iter().position(|row| row.track_id == track_id);
                    // A visible entry moving back can expose a row beyond a full page.
                    let projected = can_project
                        && (history.len() < MAX_QUERY_ROWS
                            || index.is_none()
                            || history.last().is_some_and(|last| {
                                (played_at, track_id) >= (last.played_at, last.track_id)
                            }));
                    insert_history_entry(history, index, entry);
                    self.publish();
                    projected
                }
                Ok(None) => false,
                Err(error) => {
                    self.transport.history_pending = true;
                    self.state.system.last_error = Some(format!(
                        "Reading playback history metadata failed: {error:#}"
                    ));
                    false
                }
            };
            if can_save {
                self.flush_pending_history(Some(track_id), projected);
            }
        }
        if can_save {
            self.flush_playback_statistics()?;
        }
        Ok(())
    }

    pub(super) fn forget_pending_history(&mut self, ids: &[i64]) -> bool {
        self.forget_history_where(|id| ids.contains(&id))
    }

    pub(super) fn forget_history_where(&mut self, removed: impl Fn(i64) -> bool) -> bool {
        self.transport
            .pending_history_writes
            .retain(|&(id, _)| !removed(id));
        self.clear_resolved_history_error();
        if self
            .state
            .library
            .history
            .iter()
            .any(|entry| removed(entry.track_id))
        {
            Arc::make_mut(&mut self.state.library.history).retain(|entry| !removed(entry.track_id));
            return true;
        }
        false
    }

    fn update_stopped_history_time(&mut self, id: i64, at: i64) {
        let history = &mut self.state.library.history;
        if let Some(index) = history
            .iter()
            .position(|row| row.track_id == id && row.played_at != at)
        {
            let history = Arc::make_mut(history);
            let mut entry = history.remove(index);
            entry.played_at = at;
            insert_ordered_history(history, entry);
        }
    }

    pub(super) fn queue_history_time(&mut self, id: i64, at: i64) {
        let pending = &mut self.transport.pending_history_writes;
        if let Some((last_id, played_at)) = pending.last_mut()
            && *last_id == id
        {
            *played_at = at;
            return;
        }
        pending.retain(|&(track, _)| track != id);
        if pending.len() == MAX_QUERY_ROWS {
            pending.remove(0);
        }
        pending.push((id, at));
    }

    fn flush_pending_history(&mut self, only_track: Option<i64>, projected: bool) {
        let mut i = 0;
        while i < self.transport.pending_history_writes.len() {
            let (id, played_at) = self.transport.pending_history_writes[i];
            if only_track.is_some_and(|track| track != id) {
                i += 1;
                continue;
            }
            match self.store.mark_played(id, played_at) {
                Ok(stats) => {
                    self.transport.pending_history_writes.remove(i);
                    if let Some(stats) = stats {
                        self.transport.history_pending |= stats.changed && !projected;
                        self.project_playback_stats(id, stats);
                    } else {
                        self.forget_pending_history(&[id]);
                        self.transport.history_pending = true;
                    }
                }
                Err(error) => {
                    self.report_activity_error(&error);
                    if matches!(
                        error
                            .downcast_ref::<rusqlite::Error>()
                            .and_then(rusqlite::Error::sqlite_error_code),
                        Some(
                            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                        )
                    ) {
                        break;
                    }
                    i += 1;
                }
            }
            if only_track.is_some() {
                break;
            }
        }
    }

    fn report_activity_error(&mut self, error: &anyhow::Error) {
        let message = format!("Saving recent playback failed: {error:#}");
        self.state.system.last_error = Some(message.clone());
        self.transport.activity_error = Some(message);
    }

    pub(super) fn has_pending_history_writes(&self) -> bool {
        !self.transport.pending_history_writes.is_empty()
    }

    pub(super) fn prune_removed_history(&mut self) -> Result<()> {
        let mut ids: Vec<_> = self
            .transport
            .pending_history_writes
            .iter()
            .map(|&(id, _)| id)
            .chain(
                self.state
                    .library
                    .history
                    .iter()
                    .map(|entry| entry.track_id),
            )
            .collect();
        if !ids.is_empty() {
            ids.sort_unstable();
            ids.dedup();
            let removed = self.store.absent_track_ids(&ids)?;
            self.transport.history_pending |= self.forget_pending_history(&removed);
        }
        Ok(())
    }

    pub(super) fn history_save_error_visible(&self) -> bool {
        !self.transport.pending_history_writes.is_empty()
            && self
                .transport
                .activity_error
                .as_ref()
                .is_some_and(|error| self.state.system.last_error.as_ref() == Some(error))
    }

    pub(in crate::core) fn replace_history(
        &mut self,
        mut history: Vec<rivu_protocol::model::HistoryEntry>,
    ) -> Result<()> {
        self.transport.history_pending = true;
        for &(id, played_at) in &self.transport.pending_history_writes {
            merge_history_time(&self.store, &mut history, id, played_at)?;
        }
        self.state.library.history = Arc::new(history);
        self.transport.history_pending = false;
        Ok(())
    }

    fn project_playback_stats(&mut self, track_id: i64, stats: crate::store::TrackStats) {
        self.update_track_stats(track_id, stats)
            .expect("Playback statistics projection only patches in-memory state");
    }

    fn refresh_playback_history(&mut self) {
        if self.transport.history_pending {
            if let Some(attempted) = &mut self.projections.request_attempts {
                attempted.history = true;
            }
            match self
                .store
                .history(MAX_QUERY_ROWS)
                .and_then(|rows| self.replace_history(rows))
            {
                Ok(()) => {}
                Err(error) => {
                    self.state.system.last_error = Some(format!(
                        "Refreshing playback history failed; previous history retained: {error:#}"
                    ));
                }
            }
        }
    }

    /// Replay only retained producer facts, never timed-out user commands.
    pub(in crate::core) fn flush_deferred_playback(&mut self) -> Result<()> {
        if self.database_maintenance_active() {
            return Ok(());
        }
        self.flush_pending_history(None, false);
        self.flush_playback_statistics()
    }

    fn flush_playback_statistics(&mut self) -> Result<()> {
        let threshold = self.preferences.settings().play_count_threshold_percent;
        let source_closed = self
            .transport
            .retired
            .as_ref()
            .is_some_and(|retired| retired.pending_close.is_none());
        let pending = std::mem::take(&mut self.transport.write_deferred)
            || self.transport.retired.is_some()
            || self
                .transport
                .session
                .as_ref()
                .is_some_and(|session| session.count_pending(threshold));
        let result = if pending {
            debug_assert!(self.transport.retired.is_none() || self.transport.session.is_none());
            let session = self
                .transport
                .retired
                .as_mut()
                .map(|retired| &mut retired.stats)
                .or(self.transport.session.as_mut());
            if let Some(session) = session {
                let track_id = session.loaded_track.id;
                // Independent writes both run before publication. A committed
                // count is already fenced even if activity or projection fails.
                let count = persist_session_count(&self.store, session, threshold);
                let bitrate = persist_session_bitrate(&self.store, session, false);
                let count = count.map(|stats| {
                    if let Some(stats) = stats {
                        self.project_playback_stats(track_id, stats);
                    }
                });
                if let Some((bitrate, exact)) = bitrate {
                    self.publish_playback_bitrate(track_id, bitrate, exact);
                }
                count
            } else {
                Ok(())
            }
        } else {
            Ok(())
        };
        if source_closed && result.is_ok() {
            self.transport.retired = None;
        }
        if result.is_err() {
            self.transport.pending_navigation = None;
        }
        let result = result.and_then(|()| {
            if let Some(status) = self.transport.pending_navigation.take()
                && !self.state.system.shutting_down
            {
                if self.transport.autoplay.is_some() {
                    if self.preferences.live().repeat == RepeatMode::All {
                        self.continue_autoplay(status, PreviousSource::NeedsStop)?;
                    } else {
                        self.stop()?;
                    }
                } else {
                    self.advance_with_status(true, status)?;
                }
            }
            Ok(())
        });
        // Publish view failures after navigation, whose successful Load clears
        // prior errors. Projection recovery never changes the producer outcome.
        self.refresh_playback_history();
        self.clear_resolved_history_error();
        result
    }

    fn clear_resolved_history_error(&mut self) {
        if self.transport.pending_history_writes.is_empty()
            && let Some(error) = self.transport.activity_error.take()
            && self.state.system.last_error.as_ref() == Some(&error)
        {
            self.state.system.last_error = None;
        }
    }

    pub(super) fn check_history_saved(&self) -> Result<()> {
        if !self.transport.pending_history_writes.is_empty() {
            anyhow::bail!(
                "{}",
                self.transport
                    .activity_error
                    .as_deref()
                    .unwrap_or("Recent playback could not be saved")
            );
        }
        Ok(())
    }
}

fn session_history_time(session: &PlaybackSession) -> Option<(i64, i64)> {
    if !session.started || session.history_removed {
        return None;
    }
    Some((session.loaded_track.id, session.last_heard_at?))
}

fn merge_history_time(
    store: &Store,
    history: &mut Vec<rivu_protocol::model::HistoryEntry>,
    track_id: i64,
    played_at: i64,
) -> Result<()> {
    let entry = if let Some(index) = history.iter().position(|entry| entry.track_id == track_id) {
        if history[index].played_at == played_at {
            return Ok(());
        }
        let mut entry = history.remove(index);
        entry.played_at = played_at;
        entry
    } else if let Some(track) = store.track(track_id)? {
        history_entry(&track, played_at)
    } else {
        return Ok(());
    };
    insert_ordered_history(history, entry);
    Ok(())
}

fn history_entry(track: &Track, played_at: i64) -> rivu_protocol::model::HistoryEntry {
    rivu_protocol::model::HistoryEntry {
        track_id: track.id,
        title: track.title.clone(),
        play_count: track.play_count,
        played_at,
        favorite: track.favorite,
    }
}

fn insert_history_entry(
    history: &mut Arc<Vec<rivu_protocol::model::HistoryEntry>>,
    index: Option<usize>,
    entry: rivu_protocol::model::HistoryEntry,
) {
    if let Some(index) = index {
        if history[index] == entry {
            return;
        }
        Arc::make_mut(history).remove(index);
    }
    insert_ordered_history(Arc::make_mut(history), entry);
}

fn insert_ordered_history(
    history: &mut Vec<rivu_protocol::model::HistoryEntry>,
    entry: rivu_protocol::model::HistoryEntry,
) {
    let key = (entry.played_at, entry.track_id);
    let index = history.partition_point(|existing| (existing.played_at, existing.track_id) > key);
    if index < MAX_QUERY_ROWS {
        if history.len() == MAX_QUERY_ROWS {
            history.pop();
        }
        history.insert(index, entry);
    }
}
