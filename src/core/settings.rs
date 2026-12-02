use super::*;
use crate::config::ValidatedConfig;

pub(super) struct LiveControls {
    pub(super) volume: f32,
    pub(super) shuffle: bool,
    pub(super) repeat: RepeatMode,
    pub(super) output_device: Option<String>,
    /// Session-only playback speed; neither saved nor restored from Config.
    pub(super) speed: f64,
}

/// Runtime preferences own desired values; published DTOs are observations only.
/// High-frequency controls never clone the graph or invalidate configuration.
pub(super) struct Preferences {
    settings: ValidatedConfig,
    published_settings: Arc<ConfigSettings>,
    live: LiveControls,
    saved: Option<Arc<Config>>,
    save_error: Option<String>,
}

impl Preferences {
    pub(super) fn new(settings: ValidatedConfig, from_disk: bool) -> Self {
        let config = settings.config();
        let live = LiveControls {
            volume: config.volume,
            shuffle: config.shuffle,
            repeat: config.repeat,
            output_device: config.output_device.clone(),
            speed: 1.0,
        };
        let saved = from_disk.then(|| Arc::clone(config));
        Self {
            published_settings: Arc::new(ConfigSettings::from(config.as_ref())),
            settings,
            live,
            saved,
            save_error: None,
        }
    }

    pub(super) fn settings(&self) -> &Arc<Config> {
        self.settings.config()
    }

    pub(super) fn published_settings(&self) -> &Arc<ConfigSettings> {
        &self.published_settings
    }

    pub(super) fn live(&self) -> &LiveControls {
        &self.live
    }

    pub(super) fn set_volume(&mut self, volume: f32) {
        self.live.volume = volume;
    }

    pub(super) fn set_speed(&mut self, speed: f64) {
        self.live.speed = speed;
    }

    pub(super) fn set_shuffle(&mut self, shuffle: bool) {
        self.live.shuffle = shuffle;
    }

    pub(super) fn set_repeat(&mut self, repeat: RepeatMode) {
        self.live.repeat = repeat;
    }

    pub(super) fn select_device(&mut self, device: Option<String>) {
        self.live.output_device = device;
    }

    pub(super) fn checkpoint(&self) -> Config {
        let mut config = self.settings().as_ref().clone();
        config.volume = self.live.volume;
        config.shuffle = self.live.shuffle;
        config.repeat = self.live.repeat;
        config.output_device.clone_from(&self.live.output_device);
        config
    }

    fn checkpoint_snapshot(&self) -> Result<ValidatedConfig> {
        let settings = self.settings();
        if settings.volume == self.live.volume
            && settings.shuffle == self.live.shuffle
            && settings.repeat == self.live.repeat
            && settings.output_device == self.live.output_device
        {
            Ok(self.settings.clone())
        } else {
            self.validate_settings(self.checkpoint())
        }
    }

    pub(super) fn validate_settings(&self, candidate: Config) -> Result<ValidatedConfig> {
        self.settings.with_settings(candidate)
    }

    pub(super) fn accept(&mut self, settings: ValidatedConfig) {
        let config = settings.config();
        self.live.volume = config.volume;
        self.live.shuffle = config.shuffle;
        self.live.repeat = config.repeat;
        self.live.output_device.clone_from(&config.output_device);
        if !Arc::ptr_eq(self.settings(), config) && !self.published_settings.matches_config(config)
        {
            self.published_settings = Arc::new(ConfigSettings::from(config.as_ref()));
        }
        self.settings = settings;
    }

    pub(super) fn project(&self, state: &mut CoreState) {
        if !Arc::ptr_eq(&state.configuration.config, &self.published_settings) {
            state.configuration.config = Arc::clone(&self.published_settings);
        }
        state.playback.volume = self.live.volume;
        state.playback.speed = self.live.speed;
        state.playback.shuffle = self.live.shuffle;
        state.playback.repeat = self.live.repeat;
        if state.system.selected_device != self.live.output_device {
            state
                .system
                .selected_device
                .clone_from(&self.live.output_device);
        }
    }
}

