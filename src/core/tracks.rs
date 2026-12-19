use super::*;
use std::collections::HashMap;

impl Core {
    pub(in crate::core) fn track(&self, id: i64) -> Result<Track> {
        self.store.track(id)?.context("Track not found")
    }

    pub(in crate::core) fn refresh_affected_queue_tracks(
        &mut self,
        track_ids: &[i64],
    ) -> Result<()> {
        if let Some(current) = self.state.current_track.as_ref()
            && track_ids.contains(&current.id)
        {
            self.refresh_current_track()?;
        }
        Ok(())
    }

    pub(in crate::core) fn refresh_current_track(&mut self) -> Result<()> {
        if let Some(attempted) = &mut self.projections.request_attempts {
            attempted.current_track = true;
        }
        self.projections.current_track = true;
        let track = self
            .state
            .queue
            .current_id
            .map(|id| self.store.queue_track_id(id))
            .transpose()?
            .map(|id| self.store.track(id))
            .transpose()?
            .flatten();
        self.replace_current_track(track)?;
        self.projections.current_track = false;
        Ok(())
    }

    /// Both targeted edits and scan/CUE refreshes pass through this boundary.
    /// Queue admission precedes replacing the cache: a committed producer that
    /// cannot synchronize audio reports a refresh error and retains the old
    /// snapshot, so a later refresh still observes the outstanding difference.
    pub(in crate::core) fn replace_current_track(
        &mut self,
        mut track: Option<Track>,
    ) -> Result<()> {
        if self.preferences.settings().processing_bypassed
            && let Some(id) = self.processing.audition_id()
            && let Some(result) = self
                .processing
                .results()
                .iter()
                .find(|result| result.id == id)
            && track.as_ref().is_none_or(|track| {
                track.id != result.track.id
                    || track.path != result.track.path
                    || track.cue != result.track.cue
                    || track.decoder_hint != result.track.decoder_hint
                    || track.fingerprint != result.track.fingerprint
            })
        {
            self.clear_processing_audition("Audition resume cancelled: source identity changed");
        }
        if let Some(track) = track.as_mut()
            && let Some(playback) = self
                .transport
                .session
                .as_ref()
                .filter(|p| p.loaded_track.id == track.id)
        {
            // A rescan can change the CUE FILE, range, and duration without loading
            // a new decoder. Publish the source actually owned by this session;
            // the next explicit start reads the new library facts.
            if track.path != playback.loaded_track.path
                || track.cue != playback.loaded_track.cue
                || track.fingerprint != playback.loaded_track.fingerprint
            {
                let source = self
                    .state
                    .current_track
                    .as_deref()
                    .filter(|current| current.id == track.id)
                    .unwrap_or(&playback.loaded_track);
                track.codec.clone_from(&source.codec);
                track.channels = source.channels;
                track.sample_rate = source.sample_rate;
                track.bits_per_sample = source.bits_per_sample;
                track.bitrate_bps = source.bitrate_bps;
                track.bitrate_exact = source.bitrate_exact;
                track.path.clone_from(&playback.loaded_track.path);
                track.cue.clone_from(&playback.loaded_track.cue);
                track
                    .fingerprint
                    .clone_from(&playback.loaded_track.fingerprint);
            }
            // Keep the loaded catalog duration distinct from the decoder's estimate.
            // After stop, only a change to the catalog facts should replace that estimate.
            track.duration = playback.loaded_track.duration;
        } else if self.transport.session.is_none() {
            let unchanged = matches!(
                (&self.state.current_track, &track),
                (Some(current), Some(next))
                    if current.id == next.id
                        && current.path == next.path
                        && current.cue == next.cue
                        && current.fingerprint == next.fingerprint
                        && current.duration == next.duration
            );
            if !unchanged {
                self.state.playback.duration = track.as_ref().and_then(|track| track.duration);
            }
        }
        if track.as_ref() == self.state.current_track.as_deref() {
            return Ok(());
        }
        if let Some(track) = track.as_ref()
            && self
                .transport
                .session
                .as_ref()
                .is_some_and(|playback| playback.loaded_track.id == track.id)
            && self.state.current_track.as_ref().is_none_or(|current| {
                current.title != track.title
                    || current.artist != track.artist
                    || current.album != track.album
                    || current.replaygain_track_gain != track.replaygain_track_gain
            })
        {
            self.engine.send(AudioCommand::Metadata {
                generation: self.transport.generation,
                metadata: Self::playback_metadata(track),
            })?;
        }
        self.state.current_track = track.map(Arc::new);
        Ok(())
    }

