//! Renders radial bars and rings with shared, bounded analysis state.
use crate::VisualLabels;
use crate::VisualParameters;
use crate::palette::mix_rgb;

use gpui::{
    AnyElement, App, Bounds, PathBuilder, Rgba, TextAlign, Window, canvas, div, point, prelude::*,
    px, rgb,
};
use rivu_analysis::{AnalysisFrame, AnalysisSettings};
use rivu_format::config::{
    AnalysisWindow, AudioVisualizerOptions, AudioVisualizerStyle, VisualizationSignal,
};
use rivu_protocol::model::PlaybackStatus;
use std::{
    cell::RefCell,
    f32::consts::PI,
    ops::Range,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

const FANCY_BANDS: usize = 32;
const SMOOTHING_MS: f32 = 60.0;
const MAX_RADIAL_AXIS: usize = 32768 / 2 + 1;

// All radial styles and panels consume the same <=32 groups. Keep only the
// current axis, including its exact float bits so NaNs do not rebuild forever.
#[derive(Default)]
struct RadialMapping {
    sample_rate: u32,
    fft_size: u32,
    frequencies: Vec<u32>,
    ranges: Vec<Range<usize>>,
}

impl RadialMapping {
    // None rejects an unusable axis; Some reports whether the display mapping changed.
    fn prepare(&mut self, sample_rate: u32, fft_size: u32, frequencies: &[f32]) -> Option<bool> {
        let low = 20.0_f32.max(*frequencies.first().unwrap_or(&20.0));
        let high = 20_000.0_f32
            .min(sample_rate as f32 * 0.5)
            .min(*frequencies.last().unwrap_or(&20_000.0));
        if frequencies.is_empty() || low >= high {
            return None;
        }
        if self.sample_rate == sample_rate
            && self.fft_size == fft_size
            && self.frequencies.len() == frequencies.len()
            && self
                .frequencies
                .iter()
                .zip(frequencies)
                .all(|(cached, frequency)| *cached == frequency.to_bits())
        {
            return Some(false);
        }
        self.sample_rate = sample_rate;
        self.fft_size = fft_size;
        self.frequencies.clear();
        // Backend axes fit this bound. An oversized axis keeps the old numeric
        // behavior, rebuilding the <=32 ranges rather than retaining that axis.
        if frequencies.len() <= MAX_RADIAL_AXIS {
            self.frequencies
                .extend(frequencies.iter().map(|frequency| frequency.to_bits()));
        }
        let mut changed = self.ranges.len() != FANCY_BANDS.min(frequencies.len());
        let count = FANCY_BANDS.min(frequencies.len());
        self.ranges.reserve(count.saturating_sub(self.ranges.len()));
        let log_low = low.ln();
        let log_span = high.ln() - log_low;
        for band in 0..count {
            let start = (log_low + log_span * band as f32 / count as f32).exp();
            let end = (log_low + log_span * (band + 1) as f32 / count as f32).exp();
            let first = frequencies.partition_point(|hz| *hz < start);
            let last = frequencies.partition_point(|hz| *hz < end);
            let end = last
                .max(first + usize::from(first < frequencies.len()))
                .min(frequencies.len());
            let range = first.min(end.saturating_sub(1))..end;
            changed |= self.ranges.get(band) != Some(&range);
            if let Some(cached) = self.ranges.get_mut(band) {
                *cached = range;
            } else {
                self.ranges.push(range);
            }
        }
        self.ranges.truncate(count);
        Some(changed)
    }
}
const TWO_PI: f32 = PI * 2.0;
const BAR_ROTATION_SCALE: f32 = 0.2;
// Bars rotate at 1/5 speed and the middle ring at 1/2 speed. Wrap only
// after whole turns for both, so scaling a wrapped phase stays continuous.
const ROTATION_PERIOD: f32 = TWO_PI * 10.0;
const IDLE_FADE_DURATION: Duration = Duration::from_secs(2);
const BAR_GLOW_PASSES: [(f32, f32, f32); 2] = [(0.05, 3.5, 0.18), (0.025, 2.0, 0.32)];

pub(super) struct RadialRenderer {
    data: Rc<RefCell<RadialState>>,
}

struct RadialState {
    guide_labels: Option<[gpui::SharedString; 3]>,
    background: u32,
    sensitivity: f32,
    rotation_speed: f32,
    bar_width: f32,
    ring_opacity: f32,
    bloom_intensity: f32,
    inner_diameter: f32,
    fade_when_idle: bool,
    primary_color: u32,
    secondary_color: u32,
    db_range: f32,
    visible: bool,
    displayed: Vec<f32>,
    targets: Vec<f32>,
    // Unmapped peaks for at most 32 bands; range edits need no new audio or FFT.
    levels_db: [f32; FANCY_BANDS],
    mapping: RadialMapping,
    last_sample_time: Option<Duration>,
    last_presentation_time: Option<Duration>,
    source_sample_rate: u32,
    source_generation: Option<u64>,
    fft_size: u32,
    window: AnalysisWindow,
    signal: VisualizationSignal,
    time: f32,
    fade_started: Option<Instant>,
}

impl RadialState {
    fn bar_rotation(&self) -> f32 {
        self.time * BAR_ROTATION_SCALE
    }
}
impl RadialRenderer {
    pub(super) fn new() -> Self {
        let config = VisualParameters::default();
        Self {
            data: Rc::new(RefCell::new(RadialState {
                guide_labels: None,
                background: config.visualization_background.rgb(),
                sensitivity: config.reactive_sensitivity,
                rotation_speed: config.radial_rotation_speed,
                bar_width: config.radial_bar_width,
                ring_opacity: config.radial_ring_opacity,
                bloom_intensity: config.reactive_bloom_intensity,
                inner_diameter: config.radial_inner_diameter,
                fade_when_idle: config.radial_fade_when_idle,
                primary_color: config.effect_primary_color.rgb(),
                secondary_color: config.effect_secondary_color.rgb(),
                db_range: config.reactive_db_range(),
                visible: true,
                displayed: Vec::with_capacity(FANCY_BANDS),
                targets: Vec::with_capacity(FANCY_BANDS),
                levels_db: [f32::NEG_INFINITY; FANCY_BANDS],
                mapping: RadialMapping::default(),
                last_sample_time: None,
                last_presentation_time: None,
                source_sample_rate: 0,
                source_generation: None,
                fft_size: config.analysis_fft_size,
                window: config.analysis_window,
                signal: config.visualization_signal,
                time: 0.0,
                fade_started: None,
            })),
        }
    }

    pub(super) fn configure(&mut self, config: &VisualParameters) -> bool {
        let mut data = self.data.borrow_mut();
        let db_range = config.reactive_db_range();
        let incompatible = data.fft_size != config.analysis_fft_size
            || data.window != config.analysis_window
            || data.signal != config.visualization_signal;
        let remap = data.db_range != db_range;
        let changed = data.background != config.visualization_background.rgb()
            || data.sensitivity != config.reactive_sensitivity
            || data.rotation_speed != config.radial_rotation_speed
            || data.bar_width != config.radial_bar_width
            || data.ring_opacity != config.radial_ring_opacity
            || data.bloom_intensity != config.reactive_bloom_intensity
            || data.inner_diameter != config.radial_inner_diameter
            || data.fade_when_idle != config.radial_fade_when_idle
            || data.primary_color != config.effect_primary_color.rgb()
            || data.secondary_color != config.effect_secondary_color.rgb()
            || remap
            || incompatible;
        if !changed {
            return false;
        }
        data.background = config.visualization_background.rgb();
        data.sensitivity = config.reactive_sensitivity;
        data.rotation_speed = config.radial_rotation_speed;
        data.bar_width = config.radial_bar_width;
        data.ring_opacity = config.radial_ring_opacity;
        data.bloom_intensity = config.reactive_bloom_intensity;
        data.inner_diameter = config.radial_inner_diameter;
        data.fade_when_idle = config.radial_fade_when_idle;
        data.primary_color = config.effect_primary_color.rgb();
        data.secondary_color = config.effect_secondary_color.rgb();
        data.db_range = db_range;
        data.fft_size = config.analysis_fft_size;
        data.window = config.analysis_window;
        data.signal = config.visualization_signal;
        if !data.fade_when_idle && data.fade_started.is_some() {
            drop(data);
            self.clear();
            return true;
        }
        if incompatible {
            drop(data);
            self.clear();
        } else if remap {
            let count = data.displayed.len();
            for index in 0..count {
                data.displayed[index] =
                    ((data.levels_db[index] + db_range) / db_range).clamp(0.0, 1.0);
            }
            if !data.targets.is_empty() {
                let RadialState {
                    displayed, targets, ..
                } = &mut *data;
                targets.clone_from(displayed);
            }
        }
        true
    }

    pub(super) fn set_visible(&self, visible: bool) -> bool {
        if !visible && self.data.borrow().fade_started.is_some() {
            self.clear();
        }
        let mut data = self.data.borrow_mut();
        let restored = visible && !data.visible;
        if data.visible != visible {
            data.visible = visible;
            data.targets = Vec::new();
            data.last_presentation_time = None;
            data.mapping = RadialMapping::default();
            data.last_sample_time = None;
            data.fade_started = None;
        }
        restored
    }

    pub(super) fn clear(&self) {
        let mut data = self.data.borrow_mut();
        data.displayed = Vec::new();
        data.targets = Vec::new();
        data.levels_db = [f32::NEG_INFINITY; FANCY_BANDS];
        data.mapping = RadialMapping::default();
        data.last_sample_time = None;
        data.last_presentation_time = None;
        data.source_generation = None;
        data.source_sample_rate = 0;
        data.time = 0.0;
        data.fade_started = None;
    }

    /// Freeze bounded simulation state until replacement audio reanchors it.
    pub(super) fn suspend(&self) {
        let mut data = self.data.borrow_mut();
        data.last_sample_time = None;
        data.last_presentation_time = None;
    }

    /// Stop retires input immediately; only bounded radial drawing survives.
    pub(super) fn stop(&self, now: Instant, fade_when_idle: bool) {
        let retired = {
            let mut data = self.data.borrow_mut();
            data.fade_when_idle = fade_when_idle;
            (data.visible && data.fade_when_idle && !data.displayed.is_empty()).then(|| {
                (
                    std::mem::take(&mut data.displayed),
                    data.levels_db,
                    data.time,
                )
            })
        };
        self.clear();
        if let Some((displayed, levels_db, time)) = retired {
            let mut data = self.data.borrow_mut();
            data.displayed = displayed;
            data.levels_db = levels_db;
            data.time = time;
            drop(data);
            self.begin_idle_fade(now);
        }
    }

    pub(super) fn retire_idle_fade(&self) {
        if self.data.borrow().fade_started.is_some() {
            self.clear();
        }
    }

    pub(super) fn advance_idle_fade(&self, now: Instant) {
        if self
            .data
            .borrow()
            .fade_started
            .is_some_and(|start| now.saturating_duration_since(start) >= IDLE_FADE_DURATION)
        {
            self.clear();
        }
    }

    pub(super) fn update(&mut self, frame: &AnalysisFrame, presentation_time: Duration) {
        let mut data = self.data.borrow_mut();
        if (frame.spectrum_requested
            && (frame.spectrum_db.is_empty()
                || frame.spectrum_db.len() != frame.frequencies_hz.len()))
            || !frame.settings.is_some_and(|settings| {
                settings.signal_compatible_with(AnalysisSettings {
                    fft_size: data.fft_size,
                    window: data.window,
                    signal: data.signal,
                    ..settings
                })
            })
        {
            data.displayed.clear();
            data.fade_started = None;
            data.targets.clear();
            data.last_sample_time = None;
            data.last_presentation_time = None;
            return;
        }
        let discontinuity = data.source_generation != Some(frame.generation)
            || data.source_sample_rate != frame.sample_rate
            || data
                .last_sample_time
                .is_some_and(|last| frame.sample_time < last);
        if discontinuity {
            data.source_generation = Some(frame.generation);
            data.source_sample_rate = frame.sample_rate;
            data.displayed.clear();
            data.targets.clear();
            data.last_sample_time = None;
            data.last_presentation_time = None;
            data.fade_started = None;
        }
        if !frame.spectrum_requested || !data.visible {
            return;
        }
        let fft_size = data.fft_size;
        let Some(mapping_changed) =
            data.mapping
                .prepare(frame.sample_rate, fft_size, &frame.frequencies_hz)
        else {
            data.displayed.clear();
            data.fade_started = None;
            data.targets.clear();
            data.last_sample_time = None;
            data.last_presentation_time = None;
            return;
        };
        if !mapping_changed && data.last_sample_time == Some(frame.sample_time) {
            return;
        }
        let count = data.mapping.ranges.len();
        let db_range = data.db_range;
        data.targets.resize(count, 0.0);
        let RadialState {
            targets,
            mapping,
            levels_db,
            ..
        } = &mut *data;
        for ((range, target), retained) in mapping.ranges.iter().zip(targets).zip(levels_db) {
            let level = frame.spectrum_db[range.clone()]
                .iter()
                .copied()
                .filter(|level| level.is_finite())
                .fold(f32::NEG_INFINITY, f32::max);
            *retained = level;
            *target = ((level + db_range) / db_range).clamp(0.0, 1.0);
        }
        // A retained picture resumes its phase, even when its envelope or
        // frequency mapping must be refreshed. Only new signal state starts
        // from the presentation clock; suspension merely replaces the anchor.
        if data.displayed.is_empty() {
            data.time = (presentation_time.as_secs_f64() * data.rotation_speed as f64)
                .rem_euclid(ROTATION_PERIOD as f64) as f32;
        }
        if data.displayed.len() != count || mapping_changed || data.last_presentation_time.is_none()
        {
            let RadialState {
                displayed, targets, ..
            } = &mut *data;
            displayed.clone_from(targets);
            data.last_presentation_time = Some(presentation_time);
        }
        data.last_sample_time = Some(frame.sample_time);
    }

    pub(super) fn animate(&mut self, presentation_time: Duration) -> bool {
        let mut changed = false;
        let mut data = self.data.borrow_mut();
        if !data.visible || data.displayed.is_empty() {
            return changed;
        }
        let Some(last) = data.last_presentation_time else {
            return changed;
        };
        if presentation_time <= last {
            return changed;
        }
        let elapsed = presentation_time.saturating_sub(last).as_secs_f32();
        let alpha = 1.0 - (-elapsed * 1000.0 / SMOOTHING_MS).exp();
        let RadialState {
            displayed, targets, ..
        } = &mut *data;
        for (display, target) in displayed.iter_mut().zip(targets) {
            let next = *display + (*target - *display) * alpha;
            changed |= next != *display;
            *display = next;
        }
        let rotation = (data.time + elapsed * data.rotation_speed).rem_euclid(ROTATION_PERIOD);
        changed |= rotation != data.time;
        data.time = rotation;
        data.last_presentation_time = Some(presentation_time);
        changed
    }

    pub(super) fn begin_idle_fade(&self, now: Instant) {
        let mut data = self.data.borrow_mut();
        if data.visible && data.fade_when_idle && !data.displayed.is_empty() {
            data.fade_started.get_or_insert(now);
        }
    }

    pub(super) fn idle_fading(&self, _now: Instant) -> bool {
        let data = self.data.borrow();
        // Keep the final cleanup tick scheduled even if its deadline has passed.
        data.visible && data.fade_started.is_some()
    }

    pub(super) fn view(
        &self,
        i18n: &Arc<VisualLabels>,
        panel_id: u64,
        status: PlaybackStatus,
        options: AudioVisualizerOptions,
    ) -> AnyElement {
        let data = Rc::clone(&self.data);
        {
            let mut data = self.data.borrow_mut();
            if data.guide_labels.as_ref().is_none_or(|labels| {
                labels[0] != i18n.level_zero
                    || labels[1] != i18n.level_half
                    || labels[2] != i18n.level_full
            }) {
                data.guide_labels = Some([
                    i18n.level_zero.clone(),
                    i18n.level_half.clone(),
                    i18n.level_full.clone(),
                ]);
            }
        }
        div()
            .id(("audio-visualizer", panel_id))
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, cx| {
                        let data = data.borrow();
                        window.paint_quad(gpui::fill(bounds, rgb(data.background)));
                        let fade_alpha = if data.displayed.is_empty() {
                            0.0
                        } else {
                            radial_opacity(&data, status, Instant::now())
                        };
                        if fade_alpha > 0.0 {
                            match options.style {
                                AudioVisualizerStyle::Bars => paint_bars(bounds, &data, window),
                                AudioVisualizerStyle::Rings => paint_rings(bounds, &data, window),
                                AudioVisualizerStyle::BarsRings => {
                                    paint_rings(bounds, &data, window);
                                    paint_bars(bounds, &data, window);
                                }
                                _ => {}
                            }
                            if fade_alpha < 1.0 {
                                window.paint_quad(gpui::fill(
                                    bounds,
                                    rgb(data.background).alpha(1.0 - fade_alpha),
                                ));
                            }
                        }
                        paint_guides(
                            data.guide_labels.as_ref().expect("localized guide labels"),
                            bounds,
                            options,
                            data.background,
                            window,
                            cx,
                        );
                    },
                )
                .size_full(),
            )
            .into_any_element()
    }
}

