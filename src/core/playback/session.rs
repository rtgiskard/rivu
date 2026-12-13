use super::*;

pub(in crate::core) struct PlaybackSession {
    // The source admitted by Load, shared with the initial current-track projection.
    // Library refreshes may update metadata but cannot replace this session's source.
    pub(in crate::core) loaded_track: Arc<Track>,
    pub(in crate::core) source: Option<(crate::store::PlaybackSource, std::fs::Metadata)>,
    pub(in crate::core) duration: Option<f64>,
    pub(in crate::core) pending_bitrate: Option<(u64, bool)>,
    pub(in crate::core) heard: f64,
    pub(in crate::core) started: bool,
    pub(in crate::core) counted: bool,
    pub(in crate::core) last_heard_at: Option<i64>,
    pub(in crate::core) history_removed: bool,
    pub(in crate::core) paused_at: Option<i64>,
}

pub(in crate::core) struct RetiredPlayback {
    pub(in crate::core) stats: PlaybackSession,
    /// The fenced source still owes its final heard-time snapshot.
    pub(in crate::core) pending_close: Option<u64>,
}

impl PlaybackSession {
    pub(super) fn count_pending(&self, threshold_percent: f64) -> bool {
        self.started
            && !self.counted
            && self
                .duration
                .is_some_and(|duration| self.heard > duration * threshold_percent / 100.0)
    }

    fn accept_start(&mut self, info: &MediaInfo) {
        self.started = true;
        self.last_heard_at = Some(self.confirmed_at());
        self.accept_duration(info.duration, true);
        if let Some(bitrate) = info.bitrate_bps {
            self.accept_bitrate(bitrate, info.bitrate_exact);
        }
    }

    fn accept_end(&mut self, duration: Option<f64>, bitrate: Option<u64>) {
        if !self.started {
            return;
        }
        // EOF resolves only unknown duration, never a seek or final snapshot.
        self.accept_duration(duration, false);
        if self.loaded_track.cue.is_none()
            && let Some(bitrate) = bitrate
        {
            self.accept_bitrate(bitrate, true);
        }
    }

    fn accept_bitrate(&mut self, bitrate: u64, exact: bool) {
        if bitrate > 0 && (exact || !self.pending_bitrate.is_some_and(|(_, exact)| exact)) {
            self.pending_bitrate = Some((bitrate, exact));
        }
    }

    fn history_time(&self) -> Option<(i64, i64)> {
        if !self.started || self.history_removed {
            return None;
        }
        Some((self.loaded_track.id, self.last_heard_at?))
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

    fn confirmed_at(&self) -> i64 {
        self.paused_at.map_or_else(now, |at| now().min(at))
    }

    fn record_confirmed_heard(&mut self, heard: f64) -> bool {
        self.record_heard(heard, self.confirmed_at())
    }

    pub(in crate::core) fn record_heard(&mut self, heard: f64, heard_at: i64) -> bool {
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

impl Core {
    pub(super) fn load_playback_session(
        &mut self,
        track: &Arc<Track>,
        track_metadata: Option<std::fs::Metadata>,
        status: PlaybackStatus,
    ) -> Result<()> {
        let source = self
            .playback_source(track, track_metadata)
            .unwrap_or_else(|error| {
                tracing::warn!(error = ?error, "playback_bitrate_identity_unavailable");
                None
            });
        self.engine.send(AudioCommand::Load {
            path: track.path.clone(),
            decoder_hint: track.decoder_hint,
            metadata: Self::playback_metadata(track),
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
            loaded_track: Arc::clone(track),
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
        session.accept_start(&info);
        self.state.playback.last_heard_at = session.last_heard_at;
        self.state.playback.duration = session.duration;
        let history = session.history_time();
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
                if let Some((id, at)) = session.history_time() {
                    self.queue_history_time(id, at);
                }
            }
            self.count_play()?;
        }
        Ok(())
    }

    pub(super) fn playback_ended(&mut self, duration: Option<f64>, bitrate: Option<u64>) {
        let deferred = self.database_maintenance_active();
        let Some(session) = self
            .transport
            .session
            .as_mut()
            .filter(|session| session.started)
        else {
            return;
        };
        session.accept_end(duration, bitrate);
        self.state.playback.duration = session.duration;
        if deferred {
            self.transport.write_deferred |= session.pending_bitrate.is_some();
        } else if let Some((bitrate, exact)) = session.persist_bitrate(&self.store) {
            let track_id = session.loaded_track.id;
            self.publish_playback_bitrate(track_id, bitrate, exact);
        }
    }

    pub(super) fn retire_session(
        &mut self,
        generation: u64,
        snapshot: Option<audio::AudioSnapshot>,
        pending_close: Option<u64>,
    ) {
        if let Some(playback) = &mut self.transport.session
            && let Some(snapshot) = snapshot
            && snapshot.generation == generation
            && snapshot.listened_seconds.is_finite()
        {
            // Late paused confirmations still count as heard audio, but
            // their activity timestamp cannot cross the pause boundary.
            if playback.record_confirmed_heard(snapshot.listened_seconds) {
                self.state.playback.last_heard_at = playback.last_heard_at;
                if let Some((id, at)) = playback.history_time() {
                    self.queue_history_time(id, at);
                }
            }
        }
        if let Some(stats) = self.transport.session.take() {
            debug_assert!(self.transport.retired.is_none());
            if let Some((id, at)) = stats.history_time() {
                self.update_stopped_history_time(id, at);
            }
            self.transport.retired = Some(RetiredPlayback {
                stats,
                pending_close,
            });
            self.transport.write_deferred = true;
        }
    }

    pub(super) fn accept_retired_snapshot(&mut self, snapshot: audio::AudioSnapshot) {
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
            if let Some((id, at)) = retired.stats.history_time() {
                self.queue_history_time(id, at);
                self.update_stopped_history_time(id, at);
            }
        }
        self.transport.write_deferred = true;
    }

    pub(super) fn retired_audio_event(&mut self, event: AudioEvent) -> Result<()> {
        let retired = self
            .transport
            .retired
            .as_mut()
            .expect("retired producer was checked");
        let session = &mut retired.stats;
        match event {
            AudioEvent::Started { info, .. } if !session.started => {
                session.accept_start(&info);
                self.state.playback.last_heard_at = session.last_heard_at;
                let history = session.history_time();
                self.finish_playback_start(history)
            }
            AudioEvent::Progress {
                listened_seconds, ..
            } => {
                if session.accept_progress(listened_seconds) {
                    self.state.playback.last_heard_at = session.last_heard_at;
                    if let Some((id, at)) = session.history_time() {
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
                session.accept_end(completed_duration, bitrate_bps);
                self.transport.write_deferred = true;
                self.flush_deferred_playback()
            }
            _ => Ok(()),
        }
    }
}
