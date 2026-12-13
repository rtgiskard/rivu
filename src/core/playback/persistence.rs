use super::*;

// A retired source can commit its own facts but never publish or navigate.
impl PlaybackSession {
    fn persist_count(
        &mut self,
        store: &Store,
        threshold_percent: f64,
    ) -> Result<Option<crate::store::TrackStats>> {
        if !self.count_pending(threshold_percent) {
            return Ok(None);
        }
        let stats = store.increment_play_count(self.loaded_track.id)?;
        // Commit precedes publication: projection failure must never recount.
        self.counted = true;
        Ok(Some(stats))
    }

    pub(super) fn persist_bitrate(&mut self, store: &Store) -> Option<(u64, bool)> {
        let (bitrate, exact) = self.pending_bitrate.take()?;
        let (source, before) = self.source.as_ref()?;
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
}

impl Core {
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

    pub(super) fn publish_playback_bitrate(&mut self, track_id: i64, bitrate: u64, exact: bool) {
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

    pub(in crate::core) fn count_play(&mut self) -> Result<()> {
        if self.database_maintenance_active() {
            self.transport.write_deferred = true;
            return Ok(());
        }
        let Some(session) = self.transport.session.as_mut() else {
            return Ok(());
        };
        let track_id = session.loaded_track.id;
        let stats = session.persist_count(
            &self.store,
            self.preferences.settings().play_count_threshold_percent,
        )?;
        if let Some(stats) = stats {
            self.update_track_stats(track_id, stats);
        }
        Ok(())
    }

    pub(super) fn finish_playback_start(&mut self, activity: Option<(i64, i64)>) -> Result<()> {
        self.transport.write_deferred = true;
        let can_save = !self.database_maintenance_active();
        if let Some((track_id, played_at)) = activity {
            self.record_started_history(track_id, played_at, can_save);
        }
        if can_save {
            self.flush_playback_statistics()?;
        }
        Ok(())
    }

    /// Replay only retained producer facts, never timed-out user commands.
    pub(in crate::core) fn flush_deferred_playback(&mut self) -> Result<()> {
        if self.database_maintenance_active() {
            return Ok(());
        }
        self.flush_pending_history(None);
        self.flush_playback_statistics()
    }

    fn flush_playback_statistics(&mut self) -> Result<()> {
        let result = self.persist_playback_statistics();
        if result.is_err() {
            self.transport.pending_navigation = None;
        } else if self
            .transport
            .retired
            .as_ref()
            .is_some_and(|retired| retired.pending_close.is_none())
        {
            self.transport.retired = None;
        }
        let result = result.and_then(|()| self.resume_deferred_navigation());
        // Publish view failures after navigation, whose successful Load clears
        // prior errors. Projection recovery never changes the producer outcome.
        self.recover_playback_history();
        result
    }

    fn persist_playback_statistics(&mut self) -> Result<()> {
        let threshold = self.preferences.settings().play_count_threshold_percent;
        let deferred = std::mem::take(&mut self.transport.write_deferred);
        debug_assert!(self.transport.retired.is_none() || self.transport.session.is_none());
        let session = if let Some(retired) = &mut self.transport.retired {
            &mut retired.stats
        } else if let Some(session) = &mut self.transport.session {
            if !deferred && !session.count_pending(threshold) {
                return Ok(());
            }
            session
        } else {
            return Ok(());
        };
        let track_id = session.loaded_track.id;
        // Independent writes both run before publication. A committed
        // count is already fenced even if activity or projection fails.
        let count = session.persist_count(&self.store, threshold);
        let bitrate = session.persist_bitrate(&self.store);
        let count = count.map(|stats| {
            if let Some(stats) = stats {
                self.update_track_stats(track_id, stats);
            }
        });
        if let Some((bitrate, exact)) = bitrate {
            self.publish_playback_bitrate(track_id, bitrate, exact);
        }
        count
    }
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
