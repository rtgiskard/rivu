//! Window-local visualization demand, frame consumption, and panel invalidation.
//! Business state arrives through `sync`; the animation clock never reads or
//! refreshes the application root. Panel entities are the only redraw targets.

use crate::frontend::FrontendHandle;
use crate::gui::appearance::material::plot_background_alpha;
use crate::gui::{animation_frames::AnimationFrames, layout, visualization};
#[cfg(test)]
use crate::test_support::ConfigFixture;
use gpui::{
    AnyElement, Context, Entity, Render, Subscription, WeakEntity, Window, div, prelude::*, rgb,
};
use rivu_analysis::{AnalysisFrame, DisplayDemand, VisualizerDemand};
use rivu_format::config::AudioVisualizerOptions;
use rivu_format::config::AudioVisualizerStyle;
use rivu_format::config::ConfigSettings;
use rivu_presentation::i18n::Localizer;
use rivu_protocol::model::{PlaybackStatus, Track};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum PanelKind {
    Spectrum(AudioVisualizerOptions),
    Spectrogram(AudioVisualizerOptions),
    Audio(AudioVisualizerOptions),
    Waveform(AudioVisualizerOptions),
}

impl PanelKind {
    fn from_panel(panel: &layout::Panel, config: &ConfigSettings) -> Option<Self> {
        if panel.kind != "audio_visualizer" {
            return None;
        }
        let options = panel.audio_visualizer.unwrap_or_else(|| config.into());
        Some(match options.style {
            AudioVisualizerStyle::Spectrum => Self::Spectrum(options),
            AudioVisualizerStyle::Spectrogram => Self::Spectrogram(options),
            AudioVisualizerStyle::Waveform => Self::Waveform(options),
            _ => Self::Audio(options),
        })
    }

    fn analysis(self) -> bool {
        !matches!(self, Self::Waveform(_))
    }

    fn animates(self) -> bool {
        matches!(
            self,
            Self::Spectrum(_)
                | Self::Spectrogram(_)
                | Self::Audio(AudioVisualizerOptions {
                    style: AudioVisualizerStyle::Bars
                        | AudioVisualizerStyle::Rings
                        | AudioVisualizerStyle::BarsRings
                        | AudioVisualizerStyle::FractalBeams
                        | AudioVisualizerStyle::FractalFlow
                        | AudioVisualizerStyle::SpectralWaves,
                    ..
                })
        )
    }
}

pub(in crate::gui) struct VisualizerInputs<'a> {
    pub(in crate::gui) config: Arc<ConfigSettings>,
    pub(in crate::gui) panels: &'a crate::gui::workspace::WorkspacePanels,
    pub(in crate::gui) status: PlaybackStatus,
    pub(in crate::gui) source_generation: u64,
    pub(in crate::gui) seek_revision: u64,
    pub(in crate::gui) stopped_source_generation: Option<u64>,
    pub(in crate::gui) visible: bool,
    pub(in crate::gui) shutting_down: bool,
    pub(in crate::gui) current_track_id: Option<i64>,
    pub(in crate::gui) waveform_track: Option<&'a Track>,
    pub(in crate::gui) position: f64,
    pub(in crate::gui) duration: Option<f64>,
}

/// Display time consumes accepted audio time at wall-clock speed, never inventing
/// samples during a stalled producer or catching up a hidden interval in one draw.
#[derive(Default)]
struct AnimationClock {
    source: Option<(u64, u32)>,
    latest: Option<Duration>,
    time: Duration,
    last_tick: Option<Instant>,
}

impl AnimationClock {
    fn accept(&mut self, frame: &AnalysisFrame, now: Instant) {
        if frame.settings.is_none() {
            *self = Self::default();
            return;
        }
        let source = (frame.generation, frame.sample_rate);
        let discontinuity = self.source != Some(source)
            || self.last_tick.is_none()
            || self.latest.is_none_or(|last| frame.sample_time < last);
        if discontinuity {
            self.time = frame.sample_time;
            self.last_tick = Some(now);
        }
        self.source = Some(source);
        self.latest = Some(frame.sample_time);
    }

    fn advance(&mut self, now: Instant) -> Duration {
        let elapsed = self
            .last_tick
            .replace(now)
            .map(|last| now.saturating_duration_since(last))
            .unwrap_or_default();
        if let Some(latest) = self.latest {
            self.time = self.time.saturating_add(elapsed).min(latest);
        }
        self.time
    }

