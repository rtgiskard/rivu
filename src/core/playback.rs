use super::*;
use anyhow::bail;

mod history;
mod navigation;
mod persistence;
mod session;

pub(super) use navigation::QueueHistory;
pub(super) use session::{PlaybackSession, RetiredPlayback};

/// One owner for occurrence intent, navigation and the physical listening source.
/// QueueState remains the constant-size publication; no queue is retained here.
#[derive(Default)]
pub(super) struct PlaybackOwner {
    // Current decoder generation and the logical session spanning source replacements.
    pub(super) generation: u64,
    // Audio seek identity is independent of the published clock correction revision.
    pub(super) progress_seek_revision: u64,
    pub(super) session: Option<PlaybackSession>,
    pub(super) retired: Option<RetiredPlayback>,
    pub(super) processing_resume_generation: Option<u64>,
    pub(super) output_prior_underruns: u64,
    pub(super) output_prior_missing_seconds: f64,
    live_source: Option<u64>,
    physically_closed_source: Option<u64>,

    // Navigation history tracks queue occurrences, independently of recent plays.
    pub(super) pending_navigation: Option<PlaybackStatus>,
    pub(super) projection_stale: bool,
    pub(super) selection_pending: bool,
    pub(super) history: Vec<u64>,
    pub(super) history_cursor: usize,
    autoplay: Option<navigation::Autoplay>,

    // Pending writes and a stale history projection recover independently.
    pub(super) write_deferred: bool,
    pub(super) history_pending: bool,
    history_writes: history::HistoryWrites,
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
}

pub(super) struct SourceReplacement {
    pub(super) generation: u64,
    pub(super) heard: f64,
    pub(super) position: f64,
    pub(super) status: PlaybackStatus,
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
                    *autoplay = Default::default();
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
                self.advance_after_end()?;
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
                self.playback_failed(generation, kind, message)?;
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
        self.retire_session(generation, snapshot, pending_close);
        if stopped.is_err() || bookkeeping.is_err() {
            self.transport.pending_navigation = None;
        }
        // Retain the same bounded producer owner on ordinary stop failures as
        // during maintenance. Neither a projection error nor an activity write
        // may skip an independently eligible count or discard confirmed facts.
        let statistics = self.flush_deferred_playback();
        stopped.and(bookkeeping).and(statistics)
    }

    fn wait_for_playback_stop(&mut self) -> (Result<audio::AudioSnapshot>, Result<()>) {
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
        }));
        self.engine.restore_events(stop.into_events());
        (snapshot, bookkeeping)
    }

    pub(in crate::core) fn stop_playback(&mut self) -> Result<()> {
        self.cancel_pending_processing_resume("Audition resume cancelled because playback stopped");
        let (snapshot, bookkeeping) = self.wait_for_playback_stop();
        self.finish_playback(snapshot.map(Some), bookkeeping)
    }

    pub(in crate::core) fn prepare_source_replacement(&mut self) -> Result<SourceReplacement> {
        let generation = self.transport.generation;
        let (snapshot, bookkeeping) = self.wait_for_playback_stop();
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
}
