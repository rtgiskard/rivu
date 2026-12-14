//! Shared generative light views with accepted targets and display-clocked simulation.
use super::{fractal_beams, fractal_flow, palette::mix_rgb, spectral_waves};
use crate::VisualLabels;
use crate::VisualParameters;
use gpui::{
    AnyElement, App, Bounds, GpuFrame, GpuLimits, GpuPalette, GpuSegment, GpuSource,
    GpuStrokeLayer, Pixels, TextAlign, Window, canvas, div, fill, point, prelude::*, px, rgb, size,
};
use rivu_analysis::{AnalysisFrame, AnalysisSettings};
use rivu_format::config::{AudioVisualizerOptions, AudioVisualizerStyle};
use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

const MIN_VISIBLE_STRENGTH: f32 = 0.015;

#[derive(Clone, Copy, Default)]
pub(super) struct Drive {
    pub bands: [f32; 3],
    pub energy: f32,
    pub onset: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct LightSegment {
    pub from: [f32; 2],
    pub to: [f32; 2],
    pub strength: f32,
    pub tone: usize,
}

pub(super) fn fractal_style(style: AudioVisualizerStyle) -> bool {
    matches!(
        style,
        AudioVisualizerStyle::FractalBeams
            | AudioVisualizerStyle::FractalFlow
            | AudioVisualizerStyle::SpectralWaves
    )
}

enum Scene {
    Beams(fractal_beams::Scene),
    Flow(fractal_flow::Scene),
    Waves(Box<spectral_waves::Scene>),
}

impl Scene {
    fn new(style: AudioVisualizerStyle) -> Option<Self> {
        match style {
            AudioVisualizerStyle::FractalBeams => Some(Self::Beams(fractal_beams::Scene::new())),
            AudioVisualizerStyle::FractalFlow => Some(Self::Flow(fractal_flow::Scene::new())),
            AudioVisualizerStyle::SpectralWaves => {
                Some(Self::Waves(Box::new(spectral_waves::Scene::new())))
            }
            _ => None,
        }
    }

    fn advance(&mut self, dt: f32, drive: Drive) {
        match self {
            Self::Beams(scene) => scene.advance(dt, drive),
            Self::Flow(scene) => scene.advance(dt, drive),
            Self::Waves(scene) => scene.advance(dt, drive),
        }
    }

    fn segments(&self) -> &[LightSegment] {
        match self {
            Self::Beams(scene) => scene.segments(),
            Self::Flow(scene) => scene.segments(),
            Self::Waves(_) => &[],
        }
    }
}

#[derive(Clone)]
pub(super) struct FractalRenderer {
    data: Rc<RefCell<FractalState>>,
}

struct FractalState {
    guide_labels: Option<[gpui::SharedString; 7]>,
    style: AudioVisualizerStyle,
    visible: bool,
    background: u32,
    colors: [u32; 2],
    sensitivity: f32,
    db_range: f32,
    bloom: f32,
    settings: AnalysisSettings,
    source: Option<(u64, u32)>,
    last_time: Option<Duration>,
    last_presentation_time: Option<Duration>,
    target: Drive,
    pending_onset: f32,
    drive: Drive,
    previous_energy: f32,
    scene: Option<Scene>,
    gpu_frame: Option<Arc<GpuFrame>>,
    gpu_palette: Option<Arc<GpuPalette>>,
    gpu_segments: Vec<GpuSegment>,
    gpu_error_reported: bool,
    retained: bool,
}

impl FractalRenderer {
    pub(super) fn new(style: AudioVisualizerStyle) -> Self {
        assert!(fractal_style(style));
        let config = VisualParameters::default();
        Self {
            data: Rc::new(RefCell::new(FractalState {
                guide_labels: None,
                style,
                visible: true,
                background: config.visualization_background.rgb(),
                colors: [
                    config.effect_primary_color.rgb(),
                    config.effect_secondary_color.rgb(),
                ],
                sensitivity: config.reactive_sensitivity,
                db_range: config.reactive_db_range(),
                bloom: config.reactive_bloom_intensity,
                settings: config.analysis_settings(),
                source: None,
                last_time: None,
                last_presentation_time: None,
                target: Drive::default(),
                pending_onset: 0.0,
                drive: Drive::default(),
                previous_energy: 0.0,
                scene: None,
                gpu_frame: None,
                gpu_palette: None,
                gpu_segments: Vec::new(),
                gpu_error_reported: false,
                retained: false,
            })),
        }
    }