    fn suspend(&mut self) {
        self.last_tick = None;
    }
}

pub(in crate::gui) struct VisualizerRuntime {
    handle: FrontendHandle,
    labels: Arc<visualization::VisualLabels>,
    parameters: visualization::VisualParameters,
    config: Arc<ConfigSettings>,
    frequency_views: visualization::FrequencyViews,
    frequency_enabled: bool,
    style_coordinator: visualization::StyleCoordinator,
    waveform: Entity<visualization::Waveform>,
    panels: HashMap<u64, PanelKind>,
    has_waveform_panel: bool,
    layout_panels: HashMap<u64, PanelKind>,
    views: HashMap<u64, Entity<VisualizerPanel>>,
    panel_revision: u64,
    demand: DisplayDemand,
    sequence: u64,
    staging: AnalysisFrame,
    needs_refresh: bool,
    presentation_pending: bool,
    visible: bool,
    shutting_down: bool,
    status: PlaybackStatus,
    source_generation: u64,
    seek_revision: u64,
    stopped_source_generation: Option<u64>,
    current_track_id: Option<i64>,
    awaiting_replacement: bool,
    position: f64,
    duration: Option<f64>,
    frame_requested: bool,
    frame_pending: bool,
    frame_generation: u64,
    frames: Entity<AnimationFrames>,
    animation_clock: AnimationClock,
    _waveform_subscription: Subscription,
}

impl VisualizerRuntime {
    pub(in crate::gui) fn new(
        handle: FrontendHandle,
        i18n: Arc<Localizer>,
        waveform: Entity<visualization::Waveform>,
        frames: Entity<AnimationFrames>,
        cx: &mut Context<Self>,
    ) -> Self {
        let config = handle.config_snapshot();
        let subscription = cx.observe(&waveform, |this, _, cx| {
            this.notify_panels(false, cx);
        });
        Self {
            handle,
            labels: visualization::visual_labels(&i18n),
            parameters: visualization::VisualParameters::from(config.as_ref()),
            config,
            frequency_views: visualization::FrequencyViews::new(),
            frequency_enabled: false,
            style_coordinator: visualization::StyleCoordinator::new(),
            waveform,
            panels: HashMap::new(),
            has_waveform_panel: false,
            layout_panels: HashMap::new(),
            views: HashMap::new(),
            panel_revision: 0,
            demand: DisplayDemand::default(),
            sequence: 0,
            staging: AnalysisFrame::default(),
            needs_refresh: false,
            presentation_pending: false,
            visible: false,
            shutting_down: false,
            status: PlaybackStatus::Stopped,
            source_generation: 0,
            seek_revision: 0,
            stopped_source_generation: None,
            current_track_id: None,
            awaiting_replacement: false,
            position: 0.0,
            duration: None,
            frame_requested: false,
            frame_pending: false,
            frame_generation: 0,
            frames,
            animation_clock: AnimationClock::default(),
            _waveform_subscription: subscription,
        }
    }