    pub(in crate::core) fn keep_track_independent(&mut self, track_id: i64) -> Result<()> {
        if self.store.keep_independent(track_id)? {
            self.state.library.duplicate_members_revision = self
                .state
                .library
                .duplicate_members_revision
                .wrapping_add(1);
        }
        Ok(())
    }

    pub(in crate::core) fn edit_track(
        &mut self,
        track_id: i64,
        title: Option<String>,
        artist: Option<String>,
        album: Option<String>,
        decoder_hint: Option<DecoderHint>,
        release_date: Option<String>,
    ) -> Result<()> {
        if let Some(current) = self.state.current_track.as_ref()
            && current.id == track_id
            && self
                .transport
                .session
                .as_ref()
                .is_some_and(|playback| playback.loaded_track.id == track_id)
            && (title.is_some()
                || artist.is_some()
                || album.is_some()
                || decoder_hint.is_some()
                || release_date.is_some())
        {
            // A failed projection refresh can leave current_track behind the store.
            let stored = self.track(track_id)?;
            let next_title = title.as_deref().unwrap_or(&stored.title);
            let next_artist = artist.as_deref().unwrap_or(&stored.artist);
            let next_album = album.as_deref().unwrap_or(&stored.album);
            let library_changed = next_title != stored.title
                || next_artist != stored.artist
                || next_album != stored.album
                || decoder_hint.is_some_and(|hint| hint != stored.decoder_hint)
                || release_date.as_deref().is_some_and(|date| {
                    Some(date).filter(|date| !date.is_empty())
                        != stored
                            .release_date
                            .as_deref()
                            .filter(|date| !date.is_empty())
                });
            let metadata_changed = next_title != current.title
                || next_artist != current.artist
                || next_album != current.album;
            if library_changed && metadata_changed {
                // Core is the sole producer; the worker can only free capacity.
                self.engine.ensure_command_capacity(1)?;
            }
        }
        let impact = self.store.edit_track(
            track_id,
            title.as_deref(),
            artist.as_deref(),
            album.as_deref(),
            decoder_hint,
            release_date.as_deref(),
        )?;
        self.finish_track_edit(track_id, impact, false)
    }

    pub(in crate::core) fn set_replaygain(
        &mut self,
        track_id: i64,
        value: Option<f64>,
    ) -> Result<()> {
        if let Some(value) = value {
            anyhow::ensure!(value.is_finite(), "ReplayGain values must be finite");
        }
        if self
            .transport
            .session
            .as_ref()
            .is_some_and(|playback| playback.loaded_track.id == track_id)
        {
            let stored = self.track(track_id)?;
            if stored.replaygain_track_gain != value {
                // Reject a busy live update before committing the database edit.
                self.engine.ensure_command_capacity(1)?;
            }
        }
        let impact = self.store.set_replaygain(track_id, value)?;
        self.finish_track_edit(track_id, impact, false)
    }

    pub(in crate::core) fn finish_track_edit(
        &mut self,
        track_id: i64,
        impact: crate::store::TrackEditImpact,
        refresh_pending_current_track: bool,
    ) -> Result<()> {
        let impacts = crate::store::CatalogChanges {
            changed: impact.changed,
            library: impact.library,
            counts: impact.counts,
            queue_row_values: impact.queue,
            queue_filter: impact.queue,
            albums: impact.albums,
            duplicate_members: impact.member_facts,
            history: impact.history,
            ..Default::default()
        };
        self.accept_catalog_facts(impacts, Some(&[track_id]), impact.playlists.as_deref());
        if impact.library || refresh_pending_current_track {
            let current = if refresh_pending_current_track {
                self.refresh_current_track()
            } else {
                self.refresh_affected_queue_tracks(&[track_id])
            };
            let catalog = self.refresh_catalog_projections();
            let errors: Vec<_> = [current, catalog]
                .into_iter()
                .filter_map(Result::err)
                .collect();
            if !errors.is_empty() {
                return Err(projections::ProjectionSyncError(errors).into());
            }
        }
        Ok(())
    }

