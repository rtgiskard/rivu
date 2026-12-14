//! User-editable TOML settings, separate from the library database and GUI layout.
//!
//! The file has library, playback, interface, logging, visualizations, and audio
//! processing tables; `processing_graph` persists the node-local audio DAG and layout.
//! Interface contains theme and artwork; visualizations groups general defaults,
//! radial effects, reactive range overrides, and view-specific settings.
//! Missing fields use [`Config::default`]; unknown or misplaced fields and invalid
//! values are errors. `playback.repeat` accepts "off", "all", or "one". Omit
//! `playback.output_device` to use the system default. Paths are literal filesystem
//! paths, not shell input: no tilde or environment-variable expansion is performed.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

mod edit;
mod file;
pub mod material;
pub mod paths;
pub mod processing_graph;

#[cfg(test)]
mod tests;

pub use material::{MaterialChange, MaterialParameters, MaterialPreferences, MaterialPreset};
pub use processing_graph::ProcessingGraph;
pub use rivu_dsp::{denoise::DenoiseConfig, equalizer::config::EqualizerConfig};

/// Playback-only use of the selected source file's track peak tag.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayGainPeakPolicy {
    #[default]
    Off,
    PreventClipping,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NeuralDevice {
    #[default]
    Cpu,
    Cuda,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NeuralConfig {
    pub speech_interpreter: PathBuf,
    pub separation_interpreter: PathBuf,
    pub worker: PathBuf,
    pub speech_manifest: Option<PathBuf>,
    pub separation_manifest: Option<PathBuf>,
    pub device: NeuralDevice,
    pub threads: u8,
    pub speech_wet_mix: f32,
    pub speech_attenuation_limit_db: f32,
    pub speech_post_filter: bool,
    pub separation_overlap: f32,
}

impl Default for NeuralConfig {
    fn default() -> Self {
        Self {
            speech_interpreter: PathBuf::from("python3.11"),
            separation_interpreter: PathBuf::from("python3.12"),
            worker: PathBuf::from("tools/audio_processing/runtime/worker.py"),
            speech_manifest: None,
            separation_manifest: None,
            device: NeuralDevice::Cpu,
            threads: 1,
            speech_wet_mix: 1.0,
            speech_attenuation_limit_db: 80.0,
            speech_post_filter: false,
            separation_overlap: 0.75,
        }
    }
}

impl NeuralConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=8).contains(&self.threads),
            "neural.threads must be 1..8"
        );
        ensure!(
            self.speech_wet_mix.is_finite() && (0.0..=1.0).contains(&self.speech_wet_mix),
            "speech wet mix must be 0..1"
        );
        ensure!(
            self.speech_attenuation_limit_db.is_finite()
                && (0.0..=100.0).contains(&self.speech_attenuation_limit_db),
            "speech attenuation limit must be 0..100 dB"
        );
        ensure!(
            self.separation_overlap.is_finite() && (0.0..=0.875).contains(&self.separation_overlap),
            "separation overlap must be 0..0.875"
        );
        ensure!(
            !self.speech_interpreter.as_os_str().is_empty(),
            "neural.speech_interpreter must not be empty"
        );
        ensure!(
            !self.separation_interpreter.as_os_str().is_empty(),
            "neural.separation_interpreter must not be empty"
        );
        ensure!(
            !self.worker.as_os_str().is_empty(),
            "neural.worker must not be empty"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EqualizerPreset {
    pub name: String,
    pub config: EqualizerConfig,
}

fn default_equalizer_presets() -> Vec<EqualizerPreset> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct FactoryPresets {
        equalizer_presets: Vec<FactoryPreset>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct FactoryPreset {
        name: String,
        #[serde(default)]
        preamp_db: f64,
        #[serde(default)]
        output_gain_db: f64,
        #[serde(default)]
        bands: Vec<rivu_dsp::equalizer::config::EqBand>,
    }

    static PRESETS: std::sync::LazyLock<Vec<EqualizerPreset>> = std::sync::LazyLock::new(|| {
        let presets: FactoryPresets =
            toml::from_str(include_str!("../data/presets/equalizer.toml"))
                .expect("embedded EQ presets must be valid TOML");
        presets
            .equalizer_presets
            .into_iter()
            .map(|preset| {
                let config = EqualizerConfig {
                    enabled: true,
                    preamp_db: preset.preamp_db,
                    output_gain_db: preset.output_gain_db,
                    bands: preset.bands,
                };
                config.validate().expect("embedded EQ preset must be valid");
                EqualizerPreset {
                    name: preset.name,
                    config,
                }
            })
            .collect()
    });
    PRESETS.clone()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtworkStyle {
    Plain,
    Vinyl,
    Glass,
    Halo,
    Metal,
    Card,
    Duotone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtworkMode {
    Static,
    Rotating,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtworkDirection {
    Clockwise,
    Counterclockwise,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtworkOptions {
    pub style: ArtworkStyle,
    pub mode: ArtworkMode,
    pub direction: ArtworkDirection,
    pub period_seconds: f32,
}

macro_rules! config_options {
    ($options:ident { $($field:ident: $source:ident),* $(,)? }) => {
        config_options!(@impl $options, Config, { $($field: $source),* });
        config_options!(@impl $options, ConfigSettings, { $($field: $source),* });
    };
    (@impl $options:ident, $config:ident, { $($field:ident: $source:ident),* }) => {
        impl From<&$config> for $options {
            fn from(config: &$config) -> Self {
                Self { $($field: config.$source),* }
            }
        }
    };
}

config_options!(ArtworkOptions {
    style: artwork_style,
    mode: artwork_mode,
    direction: artwork_direction,
    period_seconds: artwork_period_seconds,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisualizationPalette {
    Inferno,
    Magma,
    Viridis,
    Cividis,
    Grayscale,
    Deadbeef,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioVisualizerStyle {
    Waveform,
    Spectrum,
    Spectrogram,
    Bars,
    Rings,
    BarsRings,
    StereoDensity,
    SpatialSpectrum,
    FractalBeams,
    FractalFlow,
    Oscilloscope,
    SpectralWaves,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioVisualizerOptions {
    pub style: AudioVisualizerStyle,
    pub reference_lines: bool,
    pub labels: bool,
    #[serde(default)]
    pub oscilloscope_overlay_channels: bool,
}

config_options!(AudioVisualizerOptions {
    style: default_visualizer_style,
    reference_lines: default_visualizer_reference_lines,
    labels: default_visualizer_labels,
    oscilloscope_overlay_channels: oscilloscope_overlay_channels,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpectrumStyle {
    Bars,
    Outline,
    Led,
    Line,
    Solid,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Debug,
    Info,
    #[default]
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalysisWindow {
    Hann,
    BlackmanHarris,
    None,
}

/// Shared visualization tap, always before master playback volume.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisualizationSignal {
    Before,
    #[default]
    After,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RgbColor(u32);

impl RgbColor {
    pub fn rgb(self) -> u32 {
        self.0
    }
}

impl std::str::FromStr for RgbColor {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        let hex = value
            .strip_prefix('#')
            .filter(|hex| hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .context("Color must use #RRGGBB notation")?;
        Ok(Self(u32::from_str_radix(hex, 16)?))
    }
}

impl TryFrom<String> for RgbColor {
    type Error = anyhow::Error;

    fn try_from(value: String) -> Result<Self> {
        value.parse()
    }
}

impl std::fmt::Display for RgbColor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "#{:06x}", self.0)
    }
}

impl From<RgbColor> for String {
    fn from(value: RgbColor) -> Self {
        value.to_string()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryColumn {
    Artist,
    Album,
    Duration,
    Codec,
    Bitrate,
}

impl LibraryColumn {
    pub const ALL: [Self; 5] = [
        Self::Artist,
        Self::Album,
        Self::Duration,
        Self::Codec,
        Self::Bitrate,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Artist => "Artist",
            Self::Album => "Album",
            Self::Duration => "Duration",
            Self::Codec => "Codec",
            Self::Bitrate => "Bitrate",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Artist => "artist",
            Self::Album => "album",
            Self::Duration => "duration",
            Self::Codec => "codec",
            Self::Bitrate => "bitrate",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LibraryColumns {
    pub artist: bool,
    pub album: bool,
    pub duration: bool,
    pub codec: bool,
    pub bitrate: bool,
}

impl Default for LibraryColumns {
    fn default() -> Self {
        Self {
            artist: false,
            album: false,
            duration: true,
            codec: true,
            bitrate: false,
        }
    }
}

impl LibraryColumns {
    pub fn enabled(self, column: LibraryColumn) -> bool {
        match column {
            LibraryColumn::Artist => self.artist,
            LibraryColumn::Album => self.album,
            LibraryColumn::Duration => self.duration,
            LibraryColumn::Codec => self.codec,
            LibraryColumn::Bitrate => self.bitrate,
        }
    }

    pub fn toggle(&mut self, column: LibraryColumn) {
        let enabled = match column {
            LibraryColumn::Artist => &mut self.artist,
            LibraryColumn::Album => &mut self.album,
            LibraryColumn::Duration => &mut self.duration,
            LibraryColumn::Codec => &mut self.codec,
            LibraryColumn::Bitrate => &mut self.bitrate,
        };
        *enabled = !*enabled;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum SpectrumBarLayout {
    Automatic { width: f32 },
    Fixed { count: u32 },
}

impl Default for SpectrumBarLayout {
    fn default() -> Self {
        Self::Automatic { width: 3.0 }
    }
}

pub const DEFAULT_QUERY_BATCH_SIZE: u32 = 64;
pub const DEFAULT_SCAN_MAX_DEPTH: u32 = 64;
const DEFAULT_UI_FONT: &str = "monospace";

// Keep the full disk/patch order and the cold settings field list in sync.
#[macro_export]
macro_rules! config_fields {
    ($callback:ident) => {
        $crate::config_fields!(@emit $callback [
            #[serde(skip_serializing_if = "Option::is_none")]
            pub output_device: Option<String>,
            pub volume: f32,
            pub shuffle: bool,
            pub repeat: RepeatMode,
        ]);
    };
    ($callback:ident, cold) => {
        $crate::config_fields!(@emit $callback []);
    };
    (@emit $callback:ident [$($live:tt)*]) => {
        $callback! {
        pub library_roots: Vec<PathBuf>,
        /// Maximum directory depth traversed from each requested scan start.
        pub scan_max_depth: u32,
        /// Minimum duration in seconds for newly admitted tracks; 0 disables filtering.
        pub scan_min_duration_seconds: u32,
        $($live)*
        pub play_count_threshold_percent: f64,
        /// Confirm GUI and TUI actions that replace a non-empty queue.
        pub confirm_queue_replace: bool,
        pub tray_enabled: bool,
        pub mpris_enabled: bool,
        pub log_level: LogLevel,
        pub log_to_file: bool,
        pub log_max_files: u32,
        /// Default number of rows fetched by GUI and TUI paginated views.
        pub query_batch_size: u32,
        /// Maximum encoded image bytes admitted per cover, in MiB.
        pub artwork_file_limit_mib: u32,
        /// Retained decoded real-cover frames per cover, in MiB.
        pub artwork_decode_budget_mib: u32,
        /// Shared GPU material-buffer admission budget, applied at GUI startup.
        pub gpu_material_budget_mib: u32,
        /// Per-window scene-filter texture budget in MiB, applied at runtime.
        pub gpu_filter_budget_mib: u32,
        /// Maximum nested scene-filter layers, applied at runtime.
        pub gpu_filter_max_depth: u32,
        pub library_columns: LibraryColumns,
        /// Startup presentation language: auto or a supported language tag.
        pub ui_language: String,
        /// Shared GUI and TUI color preset, independent of visualization colors.
        pub ui_theme: Theme,
        pub material: $crate::config::MaterialPreferences,
        /// UI font family; defaults to monospace, including empty saved values.
        pub ui_font: String,
        /// Base UI font size in points, independent of interface scaling.
        pub ui_font_size_pt: u32,
        pub ui_scale: f32,
        pub layout_snap_enabled: bool,
        /// Layout snap grid spacing in logical pixels before interface scaling.
        pub layout_snap_grid_px: u32,
        /// Enable audio visualizations and their analysis without changing playback.
        pub visualization_enabled: bool,
        pub visualization_signal: VisualizationSignal,
        pub analysis_rate_hz: u32,
        /// Animation request cap (0 follows display callbacks), at most 240 FPS.
        pub animation_fps: u16,
        pub visualization_background: RgbColor,
        pub visualization_palette: VisualizationPalette,
        pub spectrum_style: SpectrumStyle,
        pub analysis_fft_size: u32,
        pub analysis_window: AnalysisWindow,
        pub spectrum_interpolate: bool,
        pub spectrum_bar_layout: SpectrumBarLayout,
        pub spectrum_gap: f32,
        pub spectrum_peaks: bool,
        pub spectrum_peak_hold_ms: u32,
        /// Falling acceleration in dB/s²; zero snaps to the current level after hold.
        pub spectrum_peak_gravity: f32,
        pub spectrum_bar_hold_ms: u32,
        /// Falling acceleration in dB/s²; zero snaps to the current level after hold.
        pub spectrum_bar_gravity: f32,
        pub spectrum_smoothing_ms: u32,
        pub default_visualizer_style: AudioVisualizerStyle,
        pub default_visualizer_reference_lines: bool,
        pub default_visualizer_labels: bool,
        pub reactive_sensitivity: f32,
        pub radial_rotation_speed: f32,
        pub radial_bar_width: f32,
        pub radial_ring_opacity: f32,
        pub reactive_bloom_intensity: f32,
        pub radial_inner_diameter: f32,
        pub radial_fade_when_idle: bool,
        pub effect_primary_color: RgbColor,
        pub effect_secondary_color: RgbColor,

        pub spectrogram_interpolate: bool,
        pub waveform_seek_enabled: bool,
        /// Default display span inherited by visualizations without an override.
        pub visualization_db_range: f32,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub spectrum_db_range: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub spectrogram_db_range: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub reactive_db_range: Option<f32>,
        /// Maximum continuous audio history shown by Spectrogram.
        pub spectrogram_history_seconds: u32,
        pub waveform_cursor_color: RgbColor,
        pub waveform_glow: f32,
        pub waveform_rms_gain: f32,
        pub waveform_peak_gain: f32,
        pub waveform_peak_gamma: f32,
        pub oscilloscope_time_span_ms: f32,
        pub oscilloscope_gain: f32,
        pub oscilloscope_overlay_channels: bool,
        pub artwork_style: ArtworkStyle,
        pub artwork_mode: ArtworkMode,
        /// Positive finite seconds per full rotation, used for new artwork panels.
        pub artwork_period_seconds: f32,
        pub artwork_direction: ArtworkDirection,
        pub media_read_buffer_mib: u32,
        pub ffmpeg_enabled: bool,
        pub pipewire_auto_mix: bool,
        pub replaygain_enabled: bool,
        pub replaygain_peak_policy: $crate::config::ReplayGainPeakPolicy,
        pub processing_bypassed: bool,
        pub equalizer: $crate::config::EqualizerConfig,
        pub denoise: $crate::config::DenoiseConfig,
        pub neural: $crate::config::NeuralConfig,
        pub processing_graph: $crate::config::processing_graph::ProcessingGraph,
        pub equalizer_presets: Vec<$crate::config::EqualizerPreset>,
            }
    };
}

macro_rules! config_type {
    ($( $(#[$attr:meta])* pub $field:ident : $ty:ty, )*) => {
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct Config {
            $( $(#[$attr])* pub $field: $ty, )*
        }
    };
}
config_fields!(config_type);

macro_rules! config_settings_type {
    ($( $(#[$attr:meta])* pub $field:ident : $ty:ty, )*) => {
        /// Configuration settings independent of the live playback and output controls.
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct ConfigSettings {
            $( $(#[$attr])* pub $field: $ty, )*
        }

        impl From<Config> for ConfigSettings {
            fn from(config: Config) -> Self {
                Self { $( $field: config.$field, )* }
            }
        }

        impl From<&Config> for ConfigSettings {
            fn from(config: &Config) -> Self {
                Self { $( $field: Clone::clone(&config.$field), )* }
            }
        }

        impl ConfigSettings {
            pub fn matches_config(&self, config: &Config) -> bool {
                true $(&& self.$field == config.$field)*
            }

            /// Compose a full editing or persistence configuration with explicit live values.
            pub fn into_config(
                self,
                volume: f32,
                shuffle: bool,
                repeat: RepeatMode,
                output_device: Option<String>,
            ) -> Config {
                Config { $( $field: self.$field, )* volume, shuffle, repeat, output_device }
            }
        }
    };
}
config_fields!(config_settings_type, cold);

impl Default for ConfigSettings {
    fn default() -> Self {
        Config::default().into()
    }
}

impl ConfigSettings {
    pub fn gpu_material_budget_bytes(&self) -> u64 {
        material_budget_bytes(self.gpu_material_budget_mib)
    }
}

fn material_budget_bytes(mib: u32) -> u64 {
    u64::from(mib) * 1024 * 1024
}

impl Default for Config {
    fn default() -> Self {
        Self::default_with_equalizer_presets(default_equalizer_presets())
    }
}

impl Config {
    fn default_with_equalizer_presets(equalizer_presets: Vec<EqualizerPreset>) -> Self {
        Self {
            library_roots: Vec::new(),
            scan_max_depth: DEFAULT_SCAN_MAX_DEPTH,
            scan_min_duration_seconds: 0,
            output_device: None,
            volume: 0.7,
            shuffle: false,
            repeat: RepeatMode::Off,
            play_count_threshold_percent: 20.0,
            confirm_queue_replace: true,
            tray_enabled: true,
            mpris_enabled: true,
            log_level: LogLevel::Warning,
            log_to_file: false,
            log_max_files: 4,
            query_batch_size: DEFAULT_QUERY_BATCH_SIZE,
            artwork_file_limit_mib: 16,
            artwork_decode_budget_mib: 64,
            gpu_material_budget_mib: 64,
            gpu_filter_budget_mib: 128,
            gpu_filter_max_depth: 4,
            library_columns: LibraryColumns::default(),
            ui_language: "auto".to_owned(),
            ui_theme: Theme::default(),
            material: MaterialPreferences::default(),
            ui_font: DEFAULT_UI_FONT.to_owned(),
            ui_font_size_pt: 12,
            ui_scale: 1.0,
            layout_snap_enabled: true,
            layout_snap_grid_px: 16,
            visualization_enabled: true,
            visualization_signal: VisualizationSignal::After,
            analysis_rate_hz: 28,
            animation_fps: 0,
            visualization_background: RgbColor(0x08090c),
            visualization_palette: VisualizationPalette::Deadbeef,
            spectrum_style: SpectrumStyle::Solid,
            analysis_fft_size: 8192,
            analysis_window: AnalysisWindow::BlackmanHarris,
            spectrum_interpolate: false,
            spectrum_bar_layout: SpectrumBarLayout::default(),
            spectrum_gap: 1.0,
            spectrum_peaks: true,
            spectrum_peak_hold_ms: 400,
            spectrum_peak_gravity: 50.0,
            spectrum_bar_hold_ms: 0,
            spectrum_bar_gravity: 400.0,
            spectrum_smoothing_ms: 80,
            default_visualizer_style: AudioVisualizerStyle::BarsRings,
            default_visualizer_reference_lines: false,
            default_visualizer_labels: false,
            reactive_sensitivity: 1.5,
            radial_rotation_speed: 0.5,
            radial_bar_width: 0.6,
            radial_ring_opacity: 0.8,
            reactive_bloom_intensity: 0.5,
            radial_inner_diameter: 0.7,
            radial_fade_when_idle: false,
            effect_primary_color: RgbColor(0x7aa2f7),
            effect_secondary_color: RgbColor(0xbb9af7),

            spectrogram_interpolate: true,
            waveform_seek_enabled: true,
            visualization_db_range: 70.0,
            spectrum_db_range: None,
            spectrogram_db_range: None,
            reactive_db_range: None,
            spectrogram_history_seconds: 20,
            waveform_cursor_color: RgbColor(0x73daca),
            waveform_glow: 1.0,
            waveform_rms_gain: 0.94,
            waveform_peak_gain: 1.0,
            waveform_peak_gamma: 2.0,
            oscilloscope_time_span_ms: 20.0,
            oscilloscope_gain: 1.0,
            oscilloscope_overlay_channels: false,
            artwork_style: ArtworkStyle::Halo,
            artwork_mode: ArtworkMode::Rotating,
            artwork_period_seconds: 20.0,
            artwork_direction: ArtworkDirection::Clockwise,
            media_read_buffer_mib: 2,
            ffmpeg_enabled: false,
            pipewire_auto_mix: true,
            replaygain_enabled: false,
            replaygain_peak_policy: ReplayGainPeakPolicy::Off,
            processing_bypassed: false,
            equalizer: EqualizerConfig::default(),
            denoise: DenoiseConfig::default(),
            neural: NeuralConfig::default(),
            processing_graph: ProcessingGraph::default(),
            equalizer_presets,
        }
    }
}

impl Config {
    pub fn spectrum_db_range(&self) -> f32 {
        self.spectrum_db_range
            .unwrap_or(self.visualization_db_range)
    }

    pub fn spectrogram_db_range(&self) -> f32 {
        self.spectrogram_db_range
            .unwrap_or(self.visualization_db_range)
    }

    pub fn reactive_db_range(&self) -> f32 {
        self.reactive_db_range
            .unwrap_or(self.visualization_db_range)
    }

    pub fn gpu_material_budget_bytes(&self) -> u64 {
        material_budget_bytes(self.gpu_material_budget_mib)
    }

    /// Validate a candidate and normalize its configured library roots.
    pub fn into_validated(mut self) -> Result<ValidatedConfig> {
        self.library_roots = self.validate_settings()?;
        self.processing_graph.validate()?;
        Ok(ValidatedConfig(Arc::new(self)))
    }

    /// Apply a revision-checked edit, validating its graph before the other settings.
    pub fn with_processing_graph_edit(
        mut self,
        expected_revision: u64,
        edit: processing_graph::GraphEdit,
    ) -> Result<ValidatedConfig> {
        self.processing_graph = edit.apply(Cow::Owned(self.processing_graph), expected_revision)?;
        self.validate_settings()?;
        Ok(ValidatedConfig(Arc::new(self)))
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_settings()?;
        self.processing_graph.validate()
    }

    /// Validate editable settings and return normalized roots in configured order.
    /// Callers must separately reject graph replacement; decoding and saving use `validate`.
    pub fn validate_settings(&self) -> Result<Vec<PathBuf>> {
        self.equalizer.validate()?;
        self.denoise.validate()?;
        self.neural.validate()?;
        self.material.validate()?;
        ensure!(
            self.equalizer_presets.len() <= 64,
            "at most 64 equalizer presets are supported"
        );
        let mut preset_names = std::collections::HashSet::new();
        for preset in &self.equalizer_presets {
            ensure!(
                !preset.name.trim().is_empty() && preset.name.len() <= 128,
                "preset names must contain 1..128 bytes"
            );
            ensure!(
                preset_names.insert(&preset.name),
                "duplicate equalizer preset name"
            );
            preset.config.validate()?;
        }
        let roots = self
            .library_roots
            .iter()
            .map(|root| logical_path(root))
            .collect::<Result<Vec<_>>>()?;
        let mut ordered_roots: Vec<_> = roots.iter().collect();
        ordered_roots.sort_unstable();
        for pair in ordered_roots.windows(2) {
            ensure!(
                !pair[1].starts_with(pair[0]),
                "library.roots must not overlap: {} and {}",
                pair[0].display(),
                pair[1].display()
            );
        }
        ensure!(
            self.ui_language == "auto"
                || PRESENTATION_LANGUAGES
                    .iter()
                    .any(|(tag, _)| *tag == self.ui_language),
            "interface.language has an unsupported value: {}",
            self.ui_language
        );
        ensure!(
            self.scan_max_depth >= 1,
            "library.scan_max_depth must be at least 1; got {}",
            self.scan_max_depth
        );
        ensure!(
            self.volume.is_finite() && (0.0..=1.0).contains(&self.volume),
            "playback.volume_percent must be finite and between 0 and 100 (inclusive); got {}",
            f64::from(self.volume) * 100.
        );
        ensure!(
            self.play_count_threshold_percent.is_finite()
                && (0.0..100.0).contains(&self.play_count_threshold_percent),
            "playback.play_count_threshold_percent must be finite and at least 0.0 but less than 100.0; got {}",
            self.play_count_threshold_percent
        );
        ensure!(
            !self.ui_font.is_empty()
                && self.ui_font.len() <= 128
                && !self.ui_font.chars().any(char::is_control),
            "interface.font must be 1..128 UTF-8 bytes without control characters"
        );
        ensure!(
            (8..=18).contains(&self.ui_font_size_pt),
            "interface.font_size_pt must be between 8 and 18 pt (inclusive); got {}",
            self.ui_font_size_pt
        );
        ensure!(
            self.ui_scale.is_finite() && (0.75..=2.0).contains(&self.ui_scale),
            "interface.scale must be finite and between 0.75 and 2.0 (inclusive); got {}",
            self.ui_scale
        );
        ensure!(
            (1..=64).contains(&self.layout_snap_grid_px),
            "interface.layout_snap_grid_px must be between 1 and 64 (inclusive); got {}",
            self.layout_snap_grid_px
        );
        ensure!(
            matches!(self.media_read_buffer_mib, 1 | 2 | 4 | 8 | 16),
            "playback.media_read_buffer_mib must be one of 1, 2, 4, 8, or 16 MiB; got {}",
            self.media_read_buffer_mib
        );
        ensure!(
            (16..=1024).contains(&self.gpu_material_budget_mib),
            "interface.gpu_material_budget_mib must be between 16 and 1024 MiB"
        );
        ensure!(
            (1..=64).contains(&self.artwork_file_limit_mib),
            "interface.artwork_file_limit_mib must be between 1 and 64 MiB; got {}",
            self.artwork_file_limit_mib
        );
        ensure!(
            (16..=1024).contains(&self.gpu_filter_budget_mib),
            "interface.gpu_filter_budget_mib must be between 16 and 1024 MiB"
        );
        ensure!(
            (1..=4).contains(&self.gpu_filter_max_depth),
            "interface.gpu_filter_max_depth must be between 1 and 4"
        );
        ensure!(
            (1..=1024).contains(&self.artwork_decode_budget_mib),
            "interface.artwork_decode_budget_mib must be between 1 and 1024 MiB; got {}",
            self.artwork_decode_budget_mib
        );
        ensure!(
            (1..=128).contains(&self.log_max_files),
            "logging.max_log_files must be between 1 and 128; got {}",
            self.log_max_files
        );
        ensure!(
            (20..=MAX_QUERY_ROWS as u32).contains(&self.query_batch_size),
            "interface.query_batch_size must be between 20 and 256; got {}",
            self.query_batch_size
        );
        ensure!(
            (5..=60).contains(&self.analysis_rate_hz),
            "visualizations.general.analysis_rate_hz must be between 5 and 60 (inclusive); got {}",
            self.analysis_rate_hz
        );
        ensure!(
            self.animation_fps <= 240,
            "interface.animation_fps must be between 0 and 240"
        );
        for (name, range) in [
            (
                "visualizations.general.db_range",
                Some(self.visualization_db_range),
            ),
            ("visualizations.spectrum.db_range", self.spectrum_db_range),
            (
                "visualizations.spectrogram.db_range",
                self.spectrogram_db_range,
            ),
            ("visualizations.reactive.db_range", self.reactive_db_range),
        ] {
            if let Some(range) = range {
                ensure!(
                    range.is_finite() && (1.0..=160.0).contains(&range),
                    "{name} must be finite and between 1 and 160 dB; got {range}"
                );
            }
        }
        ensure!(
            matches!(
                self.analysis_fft_size,
                512 | 1024 | 2048 | 4096 | 8192 | 16384 | 32768
            ),
            "visualizations.general.analysis_fft_size must be a power of two from 512 to 32768"
        );
        match self.spectrum_bar_layout {
            SpectrumBarLayout::Automatic { width } => ensure!(
                width.is_finite() && (1.0..=20.0).contains(&width),
                "visualizations.spectrum.bar_layout.width must be finite and between 1 and 20 pixels"
            ),
            SpectrumBarLayout::Fixed { count } => ensure!(
                (1..=512).contains(&count),
                "visualizations.spectrum.bar_layout.count must be between 1 and 512"
            ),
        }
        ensure!(
            self.spectrum_gap.is_finite() && (0.0..=8.0).contains(&self.spectrum_gap),
            "visualizations.spectrum.gap must be between 0 and 8 pixels"
        );
        for (name, value, range) in [
            (
                "visualizations.reactive.sensitivity",
                self.reactive_sensitivity,
                0.0..=5.0,
            ),
            (
                "visualizations.radial.rotation_speed",
                self.radial_rotation_speed,
                0.0..=10.0,
            ),
            (
                "visualizations.radial.bar_width",
                self.radial_bar_width,
                0.0..=2.0,
            ),
            (
                "visualizations.radial.ring_opacity",
                self.radial_ring_opacity,
                0.0..=1.0,
            ),
            (
                "visualizations.reactive.bloom_intensity",
                self.reactive_bloom_intensity,
                0.0..=2.0,
            ),
            (
                "visualizations.radial.inner_diameter",
                self.radial_inner_diameter,
                0.0..=2.0,
            ),
        ] {
            ensure!(
                value.is_finite() && range.contains(&value),
                "{name} is outside its supported range; got {value}"
            );
        }
        for (name, hold) in [
            (
                "visualizations.spectrum.peak_hold_ms",
                self.spectrum_peak_hold_ms,
            ),
            (
                "visualizations.spectrum.bar_hold_ms",
                self.spectrum_bar_hold_ms,
            ),
        ] {
            ensure!(hold <= 2000, "{name} must be between 0 and 2000 ms");
        }
        for (name, gravity) in [
            (
                "visualizations.spectrum.peak_gravity",
                self.spectrum_peak_gravity,
            ),
            (
                "visualizations.spectrum.bar_gravity",
                self.spectrum_bar_gravity,
            ),
        ] {
            ensure!(
                gravity.is_finite() && (0.0..=500.0).contains(&gravity),
                "{name} must be between 0 and 500 dB/s²"
            );
        }
        ensure!(
            self.spectrum_smoothing_ms <= 1000,
            "visualizations.spectrum.smoothing_ms must be between 0 and 1000 ms"
        );
        ensure!(
            (1..=60).contains(&self.spectrogram_history_seconds),
            "visualizations.spectrogram.history_seconds must be between 1 and 60 seconds"
        );
        ensure!(
            self.waveform_glow.is_finite() && (0.0..=2.0).contains(&self.waveform_glow),
            "visualizations.waveform.glow must be between 0 and 2"
        );
        for (name, value, range) in [
            (
                "visualizations.waveform.rms_gain",
                self.waveform_rms_gain,
                0.0..=3.0,
            ),
            (
                "visualizations.waveform.peak_gain",
                self.waveform_peak_gain,
                0.0..=2.0,
            ),
            (
                "visualizations.waveform.peak_gamma",
                self.waveform_peak_gamma,
                0.25..=3.0,
            ),
            (
                "visualizations.oscilloscope.time_span_ms",
                self.oscilloscope_time_span_ms,
                1.0..=50.0,
            ),
            (
                "visualizations.oscilloscope.gain",
                self.oscilloscope_gain,
                0.1..=10.0,
            ),
        ] {
            ensure!(
                value.is_finite() && range.contains(&value),
                "{name} is outside its supported range; got {value}"
            );
        }
        ensure!(
            self.artwork_period_seconds.is_finite() && self.artwork_period_seconds > 0.0,
            "interface.artwork.period_seconds must be finite and greater than zero"
        );
        Ok(roots)
    }
}

/// An immutable configuration candidate that has passed settings and graph validation.
#[derive(Clone)]
pub struct ValidatedConfig(Arc<Config>);

impl ValidatedConfig {
    /// Parse and validate the current grouped TOML configuration.
    pub fn from_toml(contents: &str) -> Result<Self> {
        from_toml(contents).map(|config| Self(Arc::new(config)))
    }

    pub fn config(&self) -> &Arc<Config> {
        &self.0
    }

    /// Admit settings while reusing the proof for the unchanged processing graph.
    pub fn with_settings(&self, mut candidate: Config) -> Result<Self> {
        ensure!(
            candidate.processing_graph == self.0.processing_graph,
            "Processing graph changes require revision-checked ProcessingGraphEdit commands"
        );
        candidate.library_roots = candidate.validate_settings()?;
        Ok(Self(Arc::new(candidate)))
    }

    /// Patch TOML without revalidating this candidate. The original and the
    /// composed output still get checked against the current file contract.
    pub fn update_toml(&self, contents: &str, baseline: Option<&Config>) -> Result<String> {
        update_toml_impl(contents, baseline, &self.0, true)
    }
}

/// Current on-disk config schema; omitted versions use this contract directly.
pub const CONFIG_SCHEMA_VERSION: u32 = 2;
pub const MAX_QUERY_ROWS: usize = 256;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    #[default]
    RivuDark,
    TokyoNight,
    TokyoNightDay,
}

impl Theme {
    pub const ALL: [Self; 3] = [Self::RivuDark, Self::TokyoNight, Self::TokyoNightDay];

    pub fn label(self) -> &'static str {
        match self {
            Self::RivuDark => "Rivu Dark",
            Self::TokyoNight => "Tokyo Night",
            Self::TokyoNightDay => "Tokyo Night Day",
        }
    }
}

/// Supported presentation language tags and their native names.
pub const PRESENTATION_LANGUAGES: [(&str, &str); 6] = [
    ("en", "English"),
    ("zh", "简体中文"),
    ("ja", "日本語"),
    ("ko", "한국어"),
    ("es", "Español"),
    ("fr", "Français"),
];

/// Canonicalize supported configuration values; preserve unknown values so
/// configuration validation can reject them rather than silently changing intent.
pub fn normalize_language(language: &str) -> &str {
    if language.eq_ignore_ascii_case("auto") {
        return "auto";
    }
    for (hyphenated, underscored, canonical) in [("en-US", "en_US", "en"), ("zh-CN", "zh_CN", "zh")]
    {
        if language.eq_ignore_ascii_case(hyphenated) || language.eq_ignore_ascii_case(underscored) {
            return canonical;
        }
    }
    PRESENTATION_LANGUAGES
        .iter()
        .map(|(tag, _)| *tag)
        .find(|tag| tag.eq_ignore_ascii_case(language))
        .unwrap_or(language)
}

/// Normalize an absolute logical path without resolving symlinks or requiring it to exist.
pub fn logical_path(path: &Path) -> Result<PathBuf> {
    let normalized = if path.is_absolute() {
        PathBuf::with_capacity(path.as_os_str().len())
    } else {
        let mut directory = std::env::current_dir().context("resolve current directory")?;
        directory.reserve(path.as_os_str().len());
        directory
    };
    Ok(append_logical_components(normalized, path))
}

/// Resolve a playlist-style path against an already normalized absolute directory.
pub fn logical_path_from(parent: &Path, path: &Path) -> PathBuf {
    let mut base = PathBuf::with_capacity(
        path.as_os_str().len()
            + if path.is_absolute() {
                0
            } else {
                parent.as_os_str().len() + 1
            },
    );
    if !path.is_absolute() {
        base.push(parent);
    }
    append_logical_components(base, path)
}

fn append_logical_components(mut normalized: PathBuf, path: &Path) -> PathBuf {
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

/// Maximum UTF-8 TOML size accepted by readers, parsers, and serializers (4 MiB).
/// Settings and node-local graphs fit comfortably within this budget; media and
/// model contents belong in external files, not inline configuration.
pub const MAX_CONFIG_BYTES: usize = 4 * 1024 * 1024;

fn check_config_size(bytes: u64) -> io::Result<()> {
    if bytes > MAX_CONFIG_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("configuration exceeds {MAX_CONFIG_BYTES} byte limit"),
        ));
    }
    Ok(())
}

/// Read bounded UTF-8 TOML from an opened regular file, following symbolic links.
/// Missing files remain `NotFound` so callers can select defaults. Check both
/// descriptor metadata and up to limit + 1 bytes: a growing file cannot bypass
/// admission or cause an unbounded read. Parsing is left to [`from_toml`].
pub fn read_toml(path: &Path) -> io::Result<String> {
    let (file, metadata) = rivu_utils::regular_file::open_regular_file_with_metadata(path)?;
    check_config_size(metadata.len())?;
    let mut bytes = Vec::new();
    file.take((MAX_CONFIG_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    check_config_size(bytes.len() as u64)?;
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Parse and validate only the current grouped TOML contract. No file is read or written.
/// Rejects inputs above [`MAX_CONFIG_BYTES`] before parsing. The caller owns the
/// input allocation; use [`read_toml`] to bound filesystem reads as well.
pub fn from_toml(contents: &str) -> Result<Config> {
    config_from_document(parse_config_document(contents)?)
}

fn parse_config_document(contents: &str) -> Result<toml_edit::Document<&str>> {
    check_config_size(contents.len() as u64)?;
    let document = toml_edit::Document::parse(contents).context(
        "cannot establish configuration schema_version; check TOML syntax and version type",
    )?;
    // Read the version before current fields: a future format may use field
    // names or types that this decoder cannot interpret.
    #[derive(Deserialize)]
    struct SchemaMetadata {
        schema_version: Option<i64>,
    }
    // Project only metadata, rather than cloning/deserializing the whole tree
    // before rejecting a version that cannot use the current field contract.
    let mut metadata = toml_edit::DocumentMut::new();
    if let Some(version) = document.get("schema_version") {
        metadata.insert("schema_version", version.clone());
    }
    let metadata: SchemaMetadata = toml_edit::de::from_document(metadata).context(
        "cannot establish configuration schema_version; check TOML syntax and version type",
    )?;
    if let Some(version) = metadata.schema_version {
        ensure!(
            version == i64::from(CONFIG_SCHEMA_VERSION),
            "unsupported configuration schema_version {version}; expected {CONFIG_SCHEMA_VERSION}"
        );
    }
    Ok(document)
}

fn config_from_document<S: AsRef<str>>(
    document: impl Into<toml_edit::de::Deserializer<S>>,
) -> Result<Config> {
    let mut config = decode_config_document(document)?;
    config.library_roots = config.validate_settings()?;
    config.processing_graph.validate()?;
    Ok(config)
}

fn decode_config_document<S: AsRef<str>>(
    document: impl Into<toml_edit::de::Deserializer<S>>,
) -> Result<Config> {
    let file = file::FileConfig::deserialize(document.into())
        .context("cannot parse TOML configuration")?;
    let mut config = file.into_config();
    config.ui_language = normalize_language(&config.ui_language).to_owned();
    if config.ui_font.is_empty() {
        config.ui_font = DEFAULT_UI_FONT.to_owned();
    }
    Ok(config)
}

/// Validate a current configuration without filesystem side effects.
pub fn validate_toml(contents: &str) -> Result<()> {
    from_toml(contents).map(|_| ())
}

/// Validate and serialize the current grouped TOML contract, including its version.
/// Rejects output above [`MAX_CONFIG_BYTES`] after serialization, before persistence.
pub fn to_toml(config: &Config) -> Result<String> {
    config.validate()?;
    let contents = toml::to_string_pretty(&file::FileConfigView::from(config))
        .context("cannot serialize configuration")?;
    check_config_size(contents.len() as u64)?;
    Ok(contents)
}

/// Apply effective configuration changes without rebuilding the original TOML.
/// An explicit baseline is the owner's last saved (possibly normalized) config;
/// otherwise the validated original supplies it. Empty input defaults that baseline.
/// Existing input and the final output retain the shared size and validation rules.
pub fn update_toml(contents: &str, baseline: Option<&Config>, config: &Config) -> Result<String> {
    update_toml_impl(contents, baseline, config, false)
}

fn update_toml_impl(
    contents: &str,
    baseline: Option<&Config>,
    config: &Config,
    candidate_is_validated: bool,
) -> Result<String> {
    let document = parse_config_document(contents)?;
    // Clone before into_mut materializes decoration: the original still borrows
    // raw input and represents comments as spans.
    let original = config_from_document(document.clone())?;
    let baseline = baseline.unwrap_or(&original);
    if !candidate_is_validated {
        config.validate()?;
    }
    let mut document = document.into_mut();
    let graph_patch = file::FileConfig::patch(document.as_table_mut(), baseline, config)
        .context("cannot update configuration")?;
    let contents = document.to_string();
    check_config_size(contents.len() as u64)?;
    // Validate the composed fields by consuming the edited tree, not reparsing
    // its text (or cloning the now-owned decoration for another decoder).
    let merged = decode_config_document(document)?;
    merged.validate_settings()?;
    if matches!(graph_patch, edit::Patch::Merged) {
        merged.processing_graph.validate()?;
    }
    Ok(contents)
}