impl Core {
    pub(in crate::core) fn mutate_config(&mut self, change: ConfigMutation) -> Result<()> {
        if let ConfigMutation::Settings(patch) = change {
            // Playback controls can be newer than the last persisted config.
            // Only explicit draft changes override the owner's execution-time state.
            let mut config = self.preferences.checkpoint();
            patch.apply_to(&mut config);
            return self.configure(config);
        }
        if let ConfigMutation::Material(change) = change {
            let mut config = self.preferences.checkpoint();
            change.apply_to(&mut config.material);
            let config = self.preferences.validate_settings(config)?;
            self.write_validated_config(&config)?;
            self.preferences.accept(config);
            return Ok(());
        }
        let mut config = self.preferences.checkpoint();
        let visualization_changed = matches!(change, ConfigMutation::ToggleVisualization);
        let roots_changed = matches!(
            change,
            ConfigMutation::AddLibraryRoot(_) | ConfigMutation::RemoveLibraryRoot(_)
        );
        match change {
            ConfigMutation::ToggleVisualization => {
                config.visualization_enabled = !config.visualization_enabled
            }
            ConfigMutation::ToggleWaveformSeek => {
                config.waveform_seek_enabled = !config.waveform_seek_enabled
            }
            ConfigMutation::ToggleLibraryColumn(column) => config.library_columns.toggle(column),
            ConfigMutation::AddLibraryRoot(path) => {
                let path = library::logical_path(&path)?;
                if config.library_roots.contains(&path) {
                    return Ok(());
                }
                config.library_roots.push(path);
            }
            ConfigMutation::RemoveLibraryRoot(path) => {
                let path = library::logical_path(&path)?;
                if !config.library_roots.contains(&path) {
                    return Ok(());
                }
                config.library_roots.retain(|root| root != &path);
            }
            ConfigMutation::Settings(_) => unreachable!(),
            ConfigMutation::Material(_) => unreachable!(),
        }
        // Quick mutations leave the already-admitted processing graph intact.
        let config = self.preferences.validate_settings(config)?;
        if visualization_changed {
            self.engine.ensure_command_capacity(1)?;
        }
        // Quick controls change desired memory state; Apply or shutdown persists it.
        self.preferences.accept(config);
        if roots_changed {
            self.state.library.structure_revision =
                self.state.library.structure_revision.wrapping_add(1);
        }
        if visualization_changed {
            self.engine
                .send(AudioCommand::VisualizationEnabled(
                    self.preferences.settings().visualization_enabled,
                ))
                .context("Configuration applied, but audio application failed")?;
        }
        Ok(())
    }
    fn configure(&mut self, config: Config) -> Result<()> {
        anyhow::ensure!(
            config.processing_bypassed == self.preferences.settings().processing_bypassed,
            "Playback bypass changes require ProcessingBypass commands"
        );
        let validated = self.preferences.validate_settings(config)?;
        let config = validated.config();
        let roots_changed = config.library_roots != self.preferences.settings().library_roots;
        let previous = self.preferences.settings();
        let output_changed = config.output_device != self.preferences.live().output_device
            || config.pipewire_auto_mix != previous.pipewire_auto_mix;
        type DeferredCommand = fn(&Config) -> AudioCommand;
        let commands: [Option<DeferredCommand>; _] = [
            (config.visualization_enabled != previous.visualization_enabled)
                .then_some(|c| AudioCommand::VisualizationEnabled(c.visualization_enabled)),
            (config.media_read_buffer_mib != previous.media_read_buffer_mib)
                .then_some(|c| AudioCommand::MediaReadBuffer(c.media_read_buffer_mib)),
            (config.volume != self.preferences.live().volume)
                .then_some(|c| AudioCommand::Volume(c.volume)),
            (config.visualization_signal != previous.visualization_signal)
                .then_some(|c| AudioCommand::VisualizationSignal(c.visualization_signal)),
            (!config.processing_bypassed && config.equalizer != previous.equalizer)
                .then_some(|c| AudioCommand::Equalizer(Arc::new(c.equalizer.clone()))),
            (config.ffmpeg_enabled != previous.ffmpeg_enabled)
                .then_some(|c| AudioCommand::FfmpegEnabled(c.ffmpeg_enabled)),
            (config.replaygain_enabled != previous.replaygain_enabled
                || config.replaygain_peak_policy != previous.replaygain_peak_policy)
                .then_some(|c| AudioCommand::ReplayGain {
                    enabled: c.replaygain_enabled,
                    peak_policy: c.replaygain_peak_policy,
                }),
        ];
        let command_count = commands.iter().flatten().count() + usize::from(output_changed);
        // No other producer can consume these slots while Core persists.
        // Reject a busy batch before committing any desired settings.
        self.engine.ensure_command_capacity(command_count)?;
        let ffmpeg_status = if !config.ffmpeg_enabled {
            "disabled".to_owned()
        } else {
            audio::ffmpeg_status().unwrap_or_else(|error| format!("unavailable: {error:#}"))
        };
        if let Some(logging) = self.logging.clone() {
            logging.reconfigure_with(&crate::config::logging_options(config), || {
                self.write_validated_config(&validated).map(|_| ())
            })?;
        } else {
            self.write_validated_config(&validated)?;
        }
        // Persistence and logging have committed the desired settings.
        // Audio delivery may partially succeed; never roll this state back.
        self.store
            .set_track_cache_query_batch_size(config.query_batch_size);
        self.set_shuffle(config.shuffle);
        self.set_repeat(config.repeat);
        self.state.system.ffmpeg_status = ffmpeg_status;
        self.preferences.accept(validated);
        if roots_changed {
            self.state.library.structure_revision =
                self.state.library.structure_revision.wrapping_add(1);
        }
        tracing::info!("configuration_updated");
        let config = self.preferences.settings();
        (|| -> Result<()> {
            for command in commands.into_iter().flatten() {
                self.engine.send(command(config))?;
            }
            if output_changed {
                let request = self.output_settings_request.wrapping_add(1);
                self.engine.send(AudioCommand::OutputSettings {
                    request,
                    device: config.output_device.clone(),
                    auto_mix: config.pipewire_auto_mix,
                })?;
                self.output_settings_request = request;
            }
            Ok(())
        })()
        .context("Configuration saved, but audio application failed")
    }
    pub(in crate::core) fn write_config(&mut self, config: &Arc<Config>) -> Result<bool> {
        self.write_config_with(config, |path, baseline| {
            config.save_with_baseline(path, baseline)
        })
    }

