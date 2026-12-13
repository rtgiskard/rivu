use super::*;

impl Core {
    pub(in crate::core) fn processing_graph_audition(
        &mut self,
        id: u64,
        node: GraphPort,
    ) -> Result<Option<u64>> {
        ensure!(
            !self.preferences.settings().processing_bypassed,
            "Playback processing is bypassed; turn bypass off before auditioning"
        );
        let result = self
            .processing
            .results()
            .iter()
            .find(|r| r.id == id)
            .context("Graph run is no longer retained")?;
        let graph = self
            .processing
            .status(result.id)
            .context("Graph run status is no longer retained")?
            .settings
            .graph
            .clone()
            .context("Not a graph run")?;
        let track = self.processing_source(&result.track, result.stamp)?;
        if let Some(output) = result.graph_outputs.get(&node) {
            graph.ancestors(node)?;
            let pcm = output.pcm.clone();
            self.establish_processing_source_context(&track)?;
            self.select_cached_processing_audition(id, pcm, Some(node))
                .map_err(|(_, error)| error)?;
            return Ok(None);
        }
        let mut config = self.preferences.checkpoint();
        config.processing_graph = graph;
        let request = rivu_processing::GraphRequest {
            target: Some(node),
            mode: GraphExecutionMode::Auto,
            source_run: None,
            cached_output: None,
            audio_export: None,
        };
        let task_id = self
            .processing
            .start_graph(track, Arc::new(config), request)?;
        self.pending_processing_audition = Some((task_id, self.transport.generation));
        Ok(Some(task_id))
    }

    pub(super) fn processing_graph_audition_prepared(
        &mut self,
        id: u64,
        mut runner: audio::GraphRunner,
    ) -> Result<()> {
        let status = self.processing_status(id).context("Unknown graph run")?;
        let result = self
            .processing
            .results()
            .iter()
            .find(|result| result.id == id)
            .context("Graph run is no longer retained")?;
        let track = self.processing_source(&result.track, result.stamp)?;
        self.establish_processing_source_context(&track)?;
        let pcm = status
            .settings
            .graph_boundary
            .map(|boundary| {
                let output = self
                    .processing
                    .results()
                    .iter()
                    .find(|result| result.id == id)
                    .and_then(|result| result.graph_outputs.get(&boundary))
                    .context("Hybrid prefix is not ready")?;
                if let Some(context) = &output.context {
                    runner.set_source_context(
                        context.start_frame,
                        status
                            .frames
                            .context("Missing original graph source frame count")?,
                    )?;
                    Ok(context.pcm.clone())
                } else {
                    Ok::<_, anyhow::Error>(output.pcm.clone())
                }
            })
            .transpose()?;
        self.select_live_processing_audition(id, pcm, runner)
    }

    pub(super) fn establish_processing_source_context(&mut self, source: &Track) -> Result<()> {
        self.ensure_queue_control_ready()?;
        let same_track = self
            .state
            .current_track
            .as_ref()
            .is_some_and(|track| track.id == source.id);
        let same_loaded_source = self.transport.session.as_ref().is_some_and(|session| {
            let loaded = &session.loaded_track;
            loaded.id == source.id
                && loaded.path == source.path
                && loaded.cue == source.cue
                && loaded.decoder_hint == source.decoder_hint
                && loaded.fingerprint == source.fingerprint
        });
        if same_loaded_source && self.state.playback.status != PlaybackStatus::Stopped {
            return Ok(());
        }
        ensure!(
            !self.database_maintenance_active(),
            "Database maintenance is in progress; select the prepared audition again after it finishes"
        );
        self.engine.ensure_command_capacity(4)?;
        let status = if self.state.playback.status == PlaybackStatus::Playing {
            PlaybackStatus::Playing
        } else {
            PlaybackStatus::Paused
        };
        let queue_id = if same_track {
            self.state
                .queue
                .current_id
                .context("Current source has no queue occurrence")?
        } else {
            self.find_or_enqueue_track(source.id)?
        };
        let history = if same_track {
            QueueHistory::Preserve
        } else {
            QueueHistory::Record
        };
        self.start_with_status(queue_id, history, status)
    }

