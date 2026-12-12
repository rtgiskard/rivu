//! One atmosphere consumer, independent of whether an artwork panel is present.
use super::material::MaterialAppearance;
use crate::gui::artwork::{
    ArtworkImageRegistry, ArtworkLoader, ArtworkSource, ArtworkView, cover_cache::CoverBlurCache,
    owned_artwork_source,
};
use gpui::{App, Context, RenderImage, Window};
use rivu_format::config::MaterialPreset;
use rivu_metadata::artwork::{Artwork, ArtworkManager};
use rivu_protocol::model::Track;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

pub(in crate::gui) struct Atmosphere {
    manager: Arc<ArtworkManager>,
    loader: ArtworkLoader,
    view: ArtworkView,
    previous: ArtworkView,
    pub(super) cover_blur: CoverBlurCache,
    material: Option<MaterialPreset>,
    transition_enabled: bool,
    transition_started: Option<Instant>,
    generation: u64,
    track: Option<Track>,
    enabled: bool,
}

impl Atmosphere {
    pub(in crate::gui) fn new(manager: Arc<ArtworkManager>, images: ArtworkImageRegistry) -> Self {
        Self {
            manager,
            loader: ArtworkLoader::default(),
            view: ArtworkView::new(images.clone()),
            cover_blur: CoverBlurCache::default(),
            previous: ArtworkView::new(images),
            material: None,
            transition_enabled: false,
            transition_started: None,
            generation: 0,
            track: None,
            enabled: false,
        }
    }

    /// Reconcile material resources and transition ownership as one update.
    /// Knob updates within one material keep its current transition clock.
    pub(in crate::gui) fn sync(
        &mut self,
        track: Option<&Track>,
        material: MaterialPreset,
        transition_seconds: f32,
        visible: bool,
        playback_visible: bool,
        cx: &mut Context<Self>,
    ) {
        let enabled = material.spec().artwork_demand(visible, playback_visible);
        let transition_enabled = material.is_texture() && transition_seconds > 0.;
        let material_changed = self.material.replace(material) != Some(material);
        let transition_disabled = self.transition_enabled && !transition_enabled;
        self.transition_enabled = transition_enabled;
        if (material_changed || transition_disabled) && self.clear_previous(cx) {
            cx.notify();
        }
        let switched = match (&self.track, track) {
            (Some(old), Some(new)) => old.id != new.id || old.fingerprint != new.fingerprint,
            (None, None) => false,
            _ => true,
        };
        let path_changed = self
            .track
            .as_ref()
            .zip(track)
            .is_some_and(|(old, new)| old.path != new.path);
        if switched || path_changed || self.enabled != enabled {
            self.generation = self.generation.wrapping_add(1);
        }
        if switched || self.enabled && !enabled {
            self.clear_previous(cx);
            if switched && self.enabled && enabled && self.transition_enabled && track.is_some() {
                // Move the existing lease, never a bitmap or a composite frame.
                // A second switch discards the older predecessor first.
                std::mem::swap(&mut self.view, &mut self.previous);
            } else {
                self.view.clear_ambient(cx);
                self.view.replace(None, cx);
            }
        }
        if switched || path_changed {
            self.track = track.cloned();
        }
        self.enabled = enabled;
        self.prepare(cx);
    }

    fn prepare(&mut self, cx: &mut Context<Self>) {
        if !self.enabled {
            self.loader.retain_negative(None);
            return;
        }
        let demand = self.loader.resolve(
            &self.manager,
            self.track.as_ref().map(crate::artwork_source),
        );
        self.apply_target(demand.artwork, demand.resolved, cx);
        if let Some(source) = demand.load {
            self.start(source, cx);
        }
    }

    fn clear_previous(&mut self, cx: &mut App) -> bool {
        self.transition_started = None;
        self.previous.clear_ambient(cx);
        self.previous.replace(None, cx)
    }