fn radial_opacity(data: &RadialState, status: PlaybackStatus, now: Instant) -> f32 {
    if data.displayed.is_empty() {
        return 0.0;
    }
    if status != PlaybackStatus::Stopped {
        return 1.0;
    }
    data.fade_started.map_or(0.0, |started| {
        1.0 - (now.saturating_duration_since(started).as_secs_f32()
            / IDLE_FADE_DURATION.as_secs_f32())
        .clamp(0.0, 1.0)
    })
}

// Normalized post-sensitivity, clipped bar level, not dB or frequency. Decorative
// animated rings do not follow this scale; it is a fixed reference for bar tips.
fn bar_level_radius(scale: f32, level: f32) -> f32 {
    (0.35 + level * 0.5) * scale
}

fn paint_guides(
    labels: &[gpui::SharedString; 3],
    bounds: Bounds<gpui::Pixels>,
    options: AudioVisualizerOptions,
    background: u32,
    window: &mut Window,
    cx: &mut App,
) {
    if !options.reference_lines && !options.labels {
        return;
    }
    let side = (bounds.size.width / px(1.0)).min(bounds.size.height / px(1.0));
    if side < 24.0 {
        return;
    }
    let center = point(
        bounds.left() + bounds.size.width * 0.5,
        bounds.top() + bounds.size.height * 0.5,
    );
    let scale = side * 0.5;
    for (level, label) in [
        (0.0, labels[0].clone()),
        (0.5, labels[1].clone()),
        (1.0, labels[2].clone()),
    ] {
        let radius = bar_level_radius(scale, level);
        if options.reference_lines {
            paint_arc(
                window,
                center,
                radius,
                0.0,
                TWO_PI,
                px(1.0),
                rgb(0xb1bbc5).alpha(0.24),
            );
        }
        // Keep 18px between labels and omit them rather than overlap tiny panels.
        if !options.labels || side < 144.0 {
            continue;
        }
        let mut style = window.text_style();
        style.color = rgb(0xb1bbc5).into();
        let run = style.to_run(label.len());
        let line = window
            .text_system()
            .shape_line(label, px(10.0), &[run], None);
        let origin = point(center.x - line.width() * 0.5, center.y - px(radius + 7.0));
        if origin.x < bounds.left() + px(2.0) || origin.x + line.width() > bounds.right() - px(2.0)
        {
            continue;
        }
        window.paint_quad(gpui::fill(
            Bounds::new(
                point(origin.x - px(2.0), origin.y),
                gpui::size(line.width() + px(4.0), px(14.0)),
            ),
            rgb(background).alpha(0.85),
        ));
        if let Err(error) = line.paint(origin, px(14.0), TextAlign::Left, None, window, cx) {
            eprintln!("rivu visualization label: {error}");
        }
    }
}

