use super::queue::QueueRefresh;
use super::*;
use anyhow::{bail, ensure};

pub(super) type Reply = Option<oneshot::Sender<CoreResponse>>;

#[derive(Debug)]
pub(super) enum CommandExecution {
    Complete(CommandOutput),
    /// The accepted task now owns the reply, including during shutdown.
    Deferred,
}

#[derive(Debug)]
pub(super) struct CommandError {
    pub(super) error: anyhow::Error,
    pub(super) library_owned: bool,
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.error, formatter)
    }
}

impl std::error::Error for CommandError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.error.source()
    }
}

impl Core {
    pub(in crate::core) fn mpris_seek(&mut self, queue_id: u64, offset: i64) -> Result<()> {
        // In-occurrence seeking uses only the playback owner. Only an over-end
        // target needs authoritative queue structure and database admission.
        if self.state.queue.current_id != Some(queue_id)
            || self.state.playback.status == PlaybackStatus::Stopped
        {
            return Ok(());
        }
        let target = (self.state.playback.position + offset as f64 / 1_000_000.0).max(0.0);
        if self
            .state
            .playback
            .duration
            .is_some_and(|duration| target > duration)
        {
            if self.transport.projection_stale {
                // An old tail is not a known tail. Apply Next's maintenance gate
                // before recovery can read or persist anything on Core.
                if self.database_maintenance_active() {
                    self.maintenance_control(&Command::Next)?;
                }
                self.ensure_queue_control_ready()?;
                if self.state.queue.current_id != Some(queue_id)
                    || self.state.playback.status == PlaybackStatus::Stopped
                {
                    return Ok(());
                }
            }
            // A known tail needs no queue access, including during maintenance.
            if self.preferences.live().shuffle
                || self.preferences.live().repeat == RepeatMode::All
                || self
                    .state
                    .queue
                    .current_position
                    .is_none_or(|index| index + 1 < self.state.queue.total)
            {
                self.command(Command::Next)?;
            }
            Ok(())
        } else {
            self.seek(target)
        }
    }

    pub(in crate::core) fn mpris_set_position(
        &mut self,
        queue_id: u64,
        position: i64,
    ) -> Result<()> {
        if self.state.queue.current_id != Some(queue_id)
            || self.state.playback.status == PlaybackStatus::Stopped
            || position < 0
        {
            return Ok(());
        }
        let seconds = position as f64 / 1_000_000.0;
        if self
            .state
            .playback
            .duration
            .is_some_and(|duration| seconds > duration)
        {
            return Ok(());
        }
        self.seek(seconds)
    }

    pub(in crate::core) fn command(
        &mut self,
        command: Command,
    ) -> std::result::Result<CommandExecution, CommandError> {
        self.command_with_reply(command, &mut None)
    }

    pub(super) fn command_with_reply(
        &mut self,
        command: Command,
        reply: &mut Reply,
    ) -> std::result::Result<CommandExecution, CommandError> {
        // Scan failures with an awaiting caller belong to that library surface;
        // fire-and-forget failures still reach the shared system error.
        let library_owned = matches!(
            &command,
            Command::Scan { .. } | Command::CheckOtherTracks { .. }
        );
        let result = (|| {
            if self.transport.deferred_navigation_control(&command) {
                return Ok(CommandExecution::Complete(CommandOutput::None));
            }
            if self.database_maintenance_active() {
                self.maintenance_control(&command)?;
            }
            self.apply_command(command, reply)
        })();
        result.map_err(|error| CommandError {
            error,
            library_owned,
        })
    }

    fn require_current_album(&self, revision: u64) -> Result<()> {
        ensure!(
            self.state.library.album_revision == revision,
            "Library changed. Reselect the album and try again."
        );
        Ok(())
    }

