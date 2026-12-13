use crate::{
    AnalysisFrame, AnalysisSettings, DENSITY_SIDE, DensitySnapshot, DisplayDemand, PcmSnapshot,
    SpatialBin, SpatialSnapshot, SpectrumSnapshot, VisualizerDemand, VisualizerFrame,
};
use rivu_format::config::AnalysisWindow;
use rivu_protocol::pcm::{PcmHeader, PcmState};
use rustfft::{Fft, FftPlanner, num_complex::Complex32};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

mod snapshots;
mod spectrum;
#[cfg(test)]
use spectrum::musical_frequencies;

// One accumulation field plus three immutable publication slots. Three slots
// cover a GUI-held frame, the latest publication, and the next worker result.
const DENSITY_SNAPSHOT_COUNT: usize = 3;

// At FFT32768, three reusable slots retain at most 192 KiB of sample storage.
// Retained publications never cause this optional pool to grow.
const SPECTRUM_SNAPSHOT_COUNT: usize = 3;

// One slot each for window staging, transport staging and the next transform.
const SPATIAL_SNAPSHOT_COUNT: usize = 3;

// Each prepared analyzer owns at most 160 KiB of reusable PCM sample storage.
// Slow consumers omit optional PCM instead of growing this pool.
const PCM_SNAPSHOT_COUNT: usize = 5;
const PCM_SNAPSHOT_FRAMES: usize = 4096;

/// Lazy exponential decay keeps sample ingestion O(1), with bounded periodic
/// renormalization. Weights are normalized by accepted sample time (tau=0.5s).
struct DensityField {
    cells: Vec<f32>,
    snapshots: [Arc<Vec<f32>>; DENSITY_SNAPSHOT_COUNT],
    scale: f32,
    decay: f32,
    weight: f32,
}

impl DensityField {
    fn new(sample_rate: u32) -> Self {
        let decay = (-2.0 / sample_rate.max(1) as f32).exp();
        Self {
            cells: vec![0.0; DENSITY_SIDE * DENSITY_SIDE],
            snapshots: std::array::from_fn(|_| Arc::new(vec![0.0; DENSITY_SIDE * DENSITY_SIDE])),
            scale: 1.0,
            decay,
            weight: 1.0 - decay,
        }
    }

    fn clear(&mut self) {
        self.cells.fill(0.0);
        self.scale = 1.0;
    }

    fn push(&mut self, [left, right]: [f32; 2]) {
        self.scale *= self.decay;
        if self.scale < 0.5 {
            for cell in &mut self.cells {
                *cell *= self.scale;
            }
            self.scale = 1.0;
        }
        // Digital silence advances decay, but never draws a false center dot.
        if left == 0.0 && right == 0.0 {
            return;
        }
        let side = ((left - right) * 0.5).clamp(-1.0, 1.0);
        let mid = ((left + right) * 0.5).clamp(-1.0, 1.0);
        let last = (DENSITY_SIDE - 1) as f32;
        let x = ((side + 1.0) * 0.5 * last).round() as usize;
        let y = ((1.0 - mid) * 0.5 * last).round() as usize;
        self.cells[y * DENSITY_SIDE + x] += self.weight / self.scale;
    }

    fn snapshot(&mut self) -> DensitySnapshot {
        for slot in &mut self.snapshots {
            if let Some(cells) = Arc::get_mut(slot) {
                for (target, cell) in cells.iter_mut().zip(&self.cells) {
                    *target = cell * self.scale;
                }
                return DensitySnapshot::from_shared(Arc::clone(slot));
            }
        }
        // A slow consumer may retain every slot. Omit this optional payload
        // rather than allocate, block, or delay the base spectrum publication.
        DensitySnapshot::default()
    }
}