fn paint_bars(bounds: Bounds<gpui::Pixels>, data: &RadialState, window: &mut Window) {
    let side = (bounds.size.width / px(1.0)).min(bounds.size.height / px(1.0));
    if side <= 8.0 || data.displayed.is_empty() {
        return;
    }
    let center = point(
        bounds.left() + bounds.size.width * 0.5,
        bounds.top() + bounds.size.height * 0.5,
    );
    let scale = side * 0.5;
    let inner = (data.inner_diameter * 0.5 * scale).max(2.0);
    let base = bar_level_radius(scale, 0.0);
    let count = data.displayed.len() * 2;
    let section = TWO_PI / count as f32;
    let angular_width =
        (data.bar_width * 0.015 * scale / base.max(1.0)).clamp(0.004, section * 0.8);
    let rotation = data.bar_rotation();
    for index in 0..count {
        let value_index = if index < data.displayed.len() {
            data.displayed.len() - 1 - index
        } else {
            index - data.displayed.len()
        };
        let value = (data.displayed[value_index] * data.sensitivity).clamp(0.0, 1.0);
        let angle = -PI + section * (index as f32 + 0.5) + rotation;
        let end = bar_level_radius(scale, value);
        let color = fancy_bar_color(data, value);
        if data.bloom_intensity > 0.01 && value > 0.005 {
            let glow = data.bloom_intensity.clamp(0.0, 2.0);
            for &(spread, width_scale, alpha_scale) in &BAR_GLOW_PASSES {
                let halo = radial_bar(
                    center,
                    (inner - scale * spread).max(1.0),
                    end + scale * spread,
                    angle,
                    angular_width * width_scale,
                );
                if let Ok(halo) = halo.build() {
                    window.paint_path(
                        halo,
                        rgb(color).alpha((0.08 + value * 0.18) * glow * alpha_scale),
                    );
                }
            }
        }
        let path = radial_bar(center, inner, end.max(inner + 1.0), angle, angular_width);
        if let Ok(path) = path.build() {
            window.paint_path(path, rgb(color));
        }
    }
}