    pub(in crate::core) fn audition_processing(
        &mut self,
        id: u64,
        mode: AuditionMode,
        vocal_gain_db: f32,
        accompaniment_gain_db: f32,
    ) -> Result<Option<u64>> {
        ensure!(
            !self.preferences.settings().processing_bypassed,
            "Playback processing is bypassed; turn bypass off before auditioning"
        );
        let result = self
            .processing
            .results()
            .iter()
            .find(|r| r.id == id)
            .context("Processing result is no longer retained")?;
        let track = self.processing_source(&result.track, result.stamp)?;
        let outputs = &result.outputs;
        match mode {
            AuditionMode::Denoised => ensure!(outputs.denoised.is_some(), "No denoised output"),
            AuditionMode::Vocals => ensure!(outputs.vocals.is_some(), "No vocal stem"),
            AuditionMode::Accompaniment => {
                ensure!(outputs.accompaniment.is_some(), "No accompaniment stem")
            }
            AuditionMode::Mix => {
                ensure!(
                    outputs.vocals.is_some() && outputs.accompaniment.is_some(),
                    "No separated stems"
                );
                ensure!(
                    self.processing.active_id().is_none(),
                    "An audio processing task is already active"
                );
                ensure!(
                    vocal_gain_db.is_finite()
                        && accompaniment_gain_db.is_finite()
                        && (-96.0..=24.0).contains(&vocal_gain_db)
                        && (-96.0..=24.0).contains(&accompaniment_gain_db),
                    "Stem gains must be finite and within -96..24 dB"
                );
            }
            AuditionMode::Original => {}
        }
        if mode == AuditionMode::Mix {
            self.processing.start_mix(
                id,
                self.transport.generation,
                vocal_gain_db,
                accompaniment_gain_db,
            )?;
            self.pending_processing_audition = Some((id, self.transport.generation));
            return Ok(Some(id));
        }
        self.establish_processing_source_context(&track)?;
        let result = self
            .processing
            .results()
            .iter()
            .find(|r| r.id == id)
            .context("Processing result is no longer retained")?;
        let outputs = &result.outputs;
        let pcm = match mode {
            AuditionMode::Original => None,
            AuditionMode::Denoised => Some(outputs.denoised.clone().context("No denoised output")?),
            AuditionMode::Vocals => Some(outputs.vocals.clone().context("No vocal stem")?),
            AuditionMode::Accompaniment => Some(
                outputs
                    .accompaniment
                    .clone()
                    .context("No accompaniment stem")?,
            ),
            AuditionMode::Mix => unreachable!(),
        };
        if let Some(pcm) = pcm {
            self.select_cached_processing_audition(id, pcm, None)
                .map_err(|(_, error)| error)?;
        } else {
            self.restore_original_processing_source(id)?;
        }
        Ok(None)
    }

    // Failed admission returns ownership: cached aliases can drop immediately,
    // while a newly rendered mix must retire its final PCM owner off Core.
    pub(super) fn select_cached_processing_audition(
        &mut self,
        id: u64,
        pcm: audio::PcmAudio,
        output: Option<GraphPort>,
    ) -> std::result::Result<(), (audio::PcmAudio, anyhow::Error)> {
        if let Err(error) = self.replace_processing_source(id, Some(pcm.clone()), &mut None, None) {
            return Err((pcm, error));
        }
        self.processing
            .select_cached_audition(id, self.transport.generation, pcm, output);
        Ok(())
    }

    fn select_live_processing_audition(
        &mut self,
        id: u64,
        pcm: Option<audio::PcmAudio>,
        runner: audio::GraphRunner,
    ) -> Result<()> {
        let status = self.processing.status(id).context("Unknown graph run")?;
        let output = status
            .settings
            .graph_target
            .context("Missing graph target")?;
        let mode = status
            .settings
            .graph_mode
            .context("Missing resolved graph mode")?;
        let snapshot = runner.snapshot();
        let mut runner = Some(Box::new(runner));
        if let Err(error) = self.replace_processing_source(id, pcm.clone(), &mut runner, None) {
            if let Some(runner) = runner {
                self.processing.retire_runner(*runner);
            }
            return Err(error);
        }
        self.processing.select_graph_audition(
            id,
            self.transport.generation,
            pcm,
            snapshot,
            output,
            mode,
        );
        Ok(())
    }

    pub(super) fn restore_original_processing_source(&mut self, id: u64) -> Result<()> {
        self.replace_processing_source(id, None, &mut None, None)?;
        self.processing.clear_audition();
        Ok(())
    }