    fn apply_command(&mut self, command: Command, reply: &mut Reply) -> Result<CommandExecution> {
        self.source_tag_control(&command)?;
        match command {
            Command::LoadSourceTags { track_id, encoding } => {
                self.start_source_tags(track_id, encoding, None, reply)?;
                return Ok(CommandExecution::Deferred);
            }
            Command::SaveSourceTags {
                track_id,
                tags,
                expected,
            } => {
                self.start_source_tags(
                    track_id,
                    rivu_format::tags::TagEncoding::Declared,
                    Some((tags, *expected)),
                    reply,
                )?;
                return Ok(CommandExecution::Deferred);
            }
            Command::SyncTrackTags {
                track_id,
                mut tags,
                expected,
            } => {
                let warning = self.sync_track_tags(track_id, &tags, &expected)?;
                // Match the store's normalization without a fallible post-commit read.
                if tags.release_date.as_deref() == Some("") {
                    tags.release_date = None;
                }
                return Ok(CommandExecution::Complete(CommandOutput::SourceTags(
                    SourceTagOutput {
                        tags: Some(tags),
                        file_saved: false,
                        refresh_error: warning,
                    },
                )));
            }
            Command::RetrySourceTagSync { track_id, tags } => {
                let (tags, warning) = self.commit_saved_tags(track_id, Some(&tags))?;
                return Ok(CommandExecution::Complete(CommandOutput::SourceTags(
                    SourceTagOutput {
                        tags: Some(tags),
                        file_saved: false,
                        refresh_error: warning,
                    },
                )));
            }
            Command::TransferCollection {
                source,
                destination,
            } => {
                if matches!(destination, CollectionDestination::Queue { .. }) {
                    self.ensure_queue_control_ready()?;
                }
                use rivu_protocol::model::CollectionDestination;
                match &source {
                    CollectionSource::Album { revision, .. } => {
                        self.require_current_album(*revision)?;
                    }
                    CollectionSource::Playlist {
                        playlist_id,
                        revision,
                    } => {
                        self.check_playlist_entry_revision(*playlist_id, *revision)?;
                    }
                }
                match destination {
                    CollectionDestination::Playlist {
                        playlist_id,
                        revision,
                        ..
                    } => {
                        self.check_playlist_entry_revision(playlist_id, revision)?;
                    }
                    CollectionDestination::Queue {
                        insertion: Some(insertion),
                    } => {
                        self.check_queue_insertion(
                            usize::try_from(insertion.index)?,
                            insertion.revision,
                        )?;
                    }
                    _ => {}
                }
                let count = self.store.transfer_collection(&source, destination)?;
                if count == 0 {
                    return Ok(CommandExecution::Complete(CommandOutput::None));
                }
                match destination {
                    CollectionDestination::Queue { .. } => {
                        self.queue_mutation_committed(QueueRefresh::Projection)?;
                    }
                    CollectionDestination::Playlist { playlist_id, .. } => {
                        self.invalidate_playlist_members(&[playlist_id]);
                    }
                }
            }
            Command::PlayAlbum { key } => self.play_album(&key)?,
            Command::Scan { paths, force } => {
                return self
                    .scan(paths, force)
                    .map(|id| CommandExecution::Complete(CommandOutput::Scan(id)));
            }
            Command::CheckOtherTracks { force } => {
                return self
                    .start_other_tracks_check(force)
                    .map(|id| CommandExecution::Complete(CommandOutput::Scan(id)));
            }
            Command::QueueExternalPaths {
                paths,
                index,
                expected_revision,
            } => {
                return self
                    .start_external_admission(paths, index, expected_revision)
                    .map(|id| CommandExecution::Complete(CommandOutput::Scan(id)));
            }
            Command::CancelScan { id } => self.cancel_scan(id)?,
            Command::RelocateTrack {
                source_id,
                target_id,
            } => {
                return self
                    .relocate_track(source_id, target_id)
                    .map(|id| CommandExecution::Complete(CommandOutput::Relocation(id)));
            }
            Command::CancelRelocation { id } => self.cancel_relocation(id)?,
            Command::KeepTrackIndependent { track_id } => self.keep_track_independent(track_id)?,
            Command::ProcessingBypass { bypassed } => {
                return self.processing_bypass(bypassed, reply);
            }
            Command::ToggleProcessing { target } => return self.toggle_processing(target, reply),
            Command::EqualizerEdit {
                expected_revision,
                edit,
            } => self.equalizer_edit(expected_revision, edit)?,
            Command::DenoiseEdit { patch } => self.denoise_edit(*patch)?,
            Command::NeuralEdit { patch } => self.neural_edit(*patch)?,
            Command::NeuralActivate { activation } => {
                self.queue_neural_activation(*activation, reply)?;
                return Ok(CommandExecution::Deferred);
            }
            Command::ProcessingGraphEdit {
                expected_revision,
                edit,
            } => self.processing_graph_edit(expected_revision, *edit)?,
            Command::ProcessingGraphRun {
                track_id,
                target,
                mode,
            } => {
                return self
                    .processing_graph_run(track_id, target, mode)
                    .map(|id| CommandExecution::Complete(CommandOutput::Processing(id)));
            }
            Command::ProcessingGraphAudition { id, node } => {
                return self.processing_graph_audition(id, node).map(|id| {
                    CommandExecution::Complete(
                        id.map_or(CommandOutput::None, CommandOutput::Processing),
                    )
                });
            }
            Command::AudioExport { request } => {
                return self
                    .audio_export(request)
                    .map(|id| CommandExecution::Complete(CommandOutput::Processing(id)));
            }
            Command::ProbeAudioExportFormats => self.probe_audio_export_formats(),
            Command::RefreshAudioDevices => self.refresh_audio_devices(),
            Command::StartProcessing {
                track_id,
                operation,
                profile,
            } => {
                return self
                    .start_processing(track_id, operation, profile)
                    .map(|id| CommandExecution::Complete(CommandOutput::Processing(id)));
            }
            Command::CancelProcessing { id } => self.cancel_processing(id)?,
            Command::AuditionProcessing {
                id,
                mode,
                vocal_gain_db,
                accompaniment_gain_db,
            } => {
                return self
                    .audition_processing(id, mode, vocal_gain_db, accompaniment_gain_db)
                    .map(|id| {
                        CommandExecution::Complete(
                            id.map_or(CommandOutput::None, CommandOutput::Processing),
                        )
                    });
            }
            Command::Play { track_id } => {
                let queue_id = self.find_or_enqueue_track(track_id)?;
                self.start(queue_id, QueueHistory::Record)?;
            }
            Command::PlayQueue { queue_id } => self.start(queue_id, QueueHistory::Record)?,
            Command::PlayPlaylist { playlist_id } => self.play_playlist(playlist_id)?,
            Command::Resume => self.resume()?,
            Command::Pause => self.pause()?,
            Command::Toggle => {
                return self.apply_command(
                    if self.state.playback.status == PlaybackStatus::Playing {
                        Command::Pause
                    } else {
                        Command::Resume
                    },
                    reply,
                );
            }
            Command::Stop => self.stop()?,
            // Resolve status on the owner after earlier queued commands have run.
            Command::Next => self.advance_with_status(false, self.navigation_status())?,
            Command::Previous => self.previous()?,
            Command::Seek { seconds } => self.seek(seconds)?,
            Command::SeekRelative { queue_id, delta } => {
                ensure!(delta.is_finite(), "Seek delta must be finite");
                if self.state.queue.current_id == Some(queue_id)
                    && self.state.playback.status != PlaybackStatus::Stopped
                {
                    self.seek((self.state.playback.position + delta).max(0.0))?;
                }
                return Ok(CommandExecution::Complete(CommandOutput::None));
            }
            Command::Volume { value } => {
                if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                    bail!("Volume must be between 0 and 1");
                }
                self.engine.send(AudioCommand::Volume(value))?;
                self.preferences.set_volume(value);
            }
            Command::AdjustVolume { delta } => {
                ensure!(delta.is_finite(), "Volume delta must be finite");
                return self.apply_command(
                    Command::Volume {
                        value: (self.preferences.live().volume + delta).clamp(0.0, 1.0),
                    },
                    reply,
                );
            }
            Command::Speed { value } => {
                let speed = audio::PlaybackSpeed::new(value).with_context(|| {
                    format!(
                        "Speed must be between {} and {}",
                        audio::PlaybackSpeed::MIN,
                        audio::PlaybackSpeed::MAX
                    )
                })?;
                self.engine.send(AudioCommand::Speed(speed))?;
                self.preferences.set_speed(value);
            }
            Command::AdjustSpeed { delta } => {
                ensure!(delta.is_finite(), "Speed delta must be finite");
                let value =
                    rivu_format::playback_speed::adjust(self.preferences.live().speed, delta);
                return self.apply_command(Command::Speed { value }, reply);
            }
            Command::Enqueue { track_ids } => self.enqueue(&track_ids)?,
            Command::EnqueueSources {
                other_tracks,
                directories,
                track_ids,
            } => {
                self.ensure_queue_control_ready()?;
                let roots =
                    other_tracks.then_some(self.preferences.settings().library_roots.as_slice());
                if self
                    .store
                    .enqueue_sources(&directories, &track_ids, roots)?
                {
                    self.queue_mutation_committed(QueueRefresh::Projection)?;
                }
            }
            Command::InsertQueue {
                track_ids,
                index,
                expected_revision,
            } => {
                self.ensure_queue_control_ready()?;
                self.check_queue_insertion(index, expected_revision)?;
                if self.store.insert_queue_tracks(&track_ids, index)? != 0 {
                    self.queue_mutation_committed(QueueRefresh::Projection)?;
                }
            }
            Command::InsertQueueSources {
                other_tracks,
                directories,
                track_ids,
                index,
                expected_revision,
            } => {
                self.ensure_queue_control_ready()?;
                self.check_queue_insertion(index, expected_revision)?;
                let count = self.store.insert_queue_sources(
                    &directories,
                    &track_ids,
                    other_tracks.then_some(self.preferences.settings().library_roots.as_slice()),
                    index,
                )?;
                if count != 0 {
                    self.queue_mutation_committed(QueueRefresh::Projection)?;
                }
            }
            Command::RemoveQueue { queue_id } => self.remove_queue_entries(&[queue_id])?,
            Command::RemoveQueueEntries { queue_ids } => self.remove_queue_entries(&queue_ids)?,
            Command::MoveQueue {
                queue_id,
                index,
                expected_revision,
            } => {
                self.move_queue_entries(&[queue_id], index, expected_revision)?;
            }
            Command::MoveQueueEntries {
                queue_ids,
                index,
                expected_revision,
            } => {
                self.move_queue_entries(&queue_ids, index, expected_revision)?;
            }
            Command::ClearQueue => self.clear_queue()?,
            Command::RandomizeQueue => self.randomize_queue(&mut rand::rng())?,
            Command::DeduplicateQueue => self.deduplicate_queue()?,
            Command::Shuffle { enabled } => self.set_shuffle(enabled),
            Command::Repeat { mode } => self.set_repeat(mode),
            Command::CycleRepeat => self.set_repeat(match self.preferences.live().repeat {
                RepeatMode::Off => RepeatMode::One,
                RepeatMode::One => RepeatMode::All,
                RepeatMode::All => RepeatMode::Off,
            }),
            Command::ToggleShuffle => self.set_shuffle(!self.preferences.live().shuffle),
            Command::CreatePlaylist { name } => self.create_playlist(name)?,
            Command::CreatePlaylistWithTracks { name, track_ids } => {
                self.create_playlist_with_tracks(name, track_ids)?;
            }
            Command::CreatePlaylistFromAlbum {
                key,
                revision,
                name,
            } => {
                self.require_current_album(revision)?;
                let id = self.store.create_playlist_from_album(&name, &key)?;
                self.playlist_created(id, true)?;
            }
            Command::CreatePlaylistFromQueue { name } => {
                let (id, has_members) = self.store.create_playlist_from_queue(&name)?;
                self.playlist_created(id, has_members)?;
            }
            Command::RenamePlaylist { playlist_id, name } => {
                self.rename_playlist(playlist_id, name)?;
            }
            Command::DeduplicatePlaylist {
                playlist_id,
                expected_revision,
            } => {
                self.check_playlist_entry_revision(playlist_id, expected_revision)?;
                if self.store.deduplicate_playlist(playlist_id)? {
                    self.invalidate_playlist_members(&[playlist_id]);
                }
            }
            Command::DeletePlaylist { playlist_id } => self.delete_playlist(playlist_id)?,
            Command::MovePlaylist {
                playlist_id,
                before_playlist_id,
                after,
                expected_revision,
            } => {
                self.move_playlist(playlist_id, before_playlist_id, after, expected_revision)?;
            }
            Command::AddPlaylist {
                playlist_id,
                track_ids,
            } => self.add_playlist(playlist_id, track_ids)?,
            Command::AddPlaylistSources {
                other_tracks,
                playlist_id,
                directories,
                track_ids,
            } => {
                if self.store.add_playlist_sources(
                    playlist_id,
                    &directories,
                    &track_ids,
                    other_tracks.then_some(self.preferences.settings().library_roots.as_slice()),
                )? {
                    self.invalidate_playlist_members(&[playlist_id]);
                }
            }
            Command::InsertPlaylist {
                playlist_id,
                track_ids,
                index,
                expected_revision,
            } => {
                self.check_playlist_entry_revision(playlist_id, expected_revision)?;
                if self
                    .store
                    .insert_playlist_tracks(playlist_id, &track_ids, index)?
                {
                    self.invalidate_playlist_members(&[playlist_id]);
                }
            }
            Command::InsertPlaylistSources {
                other_tracks,
                playlist_id,
                directories,
                track_ids,
                index,
                expected_revision,
            } => {
                self.check_playlist_entry_revision(playlist_id, expected_revision)?;
                if self.store.insert_playlist_sources(
                    playlist_id,
                    &directories,
                    &track_ids,
                    other_tracks.then_some(self.preferences.settings().library_roots.as_slice()),
                    index,
                )? {
                    self.invalidate_playlist_members(&[playlist_id]);
                }
            }
            Command::RemovePlaylistEntry { entry_id } => self.remove_playlist_entry(entry_id)?,
            Command::RemovePlaylistEntries {
                playlist_id,
                entry_ids,
                expected_revision,
            } => {
                self.remove_playlist_entries(playlist_id, &entry_ids, expected_revision)?;
            }
            Command::MovePlaylistEntries {
                playlist_id,
                entry_ids,
                before_entry_id,
                after,
                expected_revision,
            } => {
                self.move_playlist_entries(
                    playlist_id,
                    &entry_ids,
                    before_entry_id,
                    after,
                    expected_revision,
                )?;
            }
            Command::ImportPlaylist { path, name } => {
                let name = name.unwrap_or_else(|| {
                    path.file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                });
                Store::validate_playlist_name(&name)?;
                return self
                    .import_playlist(path, name)
                    .map(|id| CommandExecution::Complete(CommandOutput::Scan(id)));
            }
            Command::ExportPlaylist { playlist_id, path } => {
                self.export_playlist(playlist_id, path, reply)?;
                return Ok(CommandExecution::Deferred);
            }
            Command::EditTrack {
                track_id,
                title,
                artist,
                album,
                decoder_hint,
                release_date,
            } => self.edit_track(track_id, title, artist, album, decoder_hint, release_date)?,
            Command::SetReplayGain { track_id, value } => self.set_replaygain(track_id, value)?,
            Command::RemoveTracks { track_ids } => self.remove_tracks(track_ids)?,
            Command::RemoveHistory { track_ids } => self.remove_history(track_ids)?,
            Command::SetPlayCount {
                track_id,
                play_count,
            } => {
                self.set_play_count(track_id, play_count)?;
            }
            Command::SetFavorite {
                track_ids,
                favorite,
            } => self.set_favorite(&track_ids, favorite)?,
            Command::SetAlbumFavorite {
                key,
                revision,
                favorite,
            } => {
                self.require_current_album(revision)?;
                let track_ids = self.store.album_track_ids(&key)?;
                ensure!(!track_ids.is_empty(), "Album is empty");
                self.set_favorite(&track_ids, favorite)?;
            }
            Command::ToggleFavorite { track_ids } => self.toggle_favorite(&track_ids)?,
            Command::RemoveMissingTracks => self.remove_missing_tracks()?,
            Command::Device { name } => {
                let request = self.output_settings_request.wrapping_add(1);
                self.engine.send(AudioCommand::OutputSettings {
                    request,
                    device: name.clone(),
                    auto_mix: self.preferences.settings().pipewire_auto_mix,
                })?;
                self.output_settings_request = request;
                self.preferences.select_device(name);
            }
            Command::DismissError => {
                self.state.system.last_error = None;
                return Ok(CommandExecution::Complete(CommandOutput::None));
            }
            Command::DismissScanResult => {
                if !self.state.system.scanning {
                    self.state.system.scan_owner = None;
                    self.state.system.scan_progress = None;
                    self.state.system.scan_task_id = None;
                    self.state.system.scan_message.clear();
                }
                return Ok(CommandExecution::Complete(CommandOutput::None));
            }
            Command::MutateConfig { change } => self.mutate_config(change)?,
            Command::SeekQueue { queue_id, seconds } => {
                audio::validate_seek_position(seconds)?;
                if self.state.queue.current_id == Some(queue_id)
                    && self.state.playback.status != PlaybackStatus::Stopped
                {
                    self.seek(seconds)?;
                }
                return Ok(CommandExecution::Complete(CommandOutput::None));
            }
            Command::OptimizeDatabase => {
                self.optimize_database(reply)?;
                return Ok(CommandExecution::Deferred);
            }
        }
        Ok(CommandExecution::Complete(CommandOutput::None))
    }
}