    pub(in crate::gui) fn sync(&mut self, state: VisualizerInputs<'_>, cx: &mut Context<Self>) {
        let VisualizerInputs {
            config,
            panels,
            status,
            source_generation,
            seek_revision,
            stopped_source_generation,
            visible,
            shutting_down,
            current_track_id,
            waveform_track,
            position,
            duration,
        } = state;
        let config_changed = !Arc::ptr_eq(&self.config, &config);
        if config_changed {
            self.parameters = visualization::VisualParameters::from(config.as_ref());
        }
        let visualization_changed =
            self.config.visualization_enabled != config.visualization_enabled;
        let fps_changed = self.config.animation_fps != config.animation_fps;
        let visibility_changed = self.visible != visible || self.shutting_down != shutting_down;
        let status_changed = self.status != status;
        let position_changed = self.position != position || self.duration != duration;
        let settings_changed = !rivu_analysis::AnalysisSettings::from(self.config.as_ref())
            .signal_compatible_with(rivu_analysis::AnalysisSettings::from(config.as_ref()));
        let source_changed = self.source_generation != source_generation;
        let signal_changed =
            source_changed || self.seek_revision != seek_revision || settings_changed;
        let track_changed = self.current_track_id != current_track_id;
        let stopping = status_changed && status == PlaybackStatus::Stopped;
        // The owner reports which live source was physically closed. Revision
        // arithmetic cannot distinguish coalesced seeks from an intervening load.
        let fade_on_stop = stopping
            && current_track_id.is_some()
            && !track_changed
            && stopped_source_generation == Some(self.source_generation)
            && self.visible
            && visible
            && !visualization_changed
            && config.visualization_enabled
            && !shutting_down
            && !settings_changed;
        let stop_receipt_changed = self.stopped_source_generation != stopped_source_generation;
        let invalidate = signal_changed
            || track_changed
            || visualization_changed
            || shutting_down
            || stopping
            || (status == PlaybackStatus::Stopped && stop_receipt_changed);
        let had_visible_analysis = self.panels.values().any(|kind| kind.analysis());
        let was_running = self.animating();
        let membership_changed = self.panel_revision != panels.revision
            || AudioVisualizerOptions::from(self.config.as_ref())
                != AudioVisualizerOptions::from(config.as_ref());
        let mut panels_changed = false;
        let mut layout_panels_changed = false;
        if membership_changed {
            let active = panels
                .active_panels()
                .filter_map(|panel| {
                    PanelKind::from_panel(panel, &config).map(|kind| (panel.id, kind))
                })
                .collect::<HashMap<_, _>>();
            let all = panels
                .panels()
                .filter_map(|panel| {
                    PanelKind::from_panel(panel, &config).map(|kind| (panel.id, kind))
                })
                .collect::<HashMap<_, _>>();
            panels_changed = self.panels != active;
            layout_panels_changed = self.layout_panels != all;
            if panels_changed {
                self.has_waveform_panel = active
                    .values()
                    .any(|kind| matches!(kind, PanelKind::Waveform(_)));
            }
            self.panels = active;
            self.layout_panels = all;
            self.panel_revision = panels.revision;
            self.views.retain(|id, _| self.panels.contains_key(id));
        }
        self.config = config;
        self.visible = visible;
        self.shutting_down = shutting_down;
        self.status = status;
        self.source_generation = source_generation;
        self.seek_revision = seek_revision;
        self.stopped_source_generation = stopped_source_generation;
        self.current_track_id = current_track_id;
        self.position = position;
        self.duration = duration;
        if status_changed && status == PlaybackStatus::Paused {
            self.presentation_pending = false;
            self.style_coordinator.suspend();
            self.animation_clock.suspend();
        }

        if invalidate {
            self.staging = AnalysisFrame::default();
            self.sequence = self.handle.analysis.read().sequence;
            self.needs_refresh = false;
            self.presentation_pending = false;
            self.animation_clock = AnimationClock::default();
            if visualization_changed || shutting_down {
                self.frequency_views.clear_presentation();
            } else {
                self.frequency_views.invalidate_signal();
            }
            if fade_on_stop {
                self.style_coordinator
                    .stop(Instant::now(), self.config.radial_fade_when_idle);
            } else {
                self.style_coordinator.clear();
            }
        }
        if status_changed && status != PlaybackStatus::Stopped {
            self.style_coordinator.retire_idle_fade();
        }
        if invalidate || visibility_changed || status_changed {
            // A suspension retires input, not its bounded last presentation.
            // Do not animate old targets while acquiring replacement audio.
            self.awaiting_replacement = status != PlaybackStatus::Stopped;
        }
        let enabled = self.active();
        let collecting = self.config.visualization_enabled && !self.shutting_down;
        let demand_changed =
            panels_changed || layout_panels_changed || visibility_changed || visualization_changed;
        let mut frequency_restored = false;
        if layout_panels_changed {
            let mut retained_spectrum = Vec::new();
            let mut retained_spectrogram = Vec::new();
            let mut retained_audio = Vec::new();
            for (id, kind) in &self.layout_panels {
                match kind {
                    PanelKind::Spectrum(_) => retained_spectrum.push(*id),
                    PanelKind::Spectrogram(_) => retained_spectrogram.push(*id),
                    PanelKind::Audio(options) => retained_audio.push(*options),
                    _ => {}
                }
            }
            self.frequency_views
                .retain_presentation_panels(&retained_spectrum, &retained_spectrogram);
            self.style_coordinator.retain_presentations(retained_audio);
        }
        if demand_changed {
            let spectrum_ids = self
                .panels
                .iter()
                .filter(|(_, kind)| enabled && matches!(kind, PanelKind::Spectrum(_)))
                .map(|(id, _)| *id)
                .collect::<Vec<_>>();
            let spectrogram_ids = self
                .layout_panels
                .iter()
                .filter(|(_, kind)| collecting && matches!(kind, PanelKind::Spectrogram(_)))
                .map(|(id, _)| *id)
                .collect::<Vec<_>>();
            let frequency_enabled = !spectrum_ids.is_empty() || !spectrogram_ids.is_empty();
            frequency_restored = frequency_enabled && !self.frequency_enabled
                || !spectrogram_ids.is_empty() && !self.demand.visualizer.spectrogram;
            self.frequency_enabled = frequency_enabled;
            self.frequency_views.set_enabled(frequency_enabled);
            self.frequency_views.retain_spectrum_panels(&spectrum_ids);
            self.frequency_views
                .retain_spectrogram_panels(&spectrogram_ids);
            self.frequency_views.set_presentation_visible(enabled);
            frequency_restored |= self.frequency_views.set_spectrogram_visible(
                enabled
                    && self
                        .panels
                        .values()
                        .any(|kind| matches!(kind, PanelKind::Spectrogram(_))),
            );
            frequency_restored |= self
                .frequency_views
                .set_spectrum_visible(!spectrum_ids.is_empty());
            let mut spectrum = !spectrum_ids.is_empty();
            let mut visualizer = VisualizerDemand {
                spectrogram: !spectrogram_ids.is_empty(),
                ..Default::default()
            };
            for kind in self.panels.values().filter(|_| enabled) {
                if let PanelKind::Audio(options) = kind {
                    match options.style {
                        AudioVisualizerStyle::Bars
                        | AudioVisualizerStyle::Rings
                        | AudioVisualizerStyle::BarsRings
                        | AudioVisualizerStyle::SpectralWaves => spectrum = true,
                        AudioVisualizerStyle::StereoDensity => visualizer.stereo_density = true,
                        AudioVisualizerStyle::SpatialSpectrum => visualizer.spatial_spectrum = true,
                        AudioVisualizerStyle::Oscilloscope => visualizer.pcm = true,
                        AudioVisualizerStyle::FractalBeams | AudioVisualizerStyle::FractalFlow => {
                            visualizer.band_energy = true;
                        }
                        _ => {}
                    }
                }
            }
            let demand = DisplayDemand {
                enabled: frequency_enabled
                    || enabled && self.panels.values().any(|kind| kind.analysis()),
                spectrum,
                visualizer,
            };
            retain_analysis_staging(&mut self.staging, demand);
            self.handle.set_display_demand(demand);
            self.handle.set_waveform_demand(
                collecting
                    && self
                        .layout_panels
                        .values()
                        .any(|kind| matches!(kind, PanelKind::Waveform(_))),
            );
            self.handle
                .set_waveform_presentation_visible(enabled && self.has_waveform_panel);
            if self.demand.enabled != demand.enabled {
                self.cancel_clock(cx);
            }
            self.demand = demand;
        }
        if visibility_changed || visualization_changed {
            self.needs_refresh |= enabled && self.demand.enabled;
        }
        if config_changed || demand_changed {
            let audio_changed = self.style_coordinator.sync(
                &self.parameters,
                self.panels.values().filter_map(|kind| match kind {
                    PanelKind::Audio(options) => Some(*options),
                    _ => None,
                }),
                enabled,
            );
            if self.demand.enabled {
                let frequency_changed =
                    self.frequency_enabled && self.frequency_views.configure(&self.parameters);
                self.needs_refresh |= frequency_restored || frequency_changed || audio_changed;
            } else {
                self.needs_refresh = false;
            }
        }
        if was_running != self.animating()
            || visibility_changed
            || visualization_changed
            || fps_changed
            || had_visible_analysis != self.panels.values().any(|kind| kind.analysis())
        {
            self.cancel_clock(cx);
        }
        let waveform_enabled = self.config.visualization_enabled && !self.shutting_down;
        let waveform_visible = self.active();
        self.waveform.update(cx, |waveform, cx| {
            // The waveform supplies its own timeline, even before playback knows the duration.
            let seek_enabled = waveform_visible
                && self.config.waveform_seek_enabled
                && self.has_waveform_panel
                && status != PlaybackStatus::Stopped;
            if let Some(generation) = waveform.set_seek_enabled(seek_enabled) {
                cx.emit(visualization::WaveformEvent::Cancelled { generation });
            }
            waveform.retain_panels(
                |id| {
                    // Mouse input can reach the old frame before the new source paints.
                    !source_changed
                        && !track_changed
                        && waveform_visible
                        && matches!(self.panels.get(&id), Some(PanelKind::Waveform(_)))
                },
                cx,
            );
            // Visibility retires rendering resources, not explicit scan results.
            waveform.set_enabled(waveform_enabled);
            if waveform_enabled {
                waveform.sync(waveform_track, cx);
            }
        });
        if config_changed || panels_changed || visibility_changed || status_changed || invalidate {
            self.frame_requested = self.demand.enabled;
            self.notify_panels(true, cx);
            self.notify_panels(false, cx);
        } else if position_changed {
            self.notify_panels(false, cx);
        }
        if self.active() && self.needs_refresh {
            self.analysis_available(cx);
        }
    }

