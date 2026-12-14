//! Owns style dispatch, visibility, and layout retention across concrete renderers.
use crate::{
    VisualLabels, VisualParameters, fractal_renderer::FractalRenderer,
    oscilloscope_renderer::OscilloscopeRenderer, radial_renderer::RadialRenderer,
    stereo_renderer::StereoRenderer,
};
use gpui::{AnyElement, div, prelude::*};
use rivu_analysis::AnalysisFrame;
use rivu_format::config::{AudioVisualizerOptions, AudioVisualizerStyle};
use rivu_protocol::model::PlaybackStatus;
use std::{
    cell::Cell,
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
enum Renderer {
    Radial,
    Stereo(usize),
    Fractal(usize),
    Oscilloscope,
}

impl Renderer {
    fn for_style(style: AudioVisualizerStyle) -> Option<Self> {
        use AudioVisualizerStyle::*;
        Some(match style {
            Bars | Rings | BarsRings => Self::Radial,
            StereoDensity => Self::Stereo(0),
            SpatialSpectrum => Self::Stereo(1),
            FractalBeams => Self::Fractal(0),
            FractalFlow => Self::Fractal(1),
            SpectralWaves => Self::Fractal(2),
            Oscilloscope => Self::Oscilloscope,
            Waveform | Spectrum | Spectrogram => return None,
        })
    }
}

#[derive(Clone, Copy, Default)]
struct RendererSet {
    radial: bool,
    stereo: [bool; 2],
    fractal: [bool; 3],
    oscilloscope: bool,
}

impl RendererSet {
    fn from_panels(options: impl IntoIterator<Item = AudioVisualizerOptions>) -> Self {
        let mut set = Self::default();
        for panel in options {
            match Renderer::for_style(panel.style) {
                Some(Renderer::Radial) => set.radial = true,
                Some(Renderer::Stereo(index)) => set.stereo[index] = true,
                Some(Renderer::Fractal(index)) => set.fractal[index] = true,
                Some(Renderer::Oscilloscope) => set.oscilloscope = true,
                None => {}
            }
        }
        set
    }
}

pub struct StyleCoordinator {
    pub(super) radial: RadialRenderer,
    stereo: [StereoRenderer; 2],
    fractal: [FractalRenderer; 3],
    oscilloscope: OscilloscopeRenderer,
    // Layout ownership outlives visibility.
    presentations: Cell<RendererSet>,
}

impl Default for StyleCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl StyleCoordinator {
    pub fn new() -> Self {
        Self {
            stereo: [
                AudioVisualizerStyle::StereoDensity,
                AudioVisualizerStyle::SpatialSpectrum,
            ]
            .map(StereoRenderer::new),
            fractal: [
                AudioVisualizerStyle::FractalBeams,
                AudioVisualizerStyle::FractalFlow,
                AudioVisualizerStyle::SpectralWaves,
            ]
            .map(FractalRenderer::new),
            oscilloscope: OscilloscopeRenderer::new(),
            radial: RadialRenderer::new(),
            presentations: Cell::new(RendererSet {
                radial: true,
                stereo: [true; 2],
                fractal: [true; 3],
                oscilloscope: true,
            }),
        }
    }

    pub fn sync(
        &mut self,
        config: &VisualParameters,
        options: impl IntoIterator<Item = AudioVisualizerOptions>,
        window_visible: bool,
    ) -> bool {
        let active = if window_visible {
            RendererSet::from_panels(options)
        } else {
            RendererSet::default()
        };
        let mut changed = self.radial.set_visible(active.radial);
        for (renderer, visible) in self.stereo.iter().zip(active.stereo) {
            changed |= renderer.set_visible(visible);
            changed |= renderer.configure(config);
        }
        for (renderer, visible) in self.fractal.iter().zip(active.fractal) {
            changed |= renderer.set_activity(window_visible, visible);
            changed |= renderer.configure(config);
        }
        changed |= self.oscilloscope.configure(config, active.oscilloscope);
        changed | self.radial.configure(config)
    }

    pub fn retain_presentations(&self, options: impl IntoIterator<Item = AudioVisualizerOptions>) {
        let retained = RendererSet::from_panels(options);
        let previous = self.presentations.replace(retained);
        if previous.radial && !retained.radial {
            self.radial.clear();
        }
        for (index, renderer) in self.stereo.iter().enumerate() {
            if previous.stereo[index] && !retained.stereo[index] {
                renderer.clear();
            }
        }
        for (index, renderer) in self.fractal.iter().enumerate() {
            if previous.fractal[index] && !retained.fractal[index] {
                renderer.clear();
            }
        }
        if previous.oscilloscope && !retained.oscilloscope {
            self.oscilloscope.clear();
        }
    }

    /// Freeze bounded simulation state until replacement audio reanchors it.
    pub fn suspend(&self) {
        self.radial.suspend();
        for renderer in &self.fractal {
            renderer.suspend();
        }
    }

    pub fn clear(&self) {
        self.radial.clear();
        self.clear_non_radial();
    }

    fn clear_non_radial(&self) {
        for renderer in &self.stereo {
            renderer.clear();
        }
        for renderer in &self.fractal {
            renderer.clear();
        }
        self.oscilloscope.clear();
    }

    /// Stop retires input immediately; only bounded radial drawing survives.
    pub fn stop(&self, now: Instant, fade_when_idle: bool) {
        self.radial.stop(now, fade_when_idle);
        self.clear_non_radial();
    }

    pub fn retire_idle_fade(&self) {
        self.radial.retire_idle_fade();
    }

    pub fn advance_idle_fade(&self, now: Instant) {
        self.radial.advance_idle_fade(now);
    }

    pub fn update(&mut self, frame: &AnalysisFrame, presentation_time: Duration) {
        if frame.settings.is_none() {
            self.clear();
            return;
        }
        for renderer in &self.stereo {
            renderer.update(frame);
        }
        for renderer in &self.fractal {
            renderer.update(frame, presentation_time);
        }
        self.oscilloscope.update(frame);
        self.radial.update(frame, presentation_time);
    }

    pub fn animate(&mut self, presentation_time: Duration) -> bool {
        let mut changed = false;
        for renderer in &self.fractal {
            changed |= renderer.animate(presentation_time);
        }
        changed | self.radial.animate(presentation_time)
    }

    pub fn begin_idle_fade(&self, now: Instant) {
        self.radial.begin_idle_fade(now);
    }

    pub fn idle_fading(&self, now: Instant) -> bool {
        self.radial.idle_fading(now)
    }

    pub fn view(
        &self,
        i18n: &Arc<VisualLabels>,
        panel_id: u64,
        status: PlaybackStatus,
        options: AudioVisualizerOptions,
        background_alpha: f32,
    ) -> AnyElement {
        match Renderer::for_style(options.style) {
            Some(Renderer::Radial) => self.radial.view(i18n, panel_id, status, options),
            Some(Renderer::Stereo(index)) => self.stereo[index].view(i18n, panel_id, options),
            Some(Renderer::Fractal(index)) => self.fractal[index].view(i18n, panel_id, options),
            Some(Renderer::Oscilloscope) => {
                self.oscilloscope
                    .view(i18n, panel_id, options, background_alpha)
            }
            None => div().into_any_element(),
        }
    }
}