    pub(super) fn configure(&self, config: &VisualParameters) -> bool {
        let mut data = self.data.borrow_mut();
        let settings = config.analysis_settings();
        let reset = !data.settings.signal_compatible_with(settings);
        let colors = [
            config.effect_primary_color.rgb(),
            config.effect_secondary_color.rgb(),
        ];
        let appearance_changed =
            data.colors != colors || data.bloom != config.reactive_bloom_intensity;
        let changed = reset
            || appearance_changed
            || data.background != config.visualization_background.rgb()
            || data.sensitivity != config.reactive_sensitivity
            || data.db_range != config.reactive_db_range();
        if appearance_changed {
            data.gpu_palette = None;
        }
        data.settings = settings;
        data.colors = colors;
        data.background = config.visualization_background.rgb();
        data.sensitivity = config.reactive_sensitivity;
        data.db_range = config.reactive_db_range();
        data.bloom = config.reactive_bloom_intensity;
        if reset {
            data.reset();
        } else if appearance_changed {
            // Background only affects paint; response settings apply to future audio.
            data.publish();
        }
        changed
    }

    pub(super) fn set_activity(&self, window_visible: bool, style_active: bool) -> bool {
        let mut data = self.data.borrow_mut();
        let visible = window_visible && style_active;
        let restored = visible && !data.visible;
        if !window_visible {
            data.retire();
        } else if data.visible != visible {
            data.suspend();
        }
        data.visible = visible;
        restored
    }

    pub(super) fn suspend(&self) {
        self.data.borrow_mut().suspend();
    }

    pub(super) fn clear(&self) {
        self.data.borrow_mut().reset();
    }

    pub(super) fn update(&self, frame: &AnalysisFrame, presentation_time: Duration) {
        self.data.borrow_mut().update(frame, presentation_time);
    }

    pub(super) fn animate(&self, presentation_time: Duration) -> bool {
        self.data.borrow_mut().animate(presentation_time)
    }

    pub(super) fn view(
        &self,
        i18n: &Arc<VisualLabels>,
        panel_id: u64,
        options: AudioVisualizerOptions,
    ) -> AnyElement {
        let data = Rc::clone(&self.data);
        {
            let mut data = self.data.borrow_mut();
            if data
                .guide_labels
                .as_ref()
                .is_none_or(|labels| labels[0] != i18n.scene)
            {
                data.guide_labels = Some([
                    i18n.scene.clone(),
                    "x −1".into(),
                    "x 0".into(),
                    "x +1".into(),
                    "y −1".into(),
                    "y 0".into(),
                    "y +1".into(),
                ]);
            }
        }
        div()
            .id(("fractal-visualizer", panel_id))
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, cx| data.borrow().paint(bounds, options, window, cx),
                )
                .size_full(),
            )
            .into_any_element()
    }
}

impl FractalState {
    fn suspend(&mut self) {
        self.last_time = None;
        self.last_presentation_time = None;
        self.pending_onset = 0.0;
        self.drive.onset = 0.0;
        self.retained = self.gpu_frame.is_some();
    }

    fn retire(&mut self) {
        self.scene = None;
        self.gpu_segments = Vec::new();
        self.gpu_palette = None;
        self.last_time = None;
        self.last_presentation_time = None;
        self.target = Drive::default();
        self.pending_onset = 0.0;
        self.drive = Drive::default();
        self.previous_energy = 0.0;
        self.retained = true;
    }

    fn reset(&mut self) {
        self.gpu_frame = None;
        self.retained = false;
        self.gpu_segments.clear();
        self.source = None;
        self.last_time = None;
        self.last_presentation_time = None;
        self.target = Drive::default();
        self.pending_onset = 0.0;
        self.drive = Drive::default();
        self.previous_energy = 0.0;
        self.scene = None;
    }

    #[cfg(test)]
    fn segments(&self) -> &[LightSegment] {
        self.scene.as_ref().map(Scene::segments).unwrap_or(&[])
    }