    pub(in crate::gui) fn set_waveform_cursor(&mut self, position: f64, cx: &mut Context<Self>) {
        if self.position != position {
            self.position = position;
            self.notify_panels(false, cx);
        }
    }

    fn active(&self) -> bool {
        self.visible && !self.shutting_down && self.config.visualization_enabled
    }

    fn animating(&self) -> bool {
        self.active()
            && self.panels.values().any(|kind| kind.animates())
            && self.demand.enabled
            && self.status == PlaybackStatus::Playing
    }

    fn cancel_clock(&mut self, cx: &mut gpui::App) {
        self.frames.update(cx, |frames, _| {
            frames.cancel_presentation(self.frame_generation)
        });
        self.frame_generation = self.frame_generation.wrapping_add(1);
        self.frame_pending = false;
        self.animation_clock.suspend();
        self.frame_requested = false;
    }

    pub(in crate::gui) fn request_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.frame_pending
            || !self.active()
            || !self.demand.enabled
            || !self.panels.values().any(|kind| kind.analysis())
            || (!self.frame_requested
                && !self.presentation_pending
                && !self.animating()
                && !self.style_coordinator.idle_fading(Instant::now()))
        {
            return;
        }
        self.frame_pending = true;
        let owner = cx.weak_entity();
        self.frames.update(cx, |frames, cx| {
            frames.request_presentation(
                owner,
                self.frame_generation,
                self.config.animation_fps,
                window,
                cx,
            );
        });
    }

    pub(in crate::gui) fn animation_frame(
        &mut self,
        generation: u64,
        now: Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if generation != self.frame_generation {
            return;
        }
        self.frame_pending = false;
        if !self.active() || !self.demand.enabled {
            return;
        }
        self.frame_requested = false;
        self.present_analysis(now, cx);
        if self.animating() && !self.awaiting_replacement {
            let time = self.animation_clock.advance(now);
            let visuals_changed = self.frequency_enabled && self.frequency_views.animate(time);
            let audio_changed = self.style_coordinator.animate(time);
            self.notify_animation(visuals_changed, audio_changed, cx);
        } else if self.style_coordinator.idle_fading(now) {
            self.style_coordinator.advance_idle_fade(now);
            self.notify_animation(false, true, cx);
        }
        self.request_frame(window, cx);
    }

    /// Consume publications on the frontend wake path, independently of paints.
    /// Hidden configured spectrograms collect CPU history without scheduling frames.
    pub(in crate::gui) fn analysis_available(&mut self, _cx: &mut Context<Self>) {
        if self.demand.enabled && self.config.visualization_enabled && !self.shutting_down {
            self.consume_analysis();
        }
    }

    fn consume_analysis(&mut self) {
        // Suspended playback never consumes audio, including the retired Stop
        // fade. Semantic invalidations are handled by sync.
        if self.status != PlaybackStatus::Playing {
            return;
        }
        let staging = &mut self.staging;
        let sequence = &mut self.sequence;
        let needs_refresh = self.needs_refresh;
        let awaiting_replacement = self.awaiting_replacement;
        let source = staging
            .settings
            .map(|_| (staging.generation, staging.sample_rate));
        // Acceptance and the local copy share the transport's synchronous lock
        // boundary. No transport lock survives into renderer/GPU work below.
        if !self.handle.consume_current_analysis(|frame| {
            // A capture restart can discard an incomplete FFT without revoking
            // the last picture; only its continuity fence replaces that image.
            if frame.settings.is_none()
                && (awaiting_replacement || source == Some((frame.generation, frame.sample_rate)))
            {
                return false;
            }
            stage_analysis_frame(staging, sequence, needs_refresh, frame)
        }) {
            return;
        }
        self.needs_refresh = false;
        self.awaiting_replacement = false;
        self.presentation_pending = true;
        if self.frequency_enabled {
            self.frequency_views.collect(&self.staging);
        }
    }

    fn present_analysis(&mut self, now: Instant, cx: &mut Context<Self>) {
        if self.status != PlaybackStatus::Playing || !self.presentation_pending || !self.active() {
            return;
        }
        self.presentation_pending = false;
        self.awaiting_replacement = false;
        self.animation_clock.accept(&self.staging, now);
        let time = self.animation_clock.advance(now);
        if self.frequency_enabled {
            self.frequency_views.present(&self.staging, time);
        }
        self.style_coordinator.update(&self.staging, time);
        for (id, view) in &self.views {
            if let Some(kind) = self.panels.get(id)
                && kind.analysis()
            {
                view.update(cx, |_, cx| cx.notify());
            }
        }
    }

    fn notify_animation(&self, visuals: bool, audio: bool, cx: &mut Context<Self>) {
        for (id, view) in &self.views {
            let changed = self.panels.get(id).is_some_and(|kind| {
                kind.animates()
                    && match kind {
                        PanelKind::Spectrum(_) | PanelKind::Spectrogram(_) => visuals,
                        PanelKind::Audio(_) => audio,
                        PanelKind::Waveform(_) => false,
                    }
            });
            if changed {
                view.update(cx, |_, cx| cx.notify());
            }
        }
    }

    fn notify_panels(&self, analysis: bool, cx: &mut Context<Self>) {
        if !self.visible || self.shutting_down {
            return;
        }
        for (id, view) in &self.views {
            if self
                .panels
                .get(id)
                .is_some_and(|kind| kind.analysis() == analysis)
            {
                view.update(cx, |_, cx| cx.notify());
            }
        }
    }

    pub(in crate::gui) fn panel(
        &mut self,
        id: u64,
        cx: &mut Context<Self>,
    ) -> Entity<VisualizerPanel> {
        self.views
            .entry(id)
            .or_insert_with(|| {
                let owner = cx.weak_entity();
                cx.new(|_| VisualizerPanel { owner, id })
            })
            .clone()
    }

    fn render_panel(&mut self, id: u64, cx: &mut Context<Self>) -> AnyElement {
        let panel = self.panels.get(&id).copied();
        let background_alpha = match panel {
            Some(PanelKind::Spectrum(_) | PanelKind::Waveform(_))
            | Some(PanelKind::Audio(AudioVisualizerOptions {
                style: AudioVisualizerStyle::Oscilloscope,
                ..
            })) => plot_background_alpha(cx),
            _ => 1.0,
        };
        if !self.active() {
            return div()
                .size_full()
                .bg(rgb(self.config.visualization_background.rgb()).alpha(background_alpha))
                .into_any_element();
        }
        let theme = rivu_ui::theme::palette(cx);
        match panel {
            Some(PanelKind::Spectrum(options)) => {
                self.frequency_views
                    .spectrum(theme, &self.labels, id, options, background_alpha)
            }
            Some(PanelKind::Spectrogram(options)) => {
                self.frequency_views
                    .spectrogram(theme, &self.labels, id, options)
            }
            Some(PanelKind::Audio(options)) => self.style_coordinator.view(
                &self.labels,
                id,
                self.status,
                options,
                background_alpha,
            ),
            Some(PanelKind::Waveform(options)) => self.waveform.update(cx, |waveform, cx| {
                waveform.view(
                    theme,
                    &self.labels,
                    rivu_visuals::WaveformViewState {
                        panel_id: id,
                        position: self.position,
                        duration: self.duration,
                        options,
                    },
                    &self.parameters,
                    background_alpha,
                    cx,
                )
            }),
            None => div().size_full().into_any_element(),
        }
    }

    /// Called by the shell's first paint, after every panel's prepaint.
    pub(in crate::gui) fn finish_paint(&self, cx: &mut Context<Self>) {
        if self.active() && self.frequency_views.finish_prepaint() {
            // A resized panel can alter history shared by cached siblings.
            // Repaint siblings to reflect the shared history extent.
            for (id, view) in &self.views {
                if matches!(self.panels.get(id), Some(PanelKind::Spectrogram(_))) {
                    view.update(cx, |_, cx| cx.notify());
                }
            }
        }
    }

    /// Destroy the window-local presentation; temporary hide goes through sync.
    pub(in crate::gui) fn release_display_resources(&mut self, cx: &mut Context<Self>) {
        self.visible = false;
        self.cancel_clock(cx);
        self.demand = DisplayDemand::default();
        self.handle.set_display_demand(self.demand);
        self.handle.set_waveform_demand(false);
        self.handle.set_waveform_presentation_visible(false);
        self.staging = AnalysisFrame::default();
        self.needs_refresh = false;
        self.presentation_pending = false;
        self.awaiting_replacement = false;
        self.frequency_views.clear_presentation();
        self.style_coordinator.clear();
        self.frequency_enabled = false;
        self.frequency_views.set_enabled(false);
        self.frequency_views.retain_spectrogram_panels(&[]);
        self.frequency_views.retain_spectrum_panels(&[]);
        self.frequency_views.set_spectrum_visible(false);
        self.style_coordinator.sync(&self.parameters, [], false);
        self.waveform.update(cx, |waveform, cx| {
            waveform.retain_panels(|_| false, cx);
        });
    }
}