/// The full rolling window exists for all demand; FFT state is prepared only
/// when a frequency-domain consumer first needs it on this analyzer's timeline.
struct SpectrumAnalyzer {
    settings: AnalysisSettings,
    sample_rate: u32,
    spectrum: bool,
    fft: Option<Arc<dyn Fft<f32>>>,
    scratch: Vec<Complex32>,
    frequency: Vec<Complex32>,
    window: Vec<f32>,
    normalization: f32,
    power_normalization: f32,
    drive_bins: [(usize, usize); 3],
    frequencies: Vec<f32>,
    bands: Vec<(usize, usize)>,
    levels: Vec<f32>,
    rolling: Vec<[f32; 2]>,
    head: usize,
    filled: usize,
    generation: u64,
    metadata_dirty: bool,
    visualizer: VisualizerFrame,
    density: Option<DensityField>,
    pcm_snapshots: Option<[Arc<Vec<[f32; 2]>>; PCM_SNAPSHOT_COUNT]>,
    spectrogram_snapshots: Option<[Arc<Vec<f32>>; SPECTRUM_SNAPSHOT_COUNT]>,
    spatial_snapshots: Option<[Arc<Vec<SpatialBin>>; SPATIAL_SNAPSHOT_COUNT]>,
    // Unnormalized conjugate-pair power for band energy, also reusable by the spectrum.
    bin_powers: Vec<f32>,
}

impl SpectrumAnalyzer {
    fn new(settings: AnalysisSettings, sample_rate: u32, spectrum: bool) -> Self {
        let n = settings.fft_size as usize;
        let mut analyzer = Self {
            settings,
            sample_rate,
            spectrum,
            scratch: Vec::new(),
            frequency: Vec::new(),
            fft: None,
            window: Vec::new(),
            normalization: 0.0,
            power_normalization: 0.0,
            drive_bins: [(0, 0); 3],
            levels: Vec::new(),
            frequencies: Vec::new(),
            bands: Vec::new(),
            rolling: vec![[0.0; 2]; n],
            head: 0,
            filled: 0,
            generation: 0,
            metadata_dirty: true,
            visualizer: VisualizerFrame::default(),
            density: None,
            pcm_snapshots: None,
            spectrogram_snapshots: None,
            spatial_snapshots: None,
            bin_powers: Vec::new(),
        };
        if spectrum {
            analyzer.prepare_fft();
        }
        analyzer
    }

    #[cfg(test)]
    fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.clear_window();
    }

    fn clear_window(&mut self) {
        self.head = 0;
        self.filled = 0;
        if let Some(density) = &mut self.density {
            density.clear();
        }
        self.visualizer.density = DensitySnapshot::default();
        self.visualizer.spatial = SpatialSnapshot::default();
        self.visualizer.correlation = None;
        self.visualizer.balance = None;
        self.visualizer.side_ratio = None;
        self.visualizer.band_rms = [0.0; 3];
        self.visualizer.pcm = PcmSnapshot::default();
        self.visualizer.spectrogram = SpectrumSnapshot::default();
    }

    fn set_visualizer_demand(&mut self, demand: VisualizerDemand) {
        let cache_powers = demand.band_energy && (self.spectrum || demand.spectrogram);
        if demand == self.visualizer.demand && cache_powers == !self.bin_powers.is_empty() {
            return;
        }
        if demand.stereo_density {
            if self.density.is_none() {
                self.density = Some(DensityField::new(self.sample_rate));
            }
        } else {
            self.density = None;
            self.visualizer.density = DensitySnapshot::default();
            self.visualizer.correlation = None;
            self.visualizer.balance = None;
            self.visualizer.side_ratio = None;
        }
        if demand.spatial_spectrum {
            self.spatial_snapshots.get_or_insert_with(|| {
                std::array::from_fn(|_| Arc::new(Vec::with_capacity(self.rolling.len() / 2)))
            });
        } else {
            self.visualizer.spatial = SpatialSnapshot::default();
            self.spatial_snapshots = None;
        }
        if !demand.band_energy {
            self.visualizer.band_rms = [0.0; 3];
        }
        if demand.pcm {
            self.pcm_snapshots.get_or_insert_with(|| {
                std::array::from_fn(|_| {
                    Arc::new(vec![[0.0; 2]; self.rolling.len().min(PCM_SNAPSHOT_FRAMES)])
                })
            });
        } else {
            self.visualizer.pcm = PcmSnapshot::default();
            self.pcm_snapshots = None;
        }
        if cache_powers {
            self.bin_powers.resize(self.rolling.len() / 2, 0.0);
        } else {
            self.bin_powers = Vec::new();
        }
        self.set_spectrogram_demand(demand.spectrogram);
        self.visualizer.demand = demand;
    }

    fn set_spectrogram_demand(&mut self, demanded: bool) {
        if demanded {
            self.spectrogram_snapshots.get_or_insert_with(|| {
                std::array::from_fn(|_| Arc::new(vec![-140.0; self.rolling.len() / 2]))
            });
        } else {
            self.visualizer.spectrogram = SpectrumSnapshot::default();
            self.spectrogram_snapshots = None;
        }
    }

    fn push(&mut self, samples: [f32; 2]) {
        // Optional plots also guard folded channels: finite decoded PCM does
        // not guarantee finite results after channel-mixing arithmetic.
        let samples = if self.visualizer.demand == VisualizerDemand::default() {
            samples
        } else {
            samples.map(|value| if value.is_finite() { value } else { 0.0 })
        };
        if let Some(density) = &mut self.density {
            density.push(samples);
        }
        self.rolling[self.head] = samples;
        self.head = (self.head + 1) % self.rolling.len();
        self.filled = (self.filled + 1).min(self.rolling.len());
    }
}

