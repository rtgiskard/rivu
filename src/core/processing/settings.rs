use super::*;

impl Core {
    pub(in crate::core) fn processing_graph_edit(
        &mut self,
        expected_revision: u64,
        edit: GraphEdit,
    ) -> Result<()> {
        let config = self
            .preferences
            .checkpoint()
            .with_processing_graph_edit(expected_revision, edit)?;
        self.commit_validated_processing_config(config)
    }

    pub(super) fn commit_processing_config(&mut self, config: Config) -> Result<()> {
        self.commit_validated_processing_config(config.into_validated()?)
    }

    fn commit_validated_processing_config(
        &mut self,
        config: crate::config::ValidatedConfig,
    ) -> Result<()> {
        let candidate = config.config();
        let equalizer_changed = !candidate.processing_bypassed
            && candidate.equalizer != self.preferences.settings().equalizer;
        if equalizer_changed {
            self.engine.ensure_command_capacity(1)?;
        }
        self.write_validated_config(&config)?;
        self.preferences.accept(config);
        if equalizer_changed {
            self.engine
                .send(AudioCommand::Equalizer(Arc::new(
                    self.preferences.settings().equalizer.clone(),
                )))
                .context("Configuration saved, but equalizer delivery failed")?;
        }
        Ok(())
    }
    pub(in crate::core) fn equalizer_edit(
        &mut self,
        expected_revision: u64,
        edit: EqualizerEdit,
    ) -> Result<()> {
        ensure!(
            expected_revision == self.state.revisions.configuration,
            "Equalizer configuration changed; refresh before editing"
        );
        use EqualizerEdit::*;
        let mut config = self.preferences.checkpoint();
        let sample_rate = self.state.current_track.as_ref().and_then(|track| {
            let (rate, _) = self
                .state
                .playback
                .source_pcm_format(self.transport.generation, track);
            (rate > 0).then_some(rate)
        });
        if let Some(edit) = edit.apply_config(&mut config.equalizer, sample_rate)? {
            match edit {
                SavePreset { name, overwrite } => {
                    let existing = config.equalizer_presets.iter_mut().find(|p| p.name == name);
                    ensure!(
                        existing.is_some() == overwrite,
                        if overwrite {
                            "Unknown equalizer preset"
                        } else {
                            "Equalizer preset already exists"
                        }
                    );
                    if let Some(preset) = existing {
                        preset.config = config.equalizer.clone();
                    } else {
                        config
                            .equalizer_presets
                            .push(rivu_format::config::EqualizerPreset {
                                name,
                                config: config.equalizer.clone(),
                            });
                    }
                }
                LoadPreset { name } => {
                    config.equalizer = config
                        .equalizer_presets
                        .iter()
                        .find(|p| p.name == name)
                        .context("Unknown equalizer preset")?
                        .config
                        .clone()
                }
                DeletePreset { name } => {
                    ensure!(
                        config.equalizer_presets.iter().any(|p| p.name == name),
                        "Unknown equalizer preset"
                    );
                    config.equalizer_presets.retain(|p| p.name != name);
                }
                ImportPreset {
                    path,
                    name,
                    overwrite,
                } => {
                    let existing = config.equalizer_presets.iter_mut().find(|p| p.name == name);
                    ensure!(
                        existing.is_some() == overwrite,
                        if overwrite {
                            "Unknown equalizer preset"
                        } else {
                            "Equalizer preset already exists"
                        }
                    );
                    use std::io::Read;
                    let (file, metadata) =
                        rivu_utils::regular_file::open_regular_file_with_metadata(&path)?;
                    ensure!(metadata.len() <= 65536, "Preset exceeds 64 KiB");
                    let mut bytes = Vec::new();
                    file.take(65537).read_to_end(&mut bytes)?;
                    ensure!(bytes.len() <= 65536, "Preset exceeds 64 KiB");
                    let value: rivu_dsp::equalizer::config::EqualizerConfig =
                        serde_json::from_slice(&bytes)?;
                    value.validate()?;
                    if let Some(preset) = existing {
                        preset.config = value;
                    } else {
                        config
                            .equalizer_presets
                            .push(rivu_format::config::EqualizerPreset {
                                name,
                                config: value,
                            });
                    }
                }
                ExportPreset { path, name } => {
                    let preset = config
                        .equalizer_presets
                        .iter()
                        .find(|p| p.name == name)
                        .context("Unknown equalizer preset")?;
                    use std::io::Write;
                    let bytes = serde_json::to_vec_pretty(&preset.config)?;
                    let parent = path
                        .parent()
                        .filter(|parent| !parent.as_os_str().is_empty())
                        .unwrap_or_else(|| Path::new("."));
                    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
                    temporary.write_all(&bytes)?;
                    temporary
                        .persist_noclobber(&path)
                        .map_err(|error| error.error)?;
                    return Ok(());
                }
                _ => unreachable!("parameter edits are handled by apply_config"),
            }
        }
        self.commit_processing_config(config)
    }
    pub(in crate::core) fn denoise_edit(&mut self, patch: DenoisePatch) -> Result<()> {
        let mut config = self.preferences.checkpoint();
        let target = &mut config.denoise;
        macro_rules! apply { ($($field:ident),*)=>{$(if let Some(v)=patch.$field {target.$field=v;})*}; }
        apply!(
            mode,
            strength,
            spectral_gain_floor_db,
            attack_ms,
            release_ms,
            smoothing_bins,
            transient_protection,
            wet,
            fft_size,
            stationary_noise_dbfs
        );
        if let Some(v) = patch.hum_enabled {
            target.hum.enabled = v;
        }
        if let Some(v) = patch.hum_fundamental_hz {
            target.hum.fundamental_hz = v;
        }
        if let Some(v) = patch.hum_harmonics {
            target.hum.harmonics = v;
        }
        if let Some(v) = patch.hum_q {
            target.hum.q = v;
        }
        if let Some(v) = patch.impulse_enabled {
            target.impulse.enabled = v;
        }
        if let Some(v) = patch.impulse_max_width {
            target.impulse.max_width = v;
        }
        if let Some(v) = patch.impulse_threshold {
            target.impulse.threshold = v;
        }
        if let Some(v) = patch.impulse_floor_dbfs {
            target.impulse.floor_dbfs = v;
        }
        if let Some(v) = patch.impulse_transient_protection {
            target.impulse.transient_protection = v;
        }
        self.commit_processing_config(config)
    }
    pub(in crate::core) fn neural_edit(&mut self, patch: NeuralPatch) -> Result<()> {
        let mut config = self.preferences.checkpoint();
        let target = &mut config.neural;
        macro_rules! apply {($($field:ident),*)=>{$(if let Some(v)=patch.$field {target.$field=v;})*};}
        apply!(
            speech_interpreter,
            separation_interpreter,
            worker,
            speech_manifest,
            separation_manifest,
            device,
            threads,
            speech_wet_mix,
            speech_attenuation_limit_db,
            speech_post_filter,
            separation_overlap
        );
        self.commit_processing_config(config)
    }
}