    /// Replace the audio source without deciding which processing result is selected.
    pub(super) fn replace_processing_source(
        &mut self,
        id: u64,
        pcm: Option<audio::PcmAudio>,
        graph: &mut Option<Box<audio::GraphRunner>>,
        config: Option<Config>,
    ) -> Result<()> {
        let bypassing = config
            .as_ref()
            .is_some_and(|config| config.processing_bypassed);
        ensure!(
            !self.database_unavailable,
            "Database outcome is uncertain; restart Rivu before publishing processing results"
        );
        self.ensure_queue_control_ready()?;
        let status = self
            .processing_status(id)
            .context("Processing run is no longer retained")?;
        let track = self
            .state
            .current_track
            .as_ref()
            .filter(|t| t.id == status.track_id)
            .context("Audition requires the processing source to be the current queue track")?
            .as_ref()
            .clone();
        let admitted_source = if bypassing {
            rivu_processing::SourceStamp::read(&track.path)?
        } else {
            let stamp = self
                .processing
                .source_stamp(id)
                .context("Processing result is no longer retained")?;
            if let Some(result) = self.processing.results().iter().find(|r| r.id == id) {
                self.processing_source(&result.track, stamp)?;
            } else {
                ensure!(
                    rivu_processing::SourceStamp::read(&track.path)? == stamp,
                    "Processing result is stale"
                );
            }
            stamp
        };
        ensure!(
            bypassing
                || (track.path == status.source_path
                    && track.cue == status.source_cue
                    && self
                        .processing
                        .results()
                        .iter()
                        .find(|result| result.id == id)
                        .is_none_or(|result| track.decoder_hint == result.track.decoder_hint)),
            "Processing result is stale"
        );
        ensure!(
            self.processing.results().iter().any(|r| r.id == id)
                || ((graph.is_some() || self.processing.audition_id() == Some(id))
                    && self.processing.active_id() == Some(id)),
            "Processing result is no longer retained"
        );
        ensure!(
            self.state.playback.status != PlaybackStatus::Stopped,
            "Start the source track before auditioning"
        );
        // PCM is immutable; graph admission still validates the original source.
        let expected_identity = graph.as_ref().map(|_| admitted_source.identity());
        self.engine.ensure_command_capacity(
            2 + usize::from(
                config
                    .as_ref()
                    .is_some_and(|config| config.equalizer.enabled),
            ),
        )?;
        let config = config
            .map(|config| self.preferences.validate_settings(config))
            .transpose()?;
        let previous = config.as_ref().map(|_| self.preferences.checkpoint());
        if let Some(config) = config.as_ref() {
            self.write_validated_config(config)?;
        }
        let replacement = self.prepare_source_replacement().and_then(|replacement| {
            if let Some(config) = config
                .as_ref()
                .map(|config| config.config())
                .filter(|config| config.equalizer.enabled)
            {
                let mut equalizer = config.equalizer.clone();
                equalizer.enabled = !config.processing_bypassed;
                if let Err(error) = self
                    .engine
                    .send(AudioCommand::Equalizer(Arc::new(equalizer)))
                {
                    self.finish_playback(Ok(None), Err(error))?;
                }
            }
            Ok(replacement)
        });
        let replacement = match replacement {
            Ok(replacement) => replacement,
            Err(error) => {
                return Err(self.rollback_processing_route(previous, error));
            }
        };
        self.pending_processing_audition = None;
        let original = pcm.is_none();
        let source_info = if original {
            None
        } else {
            Some(MediaInfo {
                title: track.title.clone(),
                artist: track.artist.clone(),
                album: track.album.clone(),
                duration: track.duration,
                bitrate_bps: track.bitrate_bps,
                bitrate_exact: track.bitrate_exact,
                track_number: track.track_number,
                disc_number: track.disc_number,
                bits_per_sample: track.bits_per_sample,
                release_date: track.release_date.clone(),
                replaygain_track_gain: track.replaygain_track_gain,
                codec: track.codec.clone(),
                channels: status.channels.unwrap_or(track.channels),
                sample_rate: status.sample_rate.unwrap_or(track.sample_rate),
            })
        };
        let path = track.path.clone();
        let range = track
            .cue
            .as_ref()
            .map(|cue| rivu_protocol::audio::PlaybackRange {
                start_seconds: cue.start_seconds(),
                end_seconds: cue.end_seconds(),
            });
        let decoder_hint = track.decoder_hint;
        let command = if let Some(runner) = graph.take() {
            AudioCommand::GraphAudition {
                path,
                pcm,
                expected_identity: expected_identity
                    .expect("graph identity captured before admission"),
                range,
                decoder_hint,
                source_info,
                metadata: Self::playback_metadata(&track),
                generation: replacement.generation,
                start_seconds: replacement.position,
                paused: replacement.status == PlaybackStatus::Paused,
                listened_seconds: replacement.heard,
                runner,
            }
        } else {
            AudioCommand::Audition {
                path,
                pcm,
                range,
                decoder_hint,
                source_info,
                metadata: Self::playback_metadata(&track),
                generation: replacement.generation,
                start_seconds: replacement.position,
                paused: replacement.status == PlaybackStatus::Paused,
                listened_seconds: replacement.heard,
            }
        };
        if let Err(error) = self.commit_source_replacement(command) {
            return Err(self.rollback_processing_route(previous, error));
        }
        if let Some(config) = config {
            self.preferences.accept(config);
        }
        self.cancel_pending_processing_resume("Audition resume superseded by a replacement route");
        Ok(())
    }

    fn rollback_processing_route(
        &mut self,
        previous: Option<Config>,
        error: anyhow::Error,
    ) -> anyhow::Error {
        if let Some(previous) = previous
            && let Err(rollback) = self.write_config(&Arc::new(previous))
        {
            return error.context(format!(
                "Restoring bypass settings also failed: {rollback:#}"
            ));
        }
        error
    }
}
