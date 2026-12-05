use rivu_dsp::equalizer::config::{ChannelTarget, EqBand, EqualizerConfig, FilterKind};
pub use rivu_format::config::processing_graph::{
    EqImplementation, GraphEdge, GraphEdit, GraphNode, GraphNodeKind, GraphPort, NoiseSelection,
    ProcessingGraph,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioExportFormat {
    Wav,
    Flac,
    Opus,
    Mp3,
}

impl AudioExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Wav => "wav",
            Self::Flac => "flac",
            Self::Opus => "opus",
            Self::Mp3 => "mp3",
        }
    }

    pub fn matches_path(self, path: &std::path::Path) -> bool {
        path.extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case(self.extension()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum AudioExportSource {
    Original {
        track_id: i64,
    },
    Graph {
        track_id: i64,
        target: GraphPort,
        revision: u64,
    },
    Frozen {
        id: u64,
        target: GraphPort,
    },
    Result {
        id: u64,
        output: ProcessingExportOutput,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessingExportOutput {
    Processed,
    Vocals,
    Accompaniment,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AudioExportEncoding {
    pub format: AudioExportFormat,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    /// WAV: 32 is floating point; 16/24 are integer. FLAC: 16/24 only.
    pub pcm_bits: u16,
    pub bitrate_kbps: u32,
    pub compression: u8,
}
impl Default for AudioExportEncoding {
    fn default() -> Self {
        Self {
            format: AudioExportFormat::Wav,
            sample_rate: None,
            channels: None,
            pcm_bits: 32,
            bitrate_kbps: 192,
            compression: 5,
        }
    }
}
impl AudioExportEncoding {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.sample_rate
                .is_none_or(|r| (8_000..=192_000).contains(&r)),
            "Export sample rate must be 8000..192000 Hz"
        );
        anyhow::ensure!(
            self.channels.is_none_or(|c| matches!(c, 1 | 2)),
            "Export channel conversion supports mono or stereo"
        );
        anyhow::ensure!(
            matches!(self.pcm_bits, 16 | 24 | 32),
            "Export PCM precision must be 16, 24 or 32 bits"
        );
        anyhow::ensure!(
            self.format != AudioExportFormat::Flac || self.pcm_bits != 32,
            "FLAC requires 16 or 24 bit integer PCM"
        );
        anyhow::ensure!(self.compression <= 8, "FLAC compression must be 0..8");
        anyhow::ensure!(
            (6..=512).contains(&self.bitrate_kbps),
            "Export bitrate must be 6..512 kbit/s"
        );
        if self.format == AudioExportFormat::Mp3 {
            anyhow::ensure!(
                [
                    32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 192, 224, 256, 320
                ]
                .contains(&self.bitrate_kbps),
                "MP3 requires a supported constant bitrate (32..320 kbit/s)"
            );
        }
        anyhow::ensure!(
            self.format != AudioExportFormat::Opus || self.bitrate_kbps <= 510,
            "Opus bitrate must be 6..510 kbit/s"
        );
        Ok(())
    }
    /// Validate the actual encoder input after explicit rate/layout conversion.
    pub fn validate_stream(&self, rate: u32, channels: u16) -> anyhow::Result<()> {
        self.validate()?;
        anyhow::ensure!(
            rate > 0 && rate <= i32::MAX as u32 && (1..=32).contains(&channels),
            "Invalid export stream format"
        );
        if matches!(
            self.format,
            AudioExportFormat::Opus | AudioExportFormat::Mp3
        ) {
            anyhow::ensure!(
                channels <= 2,
                "Opus/MP3 export requires an explicit mono/stereo conversion for multichannel sources"
            );
        }
        if self.format == AudioExportFormat::Opus {
            anyhow::ensure!(
                rate == 48_000,
                "Opus export requires 48000 Hz; explicitly select 48000 Hz conversion"
            );
        }
        if self.format == AudioExportFormat::Mp3 {
            anyhow::ensure!(
                [
                    8_000, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000
                ]
                .contains(&rate),
                "MP3 does not support this sample rate; explicitly select a supported conversion rate"
            );
            anyhow::ensure!(
                if rate >= 32_000 {
                    self.bitrate_kbps != 144
                } else {
                    self.bitrate_kbps <= 160
                },
                "MP3 bitrate is unsupported at this sample rate; choose an explicit compatible bitrate"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioExportRequest {
    pub source: AudioExportSource,
    pub path: PathBuf,
    #[serde(default)]
    pub encoding: AudioExportEncoding,
    #[serde(default)]
    pub monitor_eq: Option<EqualizerConfig>,
}

/// Immediate processing controls, resolved against Core's settings at execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessingToggle {
    Bypass,
    Hum,
    Impulse,
    SpeechPostFilter,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphExecutionMode {
    #[default]
    Auto,
    Offline,
    Realtime,
    Hybrid,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum EqBandEdit {
    Enabled(bool),
    Solo(bool),
    Kind(FilterKind),
    FrequencyHz(f64),
    GainDb(f64),
    Q(f64),
    ShelfSlope(f64),
    Stages(u8),
    Channels(ChannelTarget),
    Position { frequency_hz: f64, gain_db: f64 },
    FrequencySteps { steps: i32, maximum_hz: f64 },
    GainSteps(i32),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum EqualizerEdit {
    Enabled(bool),
    PreampDb(f64),
    OutputGainDb(f64),
    Band {
        index: usize,
        band: EqBand,
    },
    BandField {
        index: usize,
        field: EqBandEdit,
    },
    AddBand {
        band: EqBand,
    },
    AddBands {
        count: usize,
    },
    RemoveBand {
        index: usize,
    },
    Replace {
        config: EqualizerConfig,
    },
    SavePreset {
        name: String,
        #[serde(default)]
        overwrite: bool,
    },
    LoadPreset {
        name: String,
    },
    DeletePreset {
        name: String,
    },
    ImportPreset {
        path: PathBuf,
        name: String,
        #[serde(default)]
        overwrite: bool,
    },
    ExportPreset {
        path: PathBuf,
        name: String,
    },
    ResizeBands {
        count: usize,
    },
}

impl EqualizerEdit {
    /// Apply monitor/node-independent parameter edits to a caller-owned candidate.
    /// Returns owner-only preset operations untouched. The caller validates
    /// and commits the whole candidate atomically; errors must discard it.
    pub fn apply_config(
        self,
        config: &mut EqualizerConfig,
        sample_rate: Option<u32>,
    ) -> anyhow::Result<Option<Self>> {
        use EqualizerEdit::*;
        use anyhow::{Context, ensure};
        match self {
            Enabled(value) => config.enabled = value,
            PreampDb(value) => config.preamp_db = value,
            OutputGainDb(value) => config.output_gain_db = value,
            Band { index, band } => {
                *config
                    .bands
                    .get_mut(index)
                    .context("Equalizer band no longer exists")? = band
            }
            BandField { index, field } => {
                let band = config
                    .bands
                    .get_mut(index)
                    .context("Equalizer band no longer exists")?;
                match field {
                    EqBandEdit::Enabled(v) => band.enabled = v,
                    EqBandEdit::Solo(v) => band.solo = v,
                    EqBandEdit::Kind(v) => {
                        band.kind = v;
                        band.stages = 1;
                    }
                    EqBandEdit::FrequencyHz(v) => band.frequency_hz = v,
                    EqBandEdit::GainDb(v) => band.gain_db = v,
                    EqBandEdit::Q(v) => band.q = v,
                    EqBandEdit::ShelfSlope(v) => band.shelf_slope = v,
                    EqBandEdit::Stages(v) => band.stages = v,
                    EqBandEdit::Channels(v) => band.channels = v,
                    EqBandEdit::Position {
                        frequency_hz,
                        gain_db,
                    } => {
                        band.frequency_hz = frequency_hz;
                        band.gain_db = gain_db;
                    }
                    EqBandEdit::FrequencySteps { steps, maximum_hz } => {
                        ensure!(
                            maximum_hz.is_finite() && maximum_hz >= 20.0,
                            "Invalid equalizer frequency bound"
                        );
                        let maximum_hz =
                            sample_rate
                                .filter(|rate| *rate > 0)
                                .map_or(maximum_hz, |rate| {
                                    maximum_hz.min(
                                        f64::from(rate)
                                            * rivu_dsp::equalizer::config::MAX_FREQUENCY_RATE_RATIO,
                                    )
                                });
                        ensure!(
                            maximum_hz >= 20.0,
                            "Current stream has no usable equalizer frequency range"
                        );
                        band.frequency_hz = (band.frequency_hz
                            * 2.0_f64.powf(f64::from(steps) / 12.0))
                        .clamp(20.0, maximum_hz);
                    }
                    EqBandEdit::GainSteps(steps) => {
                        band.gain_db = (band.gain_db + f64::from(steps) * 0.5).clamp(-24.0, 24.0)
                    }
                }
            }
            AddBand { band } => config.bands.push(band),
            AddBands { count } => {
                use rivu_dsp::equalizer::config::{EqBand, MAX_BANDS, MAX_FREQUENCY_RATE_RATIO};
                let bands = &mut config.bands;
                ensure!(count > 0, "Equalizer band count must be positive");
                ensure!(
                    count <= MAX_BANDS.saturating_sub(bands.len()),
                    "Equalizer supports at most {MAX_BANDS} bands"
                );
                let maximum_hz = sample_rate
                    .filter(|rate| *rate > 0)
                    .map_or(20_000.0, |rate| {
                        20_000.0_f64.min(f64::from(rate) * MAX_FREQUENCY_RATE_RATIO)
                    });
                ensure!(
                    maximum_hz >= 20.0,
                    "Current stream has no usable equalizer frequency range"
                );
                let minimum_log = 20.0_f64.ln();
                let maximum_log = maximum_hz.ln();
                bands.reserve(count);
                if bands.is_empty() {
                    for index in 0..count {
                        let fraction = (index as f64 + 0.5) / count as f64;
                        bands.push(EqBand {
                            frequency_hz: (minimum_log + fraction * (maximum_log - minimum_log))
                                .exp()
                                .clamp(20.0, maximum_hz),
                            ..Default::default()
                        });
                    }
                } else {
                    // Only placement anchors are clamped and sorted; old bands keep
                    // their order and every setting, including out-of-range Hz.
                    let mut anchors = [0.0; MAX_BANDS + 2];
                    let mut length = bands.len() + 2;
                    anchors[0] = minimum_log;
                    for (anchor, band) in anchors[1..length - 1].iter_mut().zip(bands.iter()) {
                        *anchor = band.frequency_hz.clamp(20.0, maximum_hz).ln();
                    }
                    anchors[length - 1] = maximum_log;
                    anchors[..length].sort_unstable_by(f64::total_cmp);
                    for _ in 0..count {
                        let mut largest_gap = 0;
                        for index in 1..length - 1 {
                            if anchors[index + 1] - anchors[index]
                                > anchors[largest_gap + 1] - anchors[largest_gap]
                            {
                                largest_gap = index;
                            }
                        }
                        let midpoint = (anchors[largest_gap] + anchors[largest_gap + 1]) * 0.5;
                        bands.push(EqBand {
                            frequency_hz: midpoint.exp().clamp(20.0, maximum_hz),
                            ..Default::default()
                        });
                        anchors.copy_within(largest_gap + 1..length, largest_gap + 2);
                        anchors[largest_gap + 1] = midpoint;
                        length += 1;
                    }
                }
            }
            ResizeBands { count } => {
                use rivu_dsp::equalizer::config::MAX_BANDS;
                ensure!(
                    count <= MAX_BANDS,
                    "Equalizer supports at most {MAX_BANDS} bands"
                );
                if count > config.bands.len() {
                    return AddBands {
                        count: count - config.bands.len(),
                    }
                    .apply_config(config, sample_rate);
                }
                config.bands.truncate(count);
            }
            RemoveBand { index } => {
                ensure!(
                    index < config.bands.len(),
                    "Equalizer band no longer exists"
                );
                config.bands.remove(index);
            }
            Replace { config: value } => *config = value,
            owner_edit => return Ok(Some(owner_edit)),
        }
        Ok(None)
    }
}

/// Select a prepared standalone model and, for Python, its provisioned runtime.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NeuralActivation {
    Speech {
        manifest: PathBuf,
        runtime: Option<NeuralRuntime>,
    },
    Separation {
        manifest: PathBuf,
        runtime: NeuralRuntime,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralRuntime {
    pub worker: PathBuf,
    pub interpreter: PathBuf,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NeuralPatch {
    pub speech_interpreter: Option<PathBuf>,
    pub separation_interpreter: Option<PathBuf>,
    pub worker: Option<PathBuf>,
    #[serde(default, deserialize_with = "manifest_patch")]
    pub speech_manifest: Option<Option<PathBuf>>,
    #[serde(default, deserialize_with = "manifest_patch")]
    pub separation_manifest: Option<Option<PathBuf>>,
    pub device: Option<rivu_format::config::NeuralDevice>,
    pub threads: Option<u8>,
    pub speech_wet_mix: Option<f32>,
    pub speech_attenuation_limit_db: Option<f32>,
    pub speech_post_filter: Option<bool>,
    pub separation_overlap: Option<f32>,
}

fn manifest_patch<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<PathBuf>>, D::Error> {
    if d.is_human_readable() {
        Option::<PathBuf>::deserialize(d).map(Some)
    } else {
        Option::<Option<PathBuf>>::deserialize(d)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DenoisePatch {
    pub mode: Option<rivu_dsp::denoise::DenoiseMode>,
    pub strength: Option<f32>,
    pub spectral_gain_floor_db: Option<f32>,
    pub attack_ms: Option<f32>,
    pub release_ms: Option<f32>,
    pub smoothing_bins: Option<usize>,
    pub transient_protection: Option<f32>,
    pub wet: Option<f32>,
    pub fft_size: Option<usize>,
    pub stationary_noise_dbfs: Option<f32>,
    pub hum_enabled: Option<bool>,
    pub hum_fundamental_hz: Option<f32>,
    pub hum_harmonics: Option<usize>,
    pub hum_q: Option<f32>,
    pub impulse_enabled: Option<bool>,
    pub impulse_max_width: Option<usize>,
    pub impulse_threshold: Option<f32>,
    pub impulse_floor_dbfs: Option<f32>,
    pub impulse_transient_protection: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessingOperation {
    Denoise,
    Speech,
    Separate,
    Graph,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessingPhase {
    Queued,
    Rendering,
    Processing,
    Complete,
    Cancelled,
    Failed,
}
impl ProcessingPhase {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Complete | Self::Cancelled | Self::Failed)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditionMode {
    Original,
    Denoised,
    Vocals,
    Accompaniment,
    Mix,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProcessingOutputs {
    pub denoised: bool,
    pub vocals: bool,
    pub accompaniment: bool,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcessingSettings {
    pub denoise: rivu_dsp::denoise::DenoiseConfig,
    pub neural: rivu_format::config::NeuralConfig,
    pub profile: Option<NoiseSelection>,
    #[serde(default)]
    pub graph: Option<ProcessingGraph>,
    #[serde(default)]
    pub graph_target: Option<GraphPort>,
    /// User intent; never overwritten by graph preparation.
    #[serde(default)]
    pub graph_requested_mode: Option<GraphExecutionMode>,
    /// Resolved execution mode, absent until a plan has been prepared.
    #[serde(default)]
    pub graph_mode: Option<GraphExecutionMode>,
    #[serde(default)]
    pub graph_boundary: Option<GraphPort>,
    /// Export settings with the destination resolved at admission.
    #[serde(default)]
    pub audio_export: Option<AudioExportRequest>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcessingTaskStatus {
    pub id: u64,
    pub track_id: i64,
    pub operation: ProcessingOperation,
    pub phase: ProcessingPhase,
    pub completed: u64,
    pub total: Option<u64>,
    pub error: Option<String>,
    pub outputs: Option<ProcessingOutputs>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub frames: Option<u64>,
    pub model_id: Option<String>,
    pub model_sha256: Option<String>,
    pub source_path: PathBuf,
    pub source_version: String,
    pub source_cue: Option<super::CueSegment>,
    pub settings: ProcessingSettings,
    #[serde(default)]
    pub graph_revision: Option<u64>,
    /// Frozen source graph identity, also retained by export receipts after eviction.
    pub graph_run_id: Option<u64>,
    /// The resource owner still retains that source graph for audition/export actions.
    /// Independent of the operation phase and presence of cached PCM outputs.
    pub graph_actions_available: bool,
    #[serde(default)]
    pub graph_outputs: Vec<GraphNodeOutput>,
    #[serde(default)]
    pub graph_exported_path: Option<PathBuf>,
    #[serde(default)]
    pub graph_nodes: Vec<GraphNodeStatus>,
    #[serde(default)]
    pub graph_plan: Option<GraphPlanInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GraphNodeStatus {
    pub node: u64,
    pub phase: ProcessingPhase,
    pub error: Option<String>,
    pub model_id: Option<String>,
    pub model_sha256: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GraphPlanInfo {
    pub estimated_state_bytes: u64,
    pub estimated_work_per_frame: u64,
    pub latency_frames: u64,
    pub tail_frames: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GraphNodeOutput {
    pub port: GraphPort,
    /// Full causal PCM retained for suffix execution, before timeline trimming.
    #[serde(default)]
    pub context: Option<GraphOutputContext>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GraphOutputContext {
    /// Source-relative frame represented by the first context frame.
    pub start_frame: i64,
}

#[cfg(test)]
mod equalizer_edit_tests {
    use super::*;

    #[test]
    fn node_parameter_edits_preserve_unedited_fields_and_reject_capacity_overflow() {
        let monitor = EqualizerConfig {
            enabled: true,
            preamp_db: -1.125,
            bands: vec![EqBand {
                frequency_hz: 731.25,
                gain_db: 2.625,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut node = monitor.clone();
        assert!(
            EqualizerEdit::BandField {
                index: 0,
                field: EqBandEdit::Position {
                    frequency_hz: 1523.875,
                    gain_db: -3.0625,
                }
            }
            .apply_config(&mut node, Some(48_000))
            .unwrap()
            .is_none()
        );
        assert!(
            EqualizerEdit::AddBands { count: 31 }
                .apply_config(&mut node, Some(48_000))
                .unwrap()
                .is_none()
        );
        assert_eq!(node.bands.len(), 32);
        assert_eq!(node.bands[0].frequency_hz, 1523.875);
        assert_eq!(node.bands[0].gain_db, -3.0625);
        assert_eq!(node.preamp_db, monitor.preamp_db);
        let full = node.clone();
        assert!(
            EqualizerEdit::AddBands { count: 1 }
                .apply_config(&mut node, Some(48_000))
                .is_err()
        );
        assert_eq!(node, full);
    }
}