    pub(in crate::core) fn remove_tracks(&mut self, mut track_ids: Vec<i64>) -> Result<()> {
        track_ids.sort_unstable();
        track_ids.dedup();
        if track_ids.is_empty() {
            return Ok(());
        }
        if self
            .transport
            .retired
            .as_ref()
            .is_some_and(|retired| track_ids.contains(&retired.stats.loaded_track.id))
        {
            self.flush_deferred_playback()?;
        }
        let removal = self.store.prepare_track_removal(&track_ids)?;
        if self
            .state
            .current_track()
            .is_some_and(|track| track_ids.contains(&track.id))
        {
            self.stop()?;
        }
        // Keep the selection on failure; only a committed cascade clears it.
        let impact = self.store.remove_prepared_tracks(removal)?;
        self.finish_track_removal(impact, Some(&track_ids))
    }

    pub(in crate::core) fn remove_history(&mut self, mut track_ids: Vec<i64>) -> Result<()> {
        track_ids.sort_unstable();
        track_ids.dedup();
        if track_ids.is_empty() {
            return Ok(());
        }
        let changed = self.store.remove_history(&track_ids)?;
        // Commit before suppressing producer writes: failed removals preserve history.
        // The flag belongs to the session, including delayed Started/stop snapshots.
        for playback in self.transport.session.iter_mut().chain(
            self.transport
                .retired
                .iter_mut()
                .map(|retired| &mut retired.stats),
        ) {
            if track_ids.binary_search(&playback.loaded_track.id).is_ok() {
                playback.history_removed = true;
            }
        }
        let removed = self.forget_pending_history(&track_ids);
        if changed || removed {
            self.state
                .library
                .change_metadata(Some(&track_ids), Some(&[]));
            if let Some(current) = self.state.current_track.as_mut()
                && track_ids.binary_search(&current.id).is_ok()
            {
                Arc::make_mut(current).last_played = None;
            }
            self.transport.history_pending = true;
        }
        if self.transport.history_pending {
            if let Some(attempted) = &mut self.projections.request_attempts {
                attempted.history = true;
            }
            let history = self.store.history(MAX_QUERY_ROWS).context(
                "History removal committed, but refreshing history failed; previous history retained",
            )?;
            self.replace_history(history)?;
        }
        Ok(())
    }

    pub(in crate::core) fn set_favorite(
        &mut self,
        track_ids: &[i64],
        favorite: bool,
    ) -> Result<()> {
        let impact = self.store.set_favorite(track_ids, favorite)?;
        self.apply_favorite_impact(impact, track_ids, Some(favorite))
    }

    pub(in crate::core) fn toggle_favorite(&mut self, track_ids: &[i64]) -> Result<()> {
        let impact = self.store.toggle_favorite(track_ids)?;
        self.apply_favorite_impact(impact, track_ids, None)
    }

    fn apply_favorite_impact(
        &mut self,
        impact: crate::store::FavoriteImpact,
        track_ids: &[i64],
        favorite: Option<bool>,
    ) -> Result<()> {
        if impact.queue {
            self.advance_queue_revision();
        }
        if impact.changed {
            self.state.library.count_revision = self.state.library.count_revision.wrapping_add(1);
            self.state
                .library
                .change_metadata(impact.tracks.as_deref(), impact.playlists.as_deref());
            self.update_history_favorites(track_ids, favorite);
            self.refresh_affected_queue_tracks(track_ids)
                .context("Favorite edit committed, but refreshing views failed; some projections may be stale")?;
        }
        Ok(())
    }

    fn update_history_favorites(&mut self, track_ids: &[i64], favorite: Option<bool>) {
        // History is bounded; index it rather than copying a potentially large
        // selection or repeatedly scanning that selection for every history row.
        let mut positions: HashMap<_, _> = self
            .state
            .library
            .history
            .iter()
            .enumerate()
            .filter(|(_, entry)| favorite != Some(entry.favorite))
            .map(|(index, entry)| (entry.track_id, index))
            .collect();
        if positions.is_empty() {
            return;
        }
        for track_id in track_ids {
            // Removing a hit also makes duplicate toggle IDs idempotent.
            if let Some(index) = positions.remove(track_id) {
                let entry = &mut Arc::make_mut(&mut self.state.library.history)[index];
                entry.favorite = favorite.unwrap_or(!entry.favorite);
                if positions.is_empty() {
                    break;
                }
            }
        }
    }