    fn update(&mut self, frame: &AnalysisFrame, presentation_time: Duration) {
        if !frame
            .settings
            .is_some_and(|settings| settings.signal_compatible_with(self.settings))
        {
            self.reset();
            return;
        }
        // Continuity is owned by the audio producer, including while this style
        // is inactive. Publication cadence alone never retires a scene.
        if self.source != Some((frame.generation, frame.sample_rate))
            || self.last_time.is_some_and(|last| frame.sample_time < last)
        {
            self.reset();
            self.source = Some((frame.generation, frame.sample_rate));
        }
        if !self.visible {
            return;
        }
        let available = match self.style {
            AudioVisualizerStyle::SpectralWaves => {
                frame.spectrum_requested && !frame.spectrum_db.is_empty()
            }
            _ => frame.visualizer.demand.band_energy,
        };
        if !available {
            self.suspend();
            return;
        }
        if self.last_time == Some(frame.sample_time) {
            return;
        }
        let resuming = self.last_time.is_none() && self.scene.is_some();
        if self.scene.is_none() {
            self.scene = Scene::new(self.style);
        }
        let bands = if let Some(Scene::Waves(scene)) = &mut self.scene {
            let balance =
                (frame.rms_right - frame.rms_left) / (frame.rms_right + frame.rms_left + 0.001);
            scene.accept(&frame.spectrum_db, self.db_range, self.sensitivity, balance);
            [0.0; 3]
        } else {
            frame
                .visualizer
                .band_rms
                .map(|v| response(v, self.db_range, self.sensitivity))
        };
        self.target = Drive {
            bands,
            energy: response(
                ((f64::from(frame.rms_left).powi(2) + f64::from(frame.rms_right).powi(2)) * 0.5)
                    .sqrt() as f32,
                self.db_range,
                self.sensitivity,
            ),
            onset: 0.0,
        };
        if !resuming {
            let onset =
                ((self.target.energy - self.previous_energy).max(0.0) * 3.0).clamp(0.0, 1.0);
            self.pending_onset = self.pending_onset.max(onset);
        }
        self.previous_energy = self.target.energy;
        self.last_time = Some(frame.sample_time);
        if self.last_presentation_time.is_none() {
            // A resumed scene keeps its trajectories and drive, but the first
            // input reanchors time and onset rather than replaying the absence.
            self.last_presentation_time = Some(presentation_time);
            if !resuming {
                self.advance(1.0 / 60.0);
            }
        }
    }

    fn has_light(&self) -> bool {
        if let Some(Scene::Waves(scene)) = &self.scene {
            return scene.lit();
        }
        self.gpu_frame.as_ref().is_some_and(|frame| {
            matches!(frame.content(), gpui::GpuContent::Segments { segments, .. } if !segments.is_empty())
        })
    }

    fn animate(&mut self, presentation_time: Duration) -> bool {
        if !self.visible || self.last_time.is_none() {
            return false;
        }
        let Some(last) = self.last_presentation_time else {
            return false;
        };
        if presentation_time <= last {
            return false;
        }
        // The display owner bounds this clock to accepted audio. Bound work as
        // well when a native callback is delayed; do not reset a held drive.
        let elapsed = presentation_time
            .saturating_sub(last)
            .as_secs_f32()
            .min(0.5);
        self.last_presentation_time = Some(presentation_time);
        let had_light = self.has_light();
        self.advance(elapsed);
        had_light || self.has_light()
    }

    fn advance(&mut self, elapsed: f32) {
        let step_rate = if self.style == AudioVisualizerStyle::FractalFlow {
            120.0
        } else {
            10.0
        };
        let steps = (elapsed * step_rate).ceil().clamp(1.0, 60.0) as usize;
        let dt = elapsed / steps as f32;
        let onset = std::mem::take(&mut self.pending_onset);
        for step in 0..steps {
            for (value, target) in self.drive.bands.iter_mut().zip(self.target.bands) {
                *value = smooth(*value, target, dt);
            }
            self.drive.energy = smooth(self.drive.energy, self.target.energy, dt);
            self.drive.onset = if step == 0 { onset } else { 0.0 };
            if let Some(scene) = &mut self.scene {
                scene.advance(dt, self.drive);
            }
        }
        self.drive.onset = 0.0;
        match &mut self.scene {
            Some(Scene::Beams(scene)) => scene.rebuild_segments(),
            Some(Scene::Flow(scene)) => scene.rebuild_segments(),
            Some(Scene::Waves(_)) => return,
            None => {}
        }
        self.publish();
    }