fn paint_rings(bounds: Bounds<gpui::Pixels>, data: &RadialState, window: &mut Window) {
    let side = (bounds.size.width / px(1.0)).min(bounds.size.height / px(1.0));
    if side <= 8.0 {
        return;
    }
    let center = point(
        bounds.left() + bounds.size.width * 0.5,
        bounds.top() + bounds.size.height * 0.5,
    );
    let scale = side * 0.5;
    let inner = (data.inner_diameter * 0.5 * scale).max(2.0);
    let bass = band_value(data, 0.05);
    let mid = band_value(data, 0.30);
    let high_mid = band_value(data, 0.60);
    let treble = band_value(data, 0.90);
    let opacity = data.ring_opacity.clamp(0.0, 1.0);
    let rotation = data.time;
    let accent_radius = inner * (0.92 + bass * 0.02);
    let outer_radius = inner + bass * scale * 0.05;
    if data.bloom_intensity > 0.01 {
        let glow = data.bloom_intensity.clamp(0.0, 2.0);
        let energy = (0.35 + bass * 0.65).clamp(0.0, 1.0);
        paint_glow_arc(
            window,
            center,
            inner * 0.65,
            0.0,
            TWO_PI,
            data.secondary_color,
            glow,
            opacity * (0.4 + high_mid * 0.6),
        );
        paint_glow_arc(
            window,
            center,
            accent_radius,
            0.0,
            TWO_PI,
            mix_rgb(data.secondary_color, data.primary_color, bass * 0.5),
            glow,
            opacity * energy,
        );
        paint_glow_arc(
            window,
            center,
            outer_radius,
            0.0,
            TWO_PI,
            data.primary_color,
            glow,
            opacity * energy,
        );
    }

    paint_arc(
        window,
        center,
        inner * 0.65,
        0.0,
        TWO_PI,
        px(1.5),
        rgb(data.secondary_color).alpha(opacity * 0.35),
    );
    paint_segmented_ring(
        window,
        center,
        inner * 0.65,
        8,
        rotation + high_mid * 3.0,
        px(1.5 + high_mid * 2.0),
        rgb(mix_rgb(data.primary_color, data.secondary_color, 0.5))
            .alpha(opacity * (0.4 + high_mid * 0.6)),
    );
    paint_segmented_ring(
        window,
        center,
        inner * 0.75,
        16,
        rotation * 0.5 + treble * 2.0,
        px(2.0),
        rgb(data.secondary_color).alpha(opacity * (0.5 + treble.min(0.5))),
    );
    paint_segmented_ring(
        window,
        center,
        inner * 0.85,
        24,
        rotation,
        px(1.0),
        rgb(data.primary_color).alpha(opacity * 0.6),
    );
    paint_arc(
        window,
        center,
        accent_radius,
        0.0,
        TWO_PI,
        px(2.0 + bass * 2.0),
        rgb(mix_rgb(
            data.secondary_color,
            data.primary_color,
            bass * 0.5,
        ))
        .alpha(opacity),
    );
    paint_arc(
        window,
        center,
        outer_radius,
        0.0,
        TWO_PI,
        px(1.5),
        rgb(data.primary_color).alpha(opacity),
    );
    let ripple = (mid * 0.8).clamp(0.0, 1.0);
    if ripple > 0.0 {
        paint_arc(
            window,
            center,
            inner * 0.45,
            rotation,
            rotation + PI * ripple,
            px(1.0 + mid * 2.0),
            rgb(data.secondary_color).alpha(opacity * 0.35),
        );
    }
}

