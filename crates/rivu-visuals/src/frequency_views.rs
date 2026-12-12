//! GPU-backed analysis views consuming borrowed analysis frames.
//! Spectrum retains musical display bands; Spectrogram peak-pools complete FFT
//! bins into bounded logarithmic history rows. Time buckets follow physical plot
//! width without changing the configured audio-time span. Missing history stays
//! blank. Only accepted audio changes history; display ticks move retained tiles.
//! Configured spectrograms retain bounded CPU history even while not presented.

mod sampling;
mod spectrogram;
mod spectrum;

use crate::labels::paint_label;
use crate::palette::{PaletteLut, active_palette_lut};
use spectrogram::Spectrogram;
#[cfg(test)]
use spectrogram::{
    SPECTROGRAM_TILE_COLUMNS, history_column_count, history_columns_for_width,
    sample_spectrogram_column,
};
#[cfg(test)]
use spectrum::{
    MAX_SPECTRUM_BARS, advance_envelope, group_bands, shape_y, smooth_release, smoothing_decay,
    spectrum_bar_count,
};
use spectrum::{Spectrum, note_label};

use crate::VisualLabels;
use crate::VisualParameters;

#[cfg(test)]
use gpui::GpuFrame;
use gpui::{
    AnyElement, Bounds, Pixels, SharedString, canvas, div, fill, point, prelude::*, px, rgb, size,
};
use std::{cell::RefCell, collections::HashMap, rc::Rc, sync::Arc, time::Duration};

use rivu_analysis::AnalysisFrame;
use rivu_format::config::{AnalysisWindow, VisualizationSignal};
#[cfg(test)]
use rivu_format::config::{SpectrumBarLayout, SpectrumStyle, VisualizationPalette};

#[derive(Clone, Copy)]
struct HeatSample {
    left: usize,
    right: usize,
    fraction: f32,
}