    fn publish(&mut self) {
        if self.style == AudioVisualizerStyle::SpectralWaves {
            return;
        }
        // Material changes can republish a suspended scene without a live clock.
        // Retired hidden scenes have no geometry and keep their final frame.
        if self.scene.is_none() {
            if !self.retained {
                self.gpu_frame = None;
            }
            return;
        }
        // An invisible topology still advances, but cannot change the drawing.
        // Clear the last lit frame once, then retain that empty publication.
        if self.gpu_frame.is_some()
            && !self.has_light()
            && !self
                .scene
                .as_ref()
                .unwrap()
                .segments()
                .iter()
                .any(|segment| segment.strength >= MIN_VISIBLE_STRENGTH)
        {
            if self.visible && self.last_time.is_some() {
                self.retained = false;
            }
            return;
        }
        let result = self.publication();
        match result {
            Ok(frame) => {
                self.gpu_frame = Some(frame);
                if self.visible && self.last_time.is_some() {
                    self.retained = false;
                }
                self.gpu_error_reported = false;
            }
            Err(error) => {
                if !self.retained {
                    self.gpu_frame = None;
                }
                if !self.gpu_error_reported {
                    eprintln!("rivu fractal GPU publication: {error:#}");
                    self.gpu_error_reported = true;
                }
            }
        }
    }

    fn publication(&mut self) -> anyhow::Result<Arc<GpuFrame>> {
        // Flow has 96 * 23 lines and Beams 3 * 63 * 4.
        const MAX_SEGMENTS: usize = 96 * 23;
        let palette = if let Some(palette) = &self.gpu_palette {
            palette.clone()
        } else {
            let colors: [[f32; 4]; 27] = std::array::from_fn(|index| {
                let pass = index / 9;
                let group = index % 9;
                let mut color = mix_rgb(self.colors[0], self.colors[1], (group / 3) as f32 * 0.5);
                if self.style != AudioVisualizerStyle::FractalFlow && pass == 2 {
                    color = mix_rgb(color, 0xffffff, [0.0, 0.28, 0.62][group % 3]);
                }
                let alpha = [0.045 * self.bloom, 0.15 * self.bloom, 0.9][pass]
                    * ((group % 3) as f32 + 0.5)
                    / 3.0;
                [
                    ((color >> 16) & 255) as f32 / 255.0,
                    ((color >> 8) & 255) as f32 / 255.0,
                    (color & 255) as f32 / 255.0,
                    alpha,
                ]
            });
            let palette = GpuPalette::new(&colors, 27)?;
            self.gpu_palette = Some(palette.clone());
            palette
        };
        let segments = self.scene.as_ref().expect("published scene").segments();
        let group = |s: &LightSegment| s.tone * 3 + ((s.strength * 3.0) as usize).min(2);
        let mut counts = [0usize; 9];
        for segment in segments
            .iter()
            .filter(|s| s.strength >= MIN_VISIBLE_STRENGTH)
        {
            counts[group(segment)] += 1;
        }
        let count: usize = counts.iter().sum();
        anyhow::ensure!(count <= MAX_SEGMENTS, "Fractal segment capacity exceeded");
        self.gpu_segments.resize(
            count,
            GpuSegment {
                endpoints: [0.0; 4],
                color: 0,
            },
        );
        let mut offsets = [0usize; 9];
        for index in 1..9 {
            offsets[index] = offsets[index - 1] + counts[index - 1];
        }
        for segment in segments
            .iter()
            .filter(|s| s.strength >= MIN_VISIBLE_STRENGTH)
        {
            let index = group(segment);
            self.gpu_segments[offsets[index]] = GpuSegment {
                endpoints: [
                    segment.from[0],
                    segment.from[1],
                    segment.to[0],
                    segment.to[1],
                ]
                .map(|v| 0.5 + v * 0.47),
                color: index as u32,
            };
            offsets[index] += 1;
        }
        let layers = [
            GpuStrokeLayer {
                width: 9.0,
                palette_offset: 0,
            },
            GpuStrokeLayer {
                width: 4.0,
                palette_offset: 9,
            },
            GpuStrokeLayer {
                width: 1.0,
                palette_offset: 18,
            },
        ];
        GpuFrame::segments(
            &self.gpu_segments,
            if self.bloom > 0.0 {
                &layers
            } else {
                &layers[2..]
            },
            palette,
            GpuLimits {
                max_segments: MAX_SEGMENTS,
                max_stroke_layers: 3,
                max_palette_colors: 27,
                ..Default::default()
            },
        )
    }