    pub(in crate::core) fn write_validated_config(
        &mut self,
        config: &ValidatedConfig,
    ) -> Result<bool> {
        self.write_config_with(config.config(), |path, baseline| {
            crate::config::save_validated_config(config, path, baseline)
        })
    }

    fn write_config_with(
        &mut self,
        config: &Arc<Config>,
        save: impl FnOnce(&Path, Option<&Config>) -> Result<()>,
    ) -> Result<bool> {
        if self
            .preferences
            .saved
            .as_ref()
            .is_some_and(|saved| Arc::ptr_eq(saved, config) || saved == config)
        {
            return Ok(false);
        }
        let result = save(
            &self.state.configuration.config_path,
            self.preferences.saved.as_deref(),
        )
        .context("Saving configuration");
        match &result {
            Ok(()) => {
                self.preferences.saved = Some(Arc::clone(config));
                if let Some(previous) = self.preferences.save_error.take()
                    && self.state.system.last_error.as_ref() == Some(&previous)
                {
                    self.state.system.last_error = None;
                }
            }
            Err(error) => {
                let message = format!("{error:#}");
                if self.preferences.save_error.as_ref() != Some(&message) {
                    tracing::error!(error = %message, "configuration_save_failed");
                    self.state.system.last_error = Some(message.clone());
                    self.preferences.save_error = Some(message);
                }
            }
        }
        result.map(|()| true)
    }

    pub(in crate::core) fn flush_config(&mut self) -> Result<bool> {
        let config = self.preferences.checkpoint_snapshot()?;
        let saved = self.write_validated_config(&config)?;
        if saved {
            self.preferences.accept(config);
        }
        Ok(saved)
    }
}