    pub(in crate::core) fn remove_missing_tracks(&mut self) -> Result<()> {
        if self.transport.retired.is_some() {
            self.flush_deferred_playback()?;
        }
        // A failed scan refresh can leave the selected track stale or absent.
        // The live session identifies the source; Store owns its missing status.
        let track_id = self
            .transport
            .session
            .as_ref()
            .map(|session| session.loaded_track.id)
            .or_else(|| self.state.current_track().map(|track| track.id));
        if let Some(track_id) = track_id
            && self.store.track_is_missing(track_id)?
        {
            self.stop()?;
        }
        // A stopped decoder does not imply the database deletion succeeded.
        let impact = self.store.remove_missing_tracks()?;
        if impact.removed != 0 {
            self.finish_track_removal(impact, None)?;
        }
        Ok(())
    }

    fn finish_track_removal(
        &mut self,
        impact: crate::store::TrackRemovalImpact,
        explicit_ids: Option<&[i64]>,
    ) -> Result<()> {
        let impacts = crate::store::CatalogChanges {
            changed: true,
            library: true,
            counts: true,
            structure: true,
            history: impact.history,
            duplicate_groups: impact.duplicate_groups,
            queue_structure: impact.queue,
            albums: impact.albums,
            ..crate::store::CatalogChanges::default()
        };
        // Metadata scopes are bounded independently of playlist entry tokens:
        // every affected playlist still receives its structural invalidation.
        let tracks = impact.tracks.as_deref();
        let history_cleanup = if let Some(ids) = explicit_ids {
            self.transport.history_pending |=
                self.forget_history_where(|id| ids.binary_search(&id).is_ok());
            Ok(())
        } else if let Some(ids) = tracks {
            self.transport.history_pending |= self.forget_pending_history(ids);
            Ok(())
        } else {
            self.prune_removed_history()
        };
        let playlists = (tracks.is_some_and(|ids| {
            ids.len().saturating_add(impact.playlists.len())
                <= rivu_protocol::model::MAX_METADATA_SCOPES
        }))
        .then_some(impact.playlists.as_slice());
        self.accept_catalog_facts(impacts, tracks, playlists);
        self.invalidate_playlist_members(&impact.playlists);
        let catalog = self.refresh_catalog_projections();
        // Recover the committed scalar projection and selected track; a failed
        // refresh keeps dependent queue controls gated until recovery succeeds.
        let queue = if impact.queue {
            self.reload_queue()
        } else {
            Ok(())
        };
        let errors: Vec<_> = [history_cleanup, catalog, queue]
            .into_iter()
            .filter_map(Result::err)
            .collect();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(projections::ProjectionSyncError(errors).into())
        }
    }

    pub(in crate::core) fn set_play_count(&mut self, track_id: i64, play_count: u64) -> Result<()> {
        i64::try_from(play_count).context("play count exceeds SQLite integer range")?;
        self.flush_deferred_playback()?;
        let stats = self.store.set_play_count(track_id, play_count)?;
        self.update_track_stats(track_id, stats);
        Ok(())
    }

    pub(in crate::core) fn update_track_stats(
        &mut self,
        track_id: i64,
        stats: crate::store::TrackStats,
    ) {
        if stats.queue {
            self.advance_queue_revision();
        }
        if stats.changed {
            self.state
                .library
                .change_metadata(Some(&[track_id]), Some(&[]));
        }
        if let Some(index) =
            self.state.library.history.iter().position(|entry| {
                entry.track_id == track_id && entry.play_count != stats.play_count
            })
        {
            Arc::make_mut(&mut self.state.library.history)[index].play_count = stats.play_count;
        }
        if let Some(current) = self.state.current_track.as_mut()
            && current.id == track_id
            && (current.play_count != stats.play_count || current.last_played != stats.last_played)
        {
            let current = Arc::make_mut(current);
            current.play_count = stats.play_count;
            current.last_played = stats.last_played;
        }
    }
}