    fn paint(
        &self,
        bounds: Bounds<Pixels>,
        options: AudioVisualizerOptions,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.paint_quad(fill(bounds, rgb(self.background)));
        if !self.visible {
            return;
        }
        let side = (bounds.size.width / px(1.0)).min(bounds.size.height / px(1.0));
        if side < 24.0 {
            return;
        }
        let scene_bounds = if self.style == AudioVisualizerStyle::SpectralWaves {
            bounds
        } else {
            Bounds::new(
                point(
                    bounds.left() + (bounds.size.width - px(side)) * 0.5,
                    bounds.top() + (bounds.size.height - px(side)) * 0.5,
                ),
                size(px(side), px(side)),
            )
        };
        if let Some(Scene::Waves(scene)) = &self.scene {
            scene.paint(
                bounds,
                [self.colors[0], self.colors[1], self.background],
                self.bloom,
                window,
            );
        } else if let Some(frame) = &self.gpu_frame
            && let Err(error) = window.paint_gpu(scene_bounds, GpuSource::Fixed(frame.clone()))
        {
            eprintln!("rivu fractal GPU paint: {error:#}");
        }
        paint_scene_guides(
            self.guide_labels.as_ref().expect("localized guide labels"),
            scene_bounds,
            options,
            self.background,
            window,
            cx,
        );
    }
}

// All scenes use centered scene coordinates with +y down. These fixed
// spatial references describe the drawing, never audio level or frequency.
fn paint_scene_guides(
    labels: &[gpui::SharedString; 7],
    bounds: Bounds<Pixels>,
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
    let scale_x = bounds.size.width * 0.47;
    let scale_y = bounds.size.height * 0.47;
    if options.reference_lines {
        for coordinate in [-1.0, -0.5, 0.0, 0.5, 1.0] {
            let color = rgb(0xb1bbc5).alpha(if coordinate == 0.0 { 0.30 } else { 0.14 });
            window.paint_quad(fill(
                Bounds::new(
                    point(center.x + scale_x * coordinate, center.y - scale_y),
                    size(px(1.0), scale_y * 2.0),
                ),
                color,
            ));
            window.paint_quad(fill(
                Bounds::new(
                    point(center.x - scale_x, center.y + scale_y * coordinate),
                    size(scale_x * 2.0, px(1.0)),
                ),
                color,
            ));
        }
    }
    if !options.labels || side < 180.0 {
        return;
    }
    // Static text and the exact same transform as the scene; no per-frame format.
    for (text, x, y, align) in [
        (labels[0].clone(), 0.0, -1.0, 0.5),
        (labels[1].clone(), -1.0, 0.0, 0.0),
        (labels[2].clone(), 0.0, 0.0, 0.5),
        (labels[3].clone(), 1.0, 0.0, 1.0),
        (labels[4].clone(), -1.0, -1.0, 0.0),
        (labels[5].clone(), -1.0, 0.0, 0.0),
        (labels[6].clone(), -1.0, 1.0, 0.0),
    ] {
        let mut style = window.text_style();
        style.color = rgb(0xb1bbc5).into();
        let run = style.to_run(text.len());
        let line = window
            .text_system()
            .shape_line(text.clone(), px(10.0), &[run], None);
        let label_y = if text.starts_with('x') {
            center.y + px(3.0)
        } else if text.starts_with('y') {
            (center.y + scale_y * y - px(15.0)).max(bounds.top() + px(18.0))
        } else {
            center.y - scale_y
        };
        let origin = point(center.x + scale_x * x - line.width() * align, label_y);
        if origin.x < bounds.left() + px(2.0)
            || origin.x + line.width() > bounds.right() - px(2.0)
            || origin.y + px(14.0) > bounds.bottom() - px(2.0)
        {
            continue;
        }
        window.paint_quad(fill(
            Bounds::new(
                point(origin.x - px(2.0), origin.y),
                size(line.width() + px(4.0), px(14.0)),
            ),
            rgb(background).alpha(0.85),
        ));
        if let Err(error) = line.paint(origin, px(14.0), TextAlign::Left, None, window, cx) {
            eprintln!("rivu scene coordinate label: {error}");
        }
    }
}

fn response(rms: f32, db_range: f32, sensitivity: f32) -> f32 {
    if !rms.is_finite() || rms <= 0.0 {
        return 0.0;
    }
    let level = ((20.0 * rms.log10() + db_range) / db_range).clamp(0.0, 1.0);
    (level * level * sensitivity).clamp(0.0, 1.0)
}

fn smooth(value: f32, target: f32, dt: f32) -> f32 {
    let tau = if target > value { 0.06 } else { 0.25 };
    target + (value - target) * (-dt / tau).exp()
}

#[cfg(test)]
impl FractalRenderer {
    fn configure_config(&self, config: &rivu_format::config::Config) -> bool {
        self.configure(&crate::VisualParameters::from(config))
    }
}
#[cfg(test)]
mod tests;