fn paint_segmented_ring(
    window: &mut Window,
    center: gpui::Point<gpui::Pixels>,
    radius: f32,
    segments: usize,
    rotation: f32,
    width: gpui::Pixels,
    color: Rgba,
) {
    let segment = TWO_PI / segments as f32;
    let mut path = PathBuilder::stroke(width);
    for index in 0..segments {
        let start = rotation + index as f32 * segment + segment * 0.08;
        append_arc(&mut path, center, radius, start, start + segment * 0.58);
    }
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

fn paint_arc(
    window: &mut Window,
    center: gpui::Point<gpui::Pixels>,
    radius: f32,
    start: f32,
    end: f32,
    width: gpui::Pixels,
    color: Rgba,
) {
    let mut path = PathBuilder::stroke(width);
    append_arc(&mut path, center, radius, start, end);
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

fn append_arc(
    path: &mut PathBuilder,
    center: gpui::Point<gpui::Pixels>,
    radius: f32,
    start: f32,
    end: f32,
) {
    let steps = ((end - start).abs() * radius / 8.0).ceil().max(4.0) as usize;
    for step in 0..=steps {
        let angle = start + (end - start) * step as f32 / steps as f32;
        let position = point(
            center.x + px(radius * angle.cos()),
            center.y + px(radius * angle.sin()),
        );
        if step == 0 {
            path.move_to(position);
        } else {
            path.line_to(position);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "The primitive takes arc geometry and paint parameters directly without a one-use wrapper"
)]
/// GPUI paths do not expose a blur filter. Three translucent, widening strokes
/// provide a bounded soft halo without allocating an image or adding a post-pass.
fn paint_glow_arc(
    window: &mut Window,
    center: gpui::Point<gpui::Pixels>,
    radius: f32,
    start: f32,
    end: f32,
    color: u32,
    bloom: f32,
    opacity: f32,
) {
    let strength = bloom.clamp(0.0, 2.0) * opacity.clamp(0.0, 1.0);
    if strength <= 0.001 {
        return;
    }
    for (width, alpha) in [(18.0, 0.08), (10.0, 0.13), (5.0, 0.22)] {
        paint_arc(
            window,
            center,
            radius,
            start,
            end,
            px(width + bloom * 4.0),
            rgb(color).alpha(strength * alpha),
        );
    }
}

fn radial_bar(
    center: gpui::Point<gpui::Pixels>,
    inner: f32,
    outer: f32,
    angle: f32,
    width: f32,
) -> PathBuilder {
    let point_at = |radius: f32, theta: f32| {
        point(
            center.x + px(radius * theta.cos()),
            center.y + px(radius * theta.sin()),
        )
    };
    let mut path = PathBuilder::fill();
    path.move_to(point_at(inner, angle - width * 0.5));
    path.line_to(point_at(outer, angle - width * 0.5));
    path.line_to(point_at(outer, angle + width * 0.5));
    path.line_to(point_at(inner, angle + width * 0.5));
    path.close();
    path
}

fn band_value(data: &RadialState, fraction: f32) -> f32 {
    if data.displayed.is_empty() {
        return 0.0;
    }
    let index = (fraction.clamp(0.0, 1.0) * (data.displayed.len() - 1) as f32) as usize;
    (data.displayed[index] * data.sensitivity).clamp(0.0, 1.0)
}

fn fancy_bar_color(data: &RadialState, value: f32) -> u32 {
    let value = value.clamp(0.0, 1.0);
    let (from, to, fraction) = if value < 0.5 {
        (
            scale_color(data.primary_color, 0.6),
            data.primary_color,
            value * 2.0,
        )
    } else {
        (
            data.primary_color,
            data.secondary_color,
            (value - 0.5) * 2.0,
        )
    };
    mix_rgb(from, to, fraction)
}

fn scale_color(color: u32, scale: f32) -> u32 {
    let channel = |shift: u32| (((color >> shift) & 0xff) as f32 * scale).round() as u32;
    (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

#[cfg(test)]
mod tests;