/// Synchronous worker-owned DSP. No work is performed on display request threads.
/// PCM ingestion is independent of publication cadence and always visits every sample.
pub struct AnalysisEngine {
    analyzer: Option<SpectrumAnalyzer>,
    settings: AnalysisSettings,
    demand: DisplayDemand,
    state: PcmState,
    display_token: u64,
    generation: u64,
    expected: Option<(u64, u64)>,
    sample_time: Duration,
    fresh: bool,
    requested: bool,
    last_frame_at: Option<Instant>,
}
impl AnalysisEngine {
    pub fn new(settings: AnalysisSettings) -> Self {
        assert!(settings.is_valid());
        Self {
            analyzer: None,
            settings,
            demand: DisplayDemand::default(),
            state: PcmState::default(),
            display_token: 0,
            generation: 0,
            expected: None,
            sample_time: Duration::ZERO,
            fresh: false,
            requested: false,
            last_frame_at: None,
        }
    }

    /// Control updates invalidate before admitting any further PCM. Cadence-only
    /// changes preserve partial windows; capture restarts preserve signal continuity.
    pub fn configure(
        &mut self,
        settings: AnalysisSettings,
        demand: DisplayDemand,
        state: PcmState,
        display_token: u64,
        frame: &mut AnalysisFrame,
    ) {
        assert!(settings.is_valid());
        let semantic = !self.settings.signal_compatible_with(settings)
            || self.state.generation != state.generation
            || self.state.sample_rate != state.sample_rate;
        let capture = self.state.epoch != state.epoch
            || self.state.intent != state.intent
            || self.state.applied_intent != state.applied_intent
            || self.state.capture != state.capture
            || self.state.active != state.active
            || self.demand.enabled != demand.enabled;
        let revoked = display_token != self.display_token;
        if semantic {
            self.generation = self.generation.wrapping_add(1);
        }
        if semantic || capture {
            if let Some(analyzer) = &mut self.analyzer {
                analyzer.clear_window();
            }
            self.expected = None;
            self.fresh = false;
        }
        self.settings = settings;
        self.demand = demand;
        self.state = state;
        self.display_token = display_token;
        if let Some(analyzer) = &mut self.analyzer {
            analyzer.spectrum = demand.enabled && demand.spectrum;
            analyzer.set_visualizer_demand(if demand.enabled {
                demand.visualizer
            } else {
                VisualizerDemand::default()
            });
            if analyzer.settings.signal_compatible_with(settings) {
                analyzer.settings = settings;
            }
        }
        if semantic || capture || revoked {
            self.clear_frame(frame);
        }
        if !demand.enabled {
            self.requested = false;
        }
    }

    fn clear_frame(&mut self, frame: &mut AnalysisFrame) {
        if let Some(analyzer) = &mut self.analyzer {
            analyzer.metadata_dirty = true;
        }
        frame.sequence = frame.sequence.wrapping_add(1);
        frame.display_token = self.display_token;
        frame.audio_epoch = self.state.epoch;
        frame.audio_intent = self.state.intent;
        frame.generation = self.generation;
        frame.sample_rate = self.state.sample_rate;
        frame.sample_time = self.sample_time;
        frame.settings = None;
        frame.spectrum_requested = self.demand.enabled && self.demand.spectrum;
        frame.frequencies_hz.clear();
        frame.spectrum_db.clear();
        frame.rms_left = 0.0;
        frame.rms_right = 0.0;
        let demand = self.demand.visualizer;
        frame.visualizer = VisualizerFrame {
            demand,
            ..VisualizerFrame::default()
        };
    }

    /// Revoke a local capture without inventing a source discontinuity.
    pub fn restart_capture(&mut self, frame: &mut AnalysisFrame) {
        if let Some(analyzer) = &mut self.analyzer {
            analyzer.clear_window();
        }
        self.expected = None;
        self.fresh = false;
        self.requested = false;
        self.clear_frame(frame);
    }