fn visual_canvas_has_room(size: gpui::Size<Pixels>) -> bool {
    size.width > px(64.0) && size.height > px(40.0)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrequencyKind {
    Spectrum,
    Spectrogram,
}

struct FrequencyState {
    enabled: bool,
    presentation_visible: bool,
    spectrum_palette_dirty: bool,
    last_analysis_sequence: Option<u64>,
    frequencies: Vec<f32>,
    sample_rate: u32,
    spectrogram_label_domain: Option<(f32, f32)>,
    spectrum_label_domain: Option<(f32, f32)>,
    material_budget_bytes: Option<u64>,
    latest_levels: Vec<f32>,
    display_time: Option<Duration>,
    visualization_background: u32,
    palette_lut: Rc<PaletteLut>,
    analysis_fft_size: u32,
    analysis_window: AnalysisWindow,
    visualization_signal: VisualizationSignal,
    analysis_rate_hz: u32,
    stream_generation: u64,
    source_generation: Option<u64>,
    source_sample_time: Option<Duration>,
    sample_time_offset: Duration,
    latest_sample_time: Option<Duration>,
    error: Option<String>,
    last_paint_error: Option<String>,
    spectrum: Spectrum,
    spectrogram: Spectrogram,
}

#[derive(Clone)]
pub struct FrequencyViews {
    // GPUI prepaint/paint closures are 'static. Share the UI-thread state rather
    // than copying the full history into each panel's render closure.
    data: Rc<RefCell<FrequencyState>>,
}

impl Default for FrequencyViews {
    fn default() -> Self {
        Self::new()
    }
}

impl FrequencyViews {
    pub fn new() -> Self {
        let config = VisualParameters::default();
        Self {
            data: Rc::new(RefCell::new(FrequencyState {
                enabled: true,
                presentation_visible: true,
                spectrum_palette_dirty: false,
                last_analysis_sequence: None,
                frequencies: Vec::new(),
                sample_rate: 0,
                spectrogram_label_domain: None,
                spectrum_label_domain: None,
                material_budget_bytes: None,
                latest_levels: Vec::new(),
                display_time: None,
                palette_lut: active_palette_lut(config.visualization_palette),
                visualization_background: config.visualization_background.rgb(),
                analysis_fft_size: config.analysis_fft_size,
                analysis_window: config.analysis_window,
                visualization_signal: config.visualization_signal,
                analysis_rate_hz: config.analysis_rate_hz,
                stream_generation: 0,
                source_generation: None,
                source_sample_time: None,
                sample_time_offset: Duration::ZERO,
                latest_sample_time: None,
                error: None,
                last_paint_error: None,
                spectrum: Spectrum::new(&config),
                spectrogram: Spectrogram::new(&config),
            })),
        }
    }

    /// Suspend analysis and release working data, retaining the last drawable
    /// publications until fresh output is ready or explicitly invalidated.
    pub fn set_enabled(&mut self, enabled: bool) {
        let mut data = self.data.borrow_mut();
        if data.enabled == enabled {
            return;
        }
        data.enabled = enabled;
        if enabled {
            return;
        }
        data.release_history();
        data.spectrogram.panel_sizes = HashMap::new();
        data.frequencies = Vec::new();
        data.sample_rate = 0;
        data.latest_levels = Vec::new();
        data.release_spectrum();
        data.last_analysis_sequence = None;
        data.error = None;
        data.last_paint_error = None;
        data.source_generation = None;
        data.stream_generation = data.stream_generation.wrapping_add(1);
    }

    /// Clear both retained output and analysis state at a semantic boundary.
    pub fn clear_presentation(&mut self) {
        let enabled = self.data.borrow().enabled;
        self.set_enabled(false);
        let mut data = self.data.borrow_mut();
        data.spectrum.presentations = HashMap::new();
        data.spectrogram.presentations = HashMap::new();
        data.enabled = enabled;
        data.spectrum.top_db = 0.0;
        data.refresh_db_labels();
    }

    /// Invalidate live signal output without revoking the continuous audio history.
    pub fn invalidate_signal(&mut self) {
        let mut data = self.data.borrow_mut();
        data.latest_levels.clear();
        data.spectrum.peaks.clear();
        data.spectrum.peak_deadlines.clear();
        data.spectrum.bar_levels.clear();
        data.spectrum.bar_deadlines.clear();
        data.spectrum.smoothed_levels.clear();
        data.spectrum.mappings.clear();
        data.spectrum.presentations.clear();
        data.spectrum.envelope_initialized = false;
        data.spectrum.last_update = None;
        data.spectrum.top_db = 0.0;
        data.refresh_db_labels();
    }

    /// Presentation suspension keeps sampling dimensions and bounded CPU history.
    pub fn set_presentation_visible(&mut self, visible: bool) {
        let mut data = self.data.borrow_mut();
        if visible && !data.presentation_visible && data.spectrogram.latest_sample_time.is_some() {
            data.display_time = data.spectrogram.latest_sample_time;
            data.refresh_frequency_labels();
        }
        data.presentation_visible = visible;
    }
    pub fn configure(&mut self, config: &VisualParameters) -> bool {
        let mut data = self.data.borrow_mut();
        data.material_budget_bytes
            .get_or_insert(config.gpu_material_budget_bytes());
        let spectrum_db_range = config.spectrum_db_range();
        let spectrogram_db_range = config.spectrogram_db_range();
        let palette_changed = data.palette_lut.palette != config.visualization_palette;
        let history_missing =
            data.enabled && data.spectrogram.collecting && data.spectrogram.history_columns == 0;
        let background_changed =
            data.visualization_background != config.visualization_background.rgb();
        let spectrum_appearance_changed = palette_changed || background_changed;
        let spectrum_changed = data.spectrum.db_range != spectrum_db_range
            || data.spectrum.bar_layout != config.spectrum_bar_layout
            || data.spectrum.style != config.spectrum_style
            || data.spectrum.gap != config.spectrum_gap
            || data.spectrum.show_peaks != config.spectrum_peaks
            || data.spectrum.peak_hold_ms != config.spectrum_peak_hold_ms
            || data.spectrum.peak_gravity != config.spectrum_peak_gravity
            || data.spectrum.bar_hold_ms != config.spectrum_bar_hold_ms
            || data.spectrum.bar_gravity != config.spectrum_bar_gravity
            || data.spectrum.smoothing_ms != config.spectrum_smoothing_ms
            || data.spectrum.interpolate != config.spectrum_interpolate;
        let analysis_changed = data.analysis_fft_size != config.analysis_fft_size
            || data.analysis_window != config.analysis_window
            || data.visualization_signal != config.visualization_signal;
        let heat_changed = data.spectrogram.db_range != spectrogram_db_range
            || data.spectrogram.interpolate != config.spectrogram_interpolate;
        let history_span_changed =
            data.spectrogram.history_seconds != config.spectrogram_history_seconds;
        let history_changed = history_missing
            || history_span_changed
            || data.analysis_rate_hz != config.analysis_rate_hz;
        let changed = spectrum_appearance_changed
            || spectrum_changed
            || analysis_changed
            || heat_changed
            || history_changed;
        if !changed {
            return false;
        }
        if background_changed || spectrum_changed || analysis_changed {
            data.spectrum.presentations.clear();
        }
        // Scheduling/capacity changes and missing working history do not revoke
        // compatible retained output while a replacement is being prepared.
        if background_changed || heat_changed || history_span_changed || analysis_changed {
            data.spectrogram.presentations.clear();
        }
        if palette_changed {
            data.palette_lut = active_palette_lut(config.visualization_palette);
        }
        data.visualization_background = config.visualization_background.rgb();
        data.spectrum.db_range = spectrum_db_range;
        data.spectrum.bar_layout = config.spectrum_bar_layout;
        data.spectrum.style = config.spectrum_style;
        data.spectrum.gap = config.spectrum_gap;
        data.spectrum.show_peaks = config.spectrum_peaks;
        data.spectrum.peak_hold_ms = config.spectrum_peak_hold_ms;
        data.spectrum.peak_gravity = config.spectrum_peak_gravity;
        data.spectrum.bar_hold_ms = config.spectrum_bar_hold_ms;
        data.spectrum.bar_gravity = config.spectrum_bar_gravity;
        data.spectrum.smoothing_ms = config.spectrum_smoothing_ms;
        data.spectrum.interpolate = config.spectrum_interpolate;
        data.spectrogram.interpolate = config.spectrogram_interpolate;
        data.analysis_fft_size = config.analysis_fft_size;
        data.analysis_window = config.analysis_window;
        data.visualization_signal = config.visualization_signal;
        data.spectrogram.db_range = spectrogram_db_range;
        data.spectrogram.history_seconds = config.spectrogram_history_seconds;
        data.analysis_rate_hz = config.analysis_rate_hz;
        if data.enabled && data.spectrogram.collecting && history_changed {
            // Use the measured panel width before any lossy frequency-row
            // resampling, not a temporary history_seconds * Hz capacity.
            data.finish_prepaint();
        }
        if analysis_changed {
            // Explicit FFT/window/signal selection changes invalidate the meaning
            // of retained history; ordinary source/rate/seek changes do not.
            data.clear_history();
            data.latest_levels.clear();
            data.spectrum.peaks.clear();
            data.spectrum.peak_deadlines.clear();
            data.spectrum.bar_levels.clear();
            data.spectrum.bar_deadlines.clear();
            data.spectrum.smoothed_levels.clear();
            data.spectrum.mappings.clear();
            data.last_analysis_sequence = None;
            data.spectrum.last_update = None;
            data.spectrum.envelope_initialized = false;
        } else if heat_changed {
            data.invalidate_spectrogram();
        }
        if palette_changed {
            data.spectrum_palette_dirty = !data.presentation_visible || !data.spectrum.visible;
        }
        if palette_changed && !data.presentation_visible {
            data.spectrogram.presentations.clear();
            data.invalidate_spectrogram();
        } else if palette_changed
            && !background_changed
            && !spectrum_changed
            && !analysis_changed
            && data.spectrum.visible
            && let Err(error) = data.recolor_spectrum()
        {
            data.error = Some(error);
            data.spectrum.presentations.clear();
        }
        if palette_changed && !data.spectrogram.presentation_visible {
            data.spectrogram.presentations.clear();
            data.invalidate_spectrogram();
        }
        if palette_changed
            && data.presentation_visible
            && data.spectrogram.presentation_visible
            && !analysis_changed
            && !heat_changed
            && !history_span_changed
        {
            // Reuse retained scalar fields, including suspended presentations.
            // Palette selection never invalidates analysis or resamples history.
            if let Err(error) = data.recolor_spectrogram() {
                data.error = Some(error);
                data.invalidate_spectrogram();
                data.spectrogram.presentations.clear();
            }
        }
        let levels = if data.spectrum.show_peaks {
            &data.spectrum.peaks
        } else {
            &data.latest_levels
        };
        data.spectrum.top_db = (levels.iter().copied().fold(0.0, f32::max) / 6.0).ceil() * 6.0;
        data.refresh_db_labels();
        true
    }

    /// Accept bounded CPU history without changing live envelopes, display time,
    /// or labels, creating GPU publications, or issuing presentation invalidations.
    pub fn collect(&mut self, frame: &AnalysisFrame) {
        let mut data = self.data.borrow_mut();
        // Full FFT history is independent of the musical-band payload. A
        // requested but unavailable FFT still advances accepted time so the
        // next available column cannot paint across the missing interval.
        if !data.enabled
            || (!(frame.spectrum_requested
                && !frame.spectrum_db.is_empty()
                && frame.spectrum_db.len() == frame.frequencies_hz.len())
                && !(data.spectrogram.collecting && frame.visualizer.demand.spectrogram))
            || !frame.settings.is_some_and(|settings| {
                settings.signal_compatible_with(rivu_analysis::AnalysisSettings {
                    fps: data.analysis_rate_hz,
                    fft_size: data.analysis_fft_size,
                    window: data.analysis_window,
                    signal: data.visualization_signal,
                })
            })
        {
            return;
        }
        let identity = (frame.sequence, frame.generation, frame.sample_time);
        if data.spectrogram.last_analysis == Some(identity) {
            return;
        }
        if data
            .source_sample_time
            .is_some_and(|last| frame.sample_time < last)
        {
            let previous = data.source_sample_time.unwrap();
            data.sample_time_offset += previous;
        }
        data.source_sample_time = Some(frame.sample_time);
        let time = frame.sample_time.saturating_add(data.sample_time_offset);
        data.spectrogram.last_analysis = Some(identity);
        data.spectrogram.sample_rate = frame.sample_rate;
        data.spectrogram.source_generation = Some(frame.generation);
        if data.spectrogram.collecting
            && frame.visualizer.demand.spectrogram
            && !frame.visualizer.spectrogram.is_empty()
        {
            data.push_fft_history(time, &frame.visualizer.spectrogram);
        }
        data.spectrogram.latest_sample_time = Some(time);
    }

    /// Present the staged frame without advancing the independently collected history.
    pub fn present(&mut self, frame: &AnalysisFrame, presentation_time: Duration) {
        let mut data = self.data.borrow_mut();
        if !data.enabled || (!data.spectrum.visible && !data.spectrogram.collecting) {
            return;
        }
        if !frame.settings.is_some_and(|settings| {
            settings.signal_compatible_with(rivu_analysis::AnalysisSettings {
                fps: data.analysis_rate_hz,
                fft_size: data.analysis_fft_size,
                window: data.analysis_window,
                signal: data.visualization_signal,
            })
        }) {
            data.latest_levels.clear();
            data.spectrum.peaks.clear();
            data.spectrum.peak_deadlines.clear();
            data.spectrum.bar_levels.clear();
            data.spectrum.bar_deadlines.clear();
            data.spectrum.smoothed_levels.clear();
            data.spectrum.mappings.clear();
            data.spectrum.presentations.clear();
            // Continuity loss revokes live Spectrum output, not compatible
            // historical Spectrogram buckets or their last publication.
            data.spectrum.envelope_initialized = false;
            data.last_analysis_sequence = None;
            data.spectrum.last_update = None;
            return;
        }
        if data.source_generation != Some(frame.generation) {
            data.source_generation = Some(frame.generation);
            data.spectrum.envelope_initialized = false;
            data.spectrum.last_update = None;
        }
        if !frame.spectrum_requested {
            if data.spectrogram.collecting && frame.visualizer.demand.spectrogram {
                data.latest_sample_time =
                    Some(frame.sample_time.saturating_add(data.sample_time_offset));
                data.display_time = Some(presentation_time.saturating_add(data.sample_time_offset));
                data.refresh_frequency_labels();
            }
            return;
        }
        if frame.spectrum_db.len() != frame.frequencies_hz.len() {
            data.report_error("Analysis frequency and level counts differ".into());
            return;
        }
        data.error = None;
        let sample_rate_changed = data.sample_rate != frame.sample_rate;
        data.sample_rate = frame.sample_rate;
        if sample_rate_changed || data.frequencies != frame.frequencies_hz {
            data.stream_generation = data.stream_generation.wrapping_add(1);
            data.latest_levels.clear();
            data.spectrum.envelope_initialized = false;
            data.frequencies.clone_from(&frame.frequencies_hz);
            data.spectrum.top_db = 0.0;
            data.spectrum.last_update = None;
            data.refresh_db_labels();
            if frame.spectrum_db.is_empty() {
                data.refresh_frequency_labels();
            }
        }
        if frame.spectrum_db.is_empty() {
            return;
        }
        let sample_time = frame.sample_time.saturating_add(data.sample_time_offset);
        let now = presentation_time.saturating_add(data.sample_time_offset);
        // Finish the old target's interval before accepting its replacement.
        // Input arriving on every display tick must not suppress release.
        if data.presentation_visible {
            data.advance_spectrum(now);
        }
        let new_input = data.last_analysis_sequence != Some(frame.sequence);
        data.latest_levels.clone_from(&frame.spectrum_db);
        data.last_analysis_sequence = Some(frame.sequence);
        data.latest_sample_time = Some(sample_time);
        data.display_time = Some(now);
        data.refresh_frequency_labels();
        if !data.presentation_visible || !data.spectrum.visible {
            return;
        }
        if !new_input && data.spectrum.envelope_initialized {
            return;
        }
        data.spectrum.last_update = Some(now);
        let mut output_changed = false;
        if !data.spectrum.envelope_initialized
            || data.spectrum.peaks.len() != frame.spectrum_db.len()
        {
            data.spectrum.peaks.clone_from(&frame.spectrum_db);
            data.spectrum.bar_levels.clone_from(&frame.spectrum_db);
            data.spectrum.smoothed_levels.clone_from(&frame.spectrum_db);
            let peak_deadline = now + Duration::from_millis(data.spectrum.peak_hold_ms as u64);
            let bar_deadline = now + Duration::from_millis(data.spectrum.bar_hold_ms as u64);
            data.spectrum.peak_deadlines.clear();
            data.spectrum
                .peak_deadlines
                .resize(frame.spectrum_db.len(), peak_deadline);
            data.spectrum.bar_deadlines.clear();
            data.spectrum
                .bar_deadlines
                .resize(frame.spectrum_db.len(), bar_deadline);
            data.spectrum.envelope_initialized = true;
            output_changed = true;
        }
        // Only accepted input may raise levels or renew hold deadlines.
        for index in 0..data.spectrum.peaks.len() {
            let before = data.display_level(index);
            let peak_before = finite_level(data.spectrum.peaks[index]);
            let value = finite_level(frame.spectrum_db[index]);
            if value >= data.spectrum.peaks[index] {
                data.spectrum.peaks[index] = value;
                data.spectrum.peak_deadlines[index] =
                    now + Duration::from_millis(data.spectrum.peak_hold_ms as u64);
            }
            if value >= data.spectrum.bar_levels[index] {
                data.spectrum.bar_levels[index] = value;
                data.spectrum.bar_deadlines[index] =
                    now + Duration::from_millis(data.spectrum.bar_hold_ms as u64);
            }
            data.spectrum.smoothed_levels[index] = data.spectrum.smoothed_levels[index].max(value);
            output_changed |= before != data.display_level(index)
                || (data.spectrum.show_peaks
                    && peak_before != finite_level(data.spectrum.peaks[index]));
        }
        if output_changed {
            data.spectrum.mark_output_changed();
        }
        let top_levels = if data.spectrum.show_peaks {
            &data.spectrum.peaks
        } else {
            &data.latest_levels
        };
        let top_db = (top_levels.iter().copied().fold(0.0, f32::max) / 6.0).ceil() * 6.0;
        if top_db != data.spectrum.top_db {
            data.spectrum.top_db = top_db;
            data.refresh_db_labels();
        }
    }

    /// Evolve retained display state without accepting or pooling analysis again.
    pub fn animate(&mut self, presentation_time: Duration) -> bool {
        let mut data = self.data.borrow_mut();
        if !data.enabled
            || !data.presentation_visible
            || (!data.spectrum.visible && !data.spectrogram.presentation_visible)
            || data.error.is_some()
        {
            return false;
        }
        let Some(latest) = data.latest_sample_time else {
            return false;
        };
        let now = presentation_time
            .saturating_add(data.sample_time_offset)
            .min(latest);
        let Some(previous) = data.display_time else {
            return false;
        };
        if now <= previous {
            return false;
        }
        data.display_time = Some(now);
        let mut changed = data.spectrogram.presentation_visible
            && data.spectrogram.collecting
            && data.spectrogram.len > 0;
        if !data.spectrum.visible || !data.spectrum.envelope_initialized {
            return changed;
        }
        changed |= data.advance_spectrum(now);
        let top_levels = if data.spectrum.show_peaks {
            &data.spectrum.peaks
        } else {
            &data.latest_levels
        };
        let top_db = (top_levels.iter().copied().fold(0.0, f32::max) / 6.0).ceil() * 6.0;
        if top_db != data.spectrum.top_db {
            data.spectrum.top_db = top_db;
            data.refresh_db_labels();
            changed = true;
        }
        changed
    }

    pub fn spectrum(
        &self,
        theme: &'static rivu_format::palette::Palette,
        i18n: &Arc<VisualLabels>,
        panel_id: u64,
        options: rivu_format::config::AudioVisualizerOptions,
        background_alpha: f32,
    ) -> AnyElement {
        self.view(
            theme,
            i18n,
            panel_id,
            FrequencyKind::Spectrum,
            options,
            background_alpha,
        )
    }

    pub fn spectrogram(
        &self,
        theme: &'static rivu_format::palette::Palette,
        i18n: &Arc<VisualLabels>,
        panel_id: u64,
        options: rivu_format::config::AudioVisualizerOptions,
    ) -> AnyElement {
        self.view(
            theme,
            i18n,
            panel_id,
            FrequencyKind::Spectrogram,
            options,
            1.0,
        )
    }
    pub fn retain_spectrogram_panels(&mut self, panel_ids: &[u64]) {
        let mut data = self.data.borrow_mut();
        // Retain configured panels, including inactive tabs. Their last measured
        // dimensions continue to bound collection until removed from the layout.
        data.spectrogram
            .panel_sizes
            .retain(|panel_id, _| panel_ids.contains(panel_id));
        data.spectrogram.collecting = !panel_ids.is_empty();
        if panel_ids.is_empty() {
            data.release_history();
        }
    }

    /// Visible panels may publish/animate; configured hidden panels only collect.
    pub fn set_spectrogram_visible(&mut self, visible: bool) -> bool {
        let mut data = self.data.borrow_mut();
        let restored = visible && !data.spectrogram.presentation_visible;
        data.spectrogram.presentation_visible = visible;
        if restored && data.spectrogram.latest_sample_time.is_some() {
            data.display_time = data.spectrogram.latest_sample_time;
            data.refresh_frequency_labels();
        }
        restored
    }

    pub fn set_spectrum_visible(&self, visible: bool) -> bool {
        let mut data = self.data.borrow_mut();
        let restored = visible && !data.spectrum.visible;
        if data.spectrum.visible != visible {
            data.spectrum.visible = visible;
            data.spectrum.envelope_initialized = false;
            data.spectrum.last_update = None;
            if !visible {
                data.release_spectrum();
            }
        }
        if visible && data.presentation_visible && data.spectrum_palette_dirty {
            data.spectrum_palette_dirty = false;
            if let Err(error) = data.recolor_spectrum() {
                data.error = Some(error);
                data.spectrum.presentations.clear();
            }
        }
        restored
    }

    pub fn retain_spectrum_panels(&mut self, panel_ids: &[u64]) {
        if panel_ids.is_empty() {
            self.data.borrow_mut().spectrum.mappings = HashMap::new();
            return;
        }
        self.data
            .borrow_mut()
            .spectrum
            .mappings
            .retain(|panel_id, _| panel_ids.contains(panel_id));
    }

    /// Keep publications for every layout panel, including inactive tabs.
    pub fn retain_presentation_panels(&mut self, spectrum_ids: &[u64], spectrogram_ids: &[u64]) {
        let mut data = self.data.borrow_mut();
        data.spectrum
            .presentations
            .retain(|panel_id, _| spectrum_ids.contains(panel_id));
        data.spectrogram
            .presentations
            .retain(|panel_id, _| spectrogram_ids.contains(panel_id));
    }

    // The root's first paint runs after every panel's prepaint. Size shared
    // history once here, never while individual panels are painting it.
    pub fn finish_prepaint(&self) -> bool {
        self.data.borrow_mut().finish_prepaint()
    }

    fn view(
        &self,
        theme: &'static rivu_format::palette::Palette,
        i18n: &Arc<VisualLabels>,
        panel_id: u64,
        mode: FrequencyKind,
        options: rivu_format::config::AudioVisualizerOptions,
        background_alpha: f32,
    ) -> AnyElement {
        let data = Rc::clone(&self.data);
        let message: Option<SharedString> = {
            let data = self.data.borrow();
            if data.error.is_some() || data.latest_levels.is_empty() {
                None
            } else {
                match mode {
                    FrequencyKind::Spectrum if data.spectrum_range().is_none() => {
                        Some(i18n.no_spectrum.clone())
                    }
                    FrequencyKind::Spectrogram if data.visible_range().is_none() => {
                        Some(i18n.no_spectrogram.clone())
                    }
                    _ => None,
                }
            }
        };
        let i18n = Arc::clone(i18n);
        let showing_status = message.is_some();
        let prepaint_data = Rc::clone(&data);
        let kind = match mode {
            FrequencyKind::Spectrum => "spectrum",
            FrequencyKind::Spectrogram => "spectrogram",
        };
        let background = rgb(self.data.borrow().visualization_background).alpha(background_alpha);
        gpui::container_query(move |available, window, _| {
            prepaint_data.borrow_mut().spectrogram.scale_factor = window.scale_factor();
            let panel = div()
                .id((kind, panel_id))
                .size_full()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .bg(background);
            if !prepaint_data.borrow_mut().prepaint_panel_with_labels(
                panel_id,
                mode,
                available,
                options.labels,
            ) {
                return panel.into_any_element();
            }
            panel
                .relative()
                .child(
                    canvas(
                        |_, _, _| (),
                        move |bounds, _, window, cx| {
                            let mut data = data.borrow_mut();
                            if !visual_canvas_has_room(bounds.size) {
                                return;
                            }
                            let result = if showing_status {
                                Ok(())
                            } else {
                                match mode {
                                    FrequencyKind::Spectrum => {
                                        data.paint_spectrum(panel_id, bounds, options, window, cx)
                                    }
                                    FrequencyKind::Spectrogram => data
                                        .paint_spectrogram(panel_id, bounds, options, window, cx),
                                }
                            };
                            let paint_error = result.err();
                            if data.last_paint_error != paint_error {
                                if let Some(error) = &paint_error {
                                    eprintln!("rivu visualization: {error}");
                                }
                                data.last_paint_error.clone_from(&paint_error);
                            }
                            if let Some(error) = paint_error.as_ref().or(data.error.as_ref()) {
                                window.paint_quad(fill(
                                    Bounds::new(bounds.origin, size(bounds.size.width, px(22.0))),
                                    rgb(theme.error_bg),
                                ));
                                paint_label(
                                    i18n.visual_error(error.as_str()).into(),
                                    point(bounds.left() + px(6.0), bounds.top() + px(3.0)),
                                    theme.error,
                                    window,
                                    cx,
                                );
                            }
                        },
                    )
                    .size_full(),
                )
                .children(message.map(|message| {
                    super::visualization_status(message)
                        .absolute()
                        .top_0()
                        .left_0()
                }))
                .into_any_element()
        })
        .into_any_element()
    }
}

impl FrequencyState {
    fn prepaint_panel_with_labels(
        &mut self,
        panel_id: u64,
        mode: FrequencyKind,
        available: gpui::Size<Pixels>,
        show_labels: bool,
    ) -> bool {
        if !self.enabled || !self.presentation_visible {
            return false;
        }
        let has_room = visual_canvas_has_room(available);
        if mode == FrequencyKind::Spectrogram {
            if has_room {
                let margin = axis_label_margin(show_labels, &self.spectrogram.frequency_labels);
                let scale = self.spectrogram.scale_factor;
                let width = (((available.width - px(margin + 8.0)) / px(1.0)) * scale)
                    .ceil()
                    .max(2.0) as usize;
                let height = (((available.height - px(12.0)) / px(1.0)) * scale)
                    .ceil()
                    .max(1.0) as usize;
                self.spectrogram
                    .panel_sizes
                    .insert(panel_id, (width, height));
            } else {
                self.spectrogram.panel_sizes.remove(&panel_id);
            }
        }
        has_room
    }

    fn refresh_frequency_labels(&mut self) {
        if let Some((_, _, low, high)) = self.visible_range()
            && self.spectrogram_label_domain != Some((low, high))
        {
            self.spectrogram_label_domain = Some((low, high));
            self.spectrogram.frequency_labels = [frequency_label(low), frequency_label(high)];
        }
        if let Some((_, _, low, high)) = self.spectrum_range()
            && self.spectrum_label_domain != Some((low, high))
        {
            self.spectrum_label_domain = Some((low, high));
            let labels = [note_label(low), note_label(high)];
            if self.spectrum.labels != labels {
                self.spectrum.labels = labels;
                self.spectrum.mark_output_changed();
            }
        }
    }

    fn report_error(&mut self, error: String) {
        if self.error.as_ref() != Some(&error) {
            eprintln!("rivu visualization: {error}");
            self.error = Some(error);
        }
    }
}

fn plot_bounds(plot: Bounds<Pixels>, normalized: Bounds<f32>) -> Bounds<Pixels> {
    Bounds::new(
        point(
            plot.left() + plot.size.width * normalized.origin.x,
            plot.top() + plot.size.height * normalized.origin.y,
        ),
        size(
            plot.size.width * normalized.size.width,
            plot.size.height * normalized.size.height,
        ),
    )
}

fn axis_frequency(low: f32, high: f32, fraction: f32, logarithmic: bool) -> f32 {
    if logarithmic {
        (low.ln() + (high.ln() - low.ln()) * fraction).exp()
    } else {
        low + (high - low) * fraction
    }
}

fn axis_label_margin(show_labels: bool, labels: &[SharedString]) -> f32 {
    if !show_labels {
        return 8.0;
    }
    let max_chars = labels.iter().map(|label| label.len()).max().unwrap_or(0) as f32;
    (max_chars * 7.0 + 8.0).max(32.0)
}

fn stop_color([red, green, blue]: [u8; 3]) -> u32 {
    (u32::from(red) << 16) | (u32::from(green) << 8) | u32::from(blue)
}

fn heat_sample(frequencies: &[f32], hz: f32, low: f32, high: f32) -> Option<HeatSample> {
    let first = frequencies.partition_point(|value| *value < low);
    let end = frequencies.partition_point(|value| *value <= high);
    if first >= end {
        return None;
    }
    let right = frequencies
        .partition_point(|value| *value < hz)
        .clamp(first, end - 1);
    let left = right.saturating_sub(1).max(first);
    let fraction = if left == right {
        0.0
    } else {
        ((hz.ln() - frequencies[left].ln()) / (frequencies[right].ln() - frequencies[left].ln()))
            .clamp(0.0, 1.0)
    };
    Some(HeatSample {
        left,
        right,
        fraction,
    })
}

#[cfg(test)]
fn sample_heat_level(
    frequencies: &[f32],
    levels: &[f32],
    hz: f32,
    low: f32,
    high: f32,
    interpolate: bool,
) -> f32 {
    let Some(sample) = heat_sample(frequencies, hz, low, high) else {
        return f32::NEG_INFINITY;
    };
    sample_heat_level_at(levels, sample, interpolate)
}

fn sample_heat_level_at(levels: &[f32], sample: HeatSample, interpolate: bool) -> f32 {
    if levels.len() <= sample.right {
        return f32::NEG_INFINITY;
    }
    let left_level = finite_level(levels[sample.left]);
    let right_level = finite_level(levels[sample.right]);
    if sample.left == sample.right || !interpolate {
        if !interpolate && sample.left != sample.right {
            return if sample.fraction <= 0.5 {
                left_level
            } else {
                right_level
            };
        }
        return right_level;
    }
    if !left_level.is_finite() {
        return right_level;
    }
    if !right_level.is_finite() {
        return left_level;
    }
    left_level + (right_level - left_level) * sample.fraction
}

fn clipped_range(
    frequencies: &[f32],
    sample_rate: u32,
    min: f32,
    max: f32,
) -> Option<(usize, usize, f32, f32)> {
    let low = min.max(*frequencies.first()?);
    let nyquist = if sample_rate == 0 {
        *frequencies.last()?
    } else {
        sample_rate as f32 * 0.5
    };
    let high = max.min(nyquist).min(*frequencies.last()?);
    if low >= high {
        return None;
    }
    let first = frequencies.partition_point(|hz| *hz < low);
    let end = frequencies.partition_point(|hz| *hz <= high);
    (first < end).then_some((first, end.saturating_sub(1), low, high))
}

fn finite_level(value: f32) -> f32 {
    if value.is_finite() {
        value
    } else {
        f32::NEG_INFINITY
    }
}

fn db_height(value: f32, top: f32, span: f32) -> f32 {
    ((finite_level(value) - (top - span)) / span).clamp(0.0, 1.0)
}

fn db_label(value: f32) -> SharedString {
    if value.abs() < 0.5 {
        "0 dB".into()
    } else {
        format!("{value:+.0} dB").into()
    }
}

fn frequency_label(frequency: f32) -> SharedString {
    if frequency >= 1000.0 {
        let khz = frequency / 1000.0;
        if (khz - khz.round()).abs() < 0.05 {
            format!("{khz:.0} kHz").into()
        } else {
            format!("{khz:.1} kHz").into()
        }
    } else {
        format!("{frequency:.0} Hz").into()
    }
}

#[cfg(test)]
impl FrequencyViews {
    fn configure_config(&mut self, config: &rivu_format::config::Config) -> bool {
        self.configure(&crate::VisualParameters::from(config))
    }
}
#[cfg(test)]
mod tests;