impl Drop for VisualizerRuntime {
    fn drop(&mut self) {
        self.handle.set_display_demand(DisplayDemand::default());
        self.handle.set_waveform_demand(false);
        self.handle.set_waveform_presentation_visible(false);
    }
}

pub(in crate::gui) struct VisualizerPanel {
    owner: WeakEntity<VisualizerRuntime>,
    id: u64,
}

impl Render for VisualizerPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.owner
            .update(cx, |owner, cx| owner.render_panel(self.id, cx))
            .unwrap_or_else(|_| div().into_any_element())
    }
}

pub(in crate::gui) fn retain_analysis_staging(frame: &mut AnalysisFrame, demand: DisplayDemand) {
    if !demand.enabled {
        *frame = AnalysisFrame::default();
        return;
    }
    if !demand.spectrum {
        frame.spectrum_requested = false;
        frame.frequencies_hz = Vec::new();
        frame.spectrum_db = Vec::new();
    }
    // Retain allocations still demanded by another panel, but release optional
    // snapshots immediately rather than waiting for the next worker publication.
    let visualizer = &mut frame.visualizer;
    if !demand.visualizer.stereo_density {
        visualizer.demand.stereo_density = false;
        visualizer.density = rivu_analysis::DensitySnapshot::default();
        visualizer.correlation = None;
        visualizer.balance = None;
        visualizer.side_ratio = None;
    }
    if !demand.visualizer.spatial_spectrum {
        visualizer.demand.spatial_spectrum = false;
        visualizer.spatial = rivu_analysis::SpatialSnapshot::default();
    }
    if !demand.visualizer.band_energy {
        visualizer.demand.band_energy = false;
        visualizer.band_rms = [0.0; 3];
    }
    if !demand.visualizer.pcm {
        visualizer.demand.pcm = false;
        visualizer.pcm = rivu_analysis::PcmSnapshot::default();
    }
    if !demand.visualizer.spectrogram {
        visualizer.demand.spectrogram = false;
        visualizer.spectrogram = rivu_analysis::SpectrumSnapshot::default();
    }
}

pub(in crate::gui) fn stage_analysis_frame(
    staging: &mut AnalysisFrame,
    sequence: &mut u64,
    needs_refresh: bool,
    frame: &AnalysisFrame,
) -> bool {
    if frame.sequence == *sequence
        && frame.generation == staging.generation
        && frame.settings == staging.settings
        && frame.display_token == staging.display_token
        && frame.audio_epoch == staging.audio_epoch
        && frame.audio_intent == staging.audio_intent
        && (!needs_refresh || frame.settings.is_none())
    {
        return false;
    }
    staging.clone_from(frame);
    *sequence = frame.sequence;
    true
}

#[cfg(test)]
mod tests;