    pub fn request_frame(&mut self) {
        self.requested |= self.demand.enabled;
    }

    /// Reject retired streams before touching rolling windows or density history.
    /// Samples must stay valid throughout ingestion; unpinned storage uses
    /// `ingest_checked` to validate payload observation before it commits.
    pub fn ingest(
        &mut self,
        header: PcmHeader,
        samples: impl ExactSizeIterator<Item = [f32; 2]>,
        frame: &mut AnalysisFrame,
    ) -> bool {
        self.ingest_checked(header, samples, || true, frame)
    }

    /// Observe unpinned samples and validate their source after the last load.
    /// A replaced payload clears all potentially contaminated rolling/density
    /// history before any sample time or fresh publication is committed.
    pub fn ingest_checked(
        &mut self,
        header: PcmHeader,
        samples: impl ExactSizeIterator<Item = [f32; 2]>,
        still_current: impl FnOnce() -> bool,
        frame: &mut AnalysisFrame,
    ) -> bool {
        let count = samples.len();
        if !self.demand.enabled || !self.state.accepts(header) || count == 0 {
            return false;
        }
        if self.expected.is_some_and(|(next_sequence, start)| {
            header.sequence < next_sequence.wrapping_sub(1) || header.start_frame < start
        }) {
            return false;
        }
        let discontinuity = header.gap
            || self.expected.is_some_and(|(sequence, start)| {
                (header.sequence != sequence && header.sequence.wrapping_add(1) != sequence)
                    || header.start_frame != start
            });
        if discontinuity {
            self.generation = self.generation.wrapping_add(1);
            if let Some(analyzer) = &mut self.analyzer {
                analyzer.clear_window();
            }
            self.fresh = false;
            self.clear_frame(frame);
        }
        let replan = self.analyzer.as_ref().is_none_or(|analyzer| {
            analyzer.sample_rate != header.sample_rate
                || !analyzer.settings.signal_compatible_with(self.settings)
        });
        if replan {
            self.analyzer = Some(SpectrumAnalyzer::new(
                self.settings,
                header.sample_rate,
                self.demand.spectrum,
            ));
        }
        let analyzer = self.analyzer.as_mut().unwrap();
        analyzer.settings = self.settings;
        analyzer.generation = self.generation;
        analyzer.set_visualizer_demand(self.demand.visualizer);
        for sample in samples {
            analyzer.push(sample);
        }
        if !still_current() {
            self.generation = self.generation.wrapping_add(1);
            self.restart_capture(frame);
            return false;
        }
        self.expected = Some((
            header.sequence.wrapping_add(1),
            header.start_frame.wrapping_add(count as u64),
        ));
        self.sample_time +=
            Duration::from_secs_f64(count as f64 / header.sample_rate.max(1) as f64);
        self.fresh = true;
        true
    }

    /// A timer exists only for a coalesced permit with a complete fresh window.
    pub fn publication_delay(&self, now: Instant) -> Option<Duration> {
        if !self.requested
            || !self.fresh
            || !self.state.active
            || !self.demand.enabled
            || !self
                .analyzer
                .as_ref()
                .is_some_and(|analyzer| analyzer.filled == analyzer.rolling.len())
        {
            return None;
        }
        let interval = Duration::from_secs_f64(1.0 / self.settings.fps as f64);
        Some(self.last_frame_at.map_or(Duration::ZERO, |last| {
            (last + interval).saturating_duration_since(now)
        }))
    }

    pub fn publish(&mut self, frame: &mut AnalysisFrame, now: Instant) -> bool {
        if self.publication_delay(now) != Some(Duration::ZERO) {
            return false;
        }
        self.requested = false;
        self.fresh = false;
        self.last_frame_at = Some(now);
        let analyzer = self.analyzer.as_mut().unwrap();
        // The accepted result replaces this frame. Release its previous slot
        // before choosing writable storage, even when other frames are pinned.
        frame.visualizer.spatial = SpatialSnapshot::default();
        let rms = analyzer.transform();
        analyzer.publish(frame, rms, self.sample_time);
        frame.display_token = self.display_token;
        frame.audio_epoch = self.state.epoch;
        frame.audio_intent = self.state.intent;
        true
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "engine_tests.rs"]
mod boundary_tests;
