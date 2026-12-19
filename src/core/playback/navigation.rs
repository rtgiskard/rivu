use super::*;

/// Repeat All search after natural advancement. Occurrences, not tracks, are
/// excluded, so duplicates remain independent choices.
#[derive(Default)]
pub(super) struct Autoplay {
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

pub(in crate::core) enum QueueHistory {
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

impl PlaybackOwner {
    pub(in crate::core) fn reset_history(&mut self) {
        self.history.clear();
        self.history_cursor = 0;
    }

    pub(in crate::core) fn record_history(&mut self, id: u64) {
        const MAX_NAVIGATION_HISTORY: usize = 4096;
        self.history.truncate(self.history_cursor);
        self.history.push(id);
        if self.history.len() > MAX_NAVIGATION_HISTORY {
            self.history
                .drain(..self.history.len() - MAX_NAVIGATION_HISTORY);
        }
        self.history_cursor = self.history.len();
    }

    pub(in crate::core) fn select_occurrence(&mut self, id: u64, history: QueueHistory) {
        self.physically_closed_source = None;
        self.selection_pending = true;
        match history {
            QueueHistory::Record => self.record_history(id),
            QueueHistory::Preserve => {}
            QueueHistory::Restore(cursor) => self.history_cursor = cursor,
        }
    }

    pub(in crate::core) fn cancel_navigation(&mut self) {
        self.autoplay = None;
        self.pending_navigation = None;
    }

    pub(in crate::core) fn deferred_navigation_control(&mut self, command: &Command) -> bool {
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
            Command::Toggle if *status == PlaybackStatus::Playing => PlaybackStatus::Paused,
            Command::Resume | Command::Toggle => PlaybackStatus::Playing,
            _ => return false,
        };
        true
    }

    pub(in crate::core) fn replace_occurrences(&mut self) {
        self.selection_pending = false;
        self.physically_closed_source = None;
        self.reset_history();
    }
}

impl Core {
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

    pub(in crate::core) fn play_after_queue_replacement(&mut self, first: u64) -> Result<()> {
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
            self.load_playback_session(&track, track_metadata, status)?;
        }
        self.accept_loaded_occurrence(queue_id, position, track, status, history)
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

    pub(super) fn advance_after_end(&mut self) -> Result<()> {
        let status = self.state.playback.status;
        self.transport.autoplay = None;
        self.stop_playback()?;
        let step = self.next_queue_step(true, status)?;
        self.take_queue_step(step, status, PreviousSource::Stopped)
    }

    pub(super) fn resume_deferred_navigation(&mut self) -> Result<()> {
        let Some(status) = self.transport.pending_navigation.take() else {
            return Ok(());
        };
        if self.state.system.shutting_down {
            return Ok(());
        }
        if self.transport.autoplay.is_none() {
            return self.advance_with_status(true, status);
        }
        if self.preferences.live().repeat == RepeatMode::All {
            self.continue_autoplay(status, PreviousSource::NeedsStop)
        } else {
            self.stop()
        }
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

    pub(super) fn playback_failed(
        &mut self,
        generation: u64,
        kind: audio::AudioFailureKind,
        message: String,
    ) -> Result<()> {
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
                self.processing_bypass(true, &mut None)?;
            }
            self.state.system.last_error = Some(message);
        }
        Ok(())
    }

    pub(in crate::core) fn autoplay_scan_ready(&self) -> bool {
        self.transport
            .autoplay
            .as_ref()
            .is_some_and(|search| search.scan.is_some())
            && !self.database_maintenance_active()
    }

    pub(in crate::core) fn navigation_status(&self) -> PlaybackStatus {
        self.transport
            .pending_navigation
            .or_else(|| {
                self.transport
                    .autoplay
                    .as_ref()
                    .and_then(|search| search.scan.as_ref())
                    .map(|scan| scan.status)
            })
            .unwrap_or(self.state.playback.status)
    }

    pub(in crate::core) fn set_repeat(&mut self, mode: RepeatMode) {
        if mode != RepeatMode::All && self.transport.autoplay.is_some() {
            self.transport.cancel_navigation();
        }
        self.preferences.set_repeat(mode);
    }

    pub(in crate::core) fn resume_autoplay_scan(&mut self) -> Result<()> {
        let scan = self
            .transport
            .autoplay
            .as_ref()
            .and_then(|search| search.scan.as_ref())
            .expect("scan is ready");
        self.continue_autoplay(scan.status, scan.previous)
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
}