    fn apply_target(&mut self, artwork: Option<Artwork>, resolved: bool, cx: &mut Context<Self>) {
        // Keep the predecessor only while a real target is pending/transitioning.
        // A missing cover or failed lookup must not display another track's art.
        let cleared = artwork.is_none() && resolved && self.clear_previous(cx);
        let replaced = self.view.replace(artwork, cx);
        if replaced {
            self.transition_started = None;
        }
        if cleared || replaced {
            cx.notify();
        }
    }

    fn start(&mut self, source: rivu_protocol::model::ArtworkSource, cx: &mut Context<Self>) {
        let manager = Arc::clone(&self.manager);
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let (source, artwork) = cx
                .background_executor()
                .spawn(async move {
                    let artwork = manager.load(owned_artwork_source(&source));
                    (source, artwork)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(identity) = this.loader.finish(owned_artwork_source(&source)) else {
                    return;
                };
                if this.enabled
                    && this.generation == generation
                    && this
                        .track
                        .as_ref()
                        .is_some_and(|track| identity.matches(crate::artwork_source(track)))
                {
                    this.loader.remember_result(identity, artwork.is_some());
                    this.apply_target(artwork, true, cx);
                } else {
                    this.prepare(cx);
                }
            });
        })
        .detach();
    }

    pub(in crate::gui) fn source(&self) -> Option<ArtworkSource> {
        self.view.source()
    }

    /// Previous/current full-resolution sources plus the current source's weight.
    /// Call from the root render via `Entity::update`. The GPUI executor clock
    /// drives only live fades; pending decodes notify through the image cache.
    pub(in crate::gui) fn transition_sources(
        &mut self,
        duration: Duration,
        motion: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Option<Arc<RenderImage>>, Option<Arc<RenderImage>>, f32) {
        if !self.enabled {
            self.clear_previous(cx);
            return (None, None, 1.);
        }
        let animate =
            self.transition_enabled && motion && !cx.reduce_motion() && !duration.is_zero();
        if !animate {
            self.clear_previous(cx);
        }
        let current = match self.view.ready_static_source(window, cx) {
            Some(Ok(image)) => Some(image),
            Some(Err(_)) => {
                // Preserve the terminal decode error in its cache lease so a
                // render cannot restart it; release only the now-wrong old art.
                self.clear_previous(cx);
                return (None, None, 1.);
            }
            None => None,
        };
        if !animate {
            return (None, current, 1.);
        }
        let previous = match self.previous.cached_static_source(window, cx) {
            Some(Ok(image)) => Some(image),
            Some(Err(_)) => {
                self.clear_previous(cx);
                None
            }
            None => None,
        };
        let Some(previous) = previous else {
            // Do not revive an undecoded predecessor after the target is visible.
            if current.is_some() {
                self.clear_previous(cx);
            }
            return (None, current, 1.);
        };
        let Some(current) = current else {
            return (Some(previous), None, 0.);
        };
        let now = cx.background_executor().now();
        let start = *self.transition_started.get_or_insert(now);
        let phase =
            (now.duration_since(start).as_secs_f64() / duration.as_secs_f64()).min(1.) as f32;
        if phase >= 1. {
            self.clear_previous(cx);
            return (None, Some(current), 1.);
        }
        window.request_animation_frame();
        (Some(previous), Some(current), phase)
    }

    pub(in crate::gui) fn release(&mut self, window: &mut Window, cx: &mut App) {
        self.enabled = false;
        self.cover_blur.clear(window);
        self.loader.retain_negative(None);
        self.generation = self.generation.wrapping_add(1);
        self.transition_started = None;
        self.view.clear_ambient(cx);
        self.view.release_all_images(window, cx);
        self.previous.clear_ambient(cx);
        self.previous.release_all_images(window, cx);
    }
}

#[cfg(test)]
pub(super) fn color_cover(path: &std::path::Path, red: u8) {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(2, 2, image::Rgba([red, 0, 0, 255]))
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    let bytes = bytes.into_inner();
    rivu_metadata::artwork::test_support::pictures_wav(path, 3, &[(&bytes, bytes.len(), 3)]);
}

#[cfg(test)]
mod tests;
