use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    hash::{Hash, Hasher},
    path::Path,
    rc::{Rc, Weak},
    sync::{Arc, OnceLock},
    time::Duration,
};

use rivu_metadata::artwork::{Artwork as LoadedArtwork, ArtworkIdentity, ArtworkManager, Source};
use rivu_protocol::model::ArtworkSource as OwnedArtworkSource;

use gpui::{
    App, Asset, Context, Entity, EntityId, ImageCache, ImageCacheError, ImageCacheItem, Img,
    ParsedSvg, Pixels, Render, RenderImage, Resource, SvgRenderer, SvgSize, Task, Window, canvas,
    div, img, prelude::*, rgb,
};

mod ambient;
pub(in crate::gui) mod cover_cache;
mod decode;

#[cfg(test)]
pub(super) use decode::tests::gif_with_corrupt_second_frame;

impl gpui::Global for decode::DecodeWorkspace {}

#[derive(Default)]
struct ArtworkImageRegistryState {
    budget: decode::Budget,
    entries: HashMap<(Arc<Path>, usize), Weak<ArtworkImageLease>>,
    decorations: [Weak<DecorationImageLease>; 6],
    retired: Vec<RetiredArtworkImage>,
    pending_retired: Option<Vec<RetiredArtworkImage>>,
    retirement_generation: u64,
    next_consumer: u64,
}

/// Shared by one window, never by the application session. Weak entries are
/// removed with their last consumer instead of retaining an idle decode cache.
#[derive(Clone, Default)]
pub(super) struct ArtworkImageRegistry(Rc<RefCell<ArtworkImageRegistryState>>);

impl ArtworkImageRegistry {
    pub(super) fn new(retained_mib: u32) -> Self {
        Self(Rc::new(RefCell::new(ArtworkImageRegistryState {
            budget: decode::Budget::new(retained_mib),
            ..ArtworkImageRegistryState::default()
        })))
    }

    pub(super) fn set_decode_budget_mib(&self, retained_mib: u32, cx: &mut App) -> bool {
        self.set_decode_budget(decode::Budget::new(retained_mib), cx)
    }

    fn set_decode_budget(&self, budget: decode::Budget, cx: &mut App) -> bool {
        let mut state = self.0.borrow_mut();
        if state.budget == budget {
            return false;
        }
        state.budget = budget;
        let ArtworkImageRegistryState {
            entries, retired, ..
        } = &mut *state;
        for owner in entries.values().filter_map(Weak::upgrade) {
            let decoded = owner.image.update(cx, |image, cx| {
                image.budget = budget;
                image.target = image
                    .demands
                    .values()
                    .copied()
                    .max()
                    .unwrap_or_else(|| decode::requested_tier(0));
                let generation = image.generation.wrapping_add(1);
                let pixels = image.take_guarded_pixels(generation);
                if image.views.is_empty() {
                    pixels.map(|retired| retired.image).collect::<Vec<_>>()
                } else {
                    image.generation = generation;
                    image.replaced.extend(pixels);
                    image.invalidate_consumers(cx);
                    Vec::new()
                }
            });
            for decoded in decoded {
                retired.push(RetiredArtworkImage::Decoded(decoded));
            }
        }
        true
    }

    fn acquire(&self, artwork: LoadedArtwork, cx: &mut App) -> Rc<ArtworkImageLease> {
        let key = (artwork.path(), artwork.max_image_bytes());
        let budget = {
            let state = self.0.borrow();
            if let Some(owner) = state.entries.get(&key).and_then(Weak::upgrade) {
                return owner;
            }
            state.budget
        };
        let owner = Rc::new(ArtworkImageLease {
            image: ArtworkImage::new(artwork, budget, Rc::downgrade(&self.0), cx),
            registry: Rc::downgrade(&self.0),
            key: key.clone(),
        });
        self.0
            .borrow_mut()
            .entries
            .insert(key, Rc::downgrade(&owner));
        owner
    }

    fn retire(&self, image: ArtworkViewImage, cx: &mut App) {
        // Measurement handles can already be held by a scene before Img starts
        // its first decode; those owners must also become terminal at the edge.
        if !image.consumers.is_empty() || image.owner.image.read(cx).item.is_some() {
            self.0
                .borrow_mut()
                .retired
                .push(RetiredArtworkImage::Artwork(image));
        } else if Rc::strong_count(&image.owner) == 1 {
            // A previously built Img may still hold the entity, not its lease.
            image.owner.image.update(cx, |image, _| {
                image.artwork = None;
            });
        }
    }

    pub(super) fn decoration(
        &self,
        index: usize,
        bytes: &'static [u8],
        cx: &mut App,
    ) -> ArtworkDecoration {
        let existing = self.0.borrow().decorations[index].upgrade();
        let owner = existing.unwrap_or_else(|| {
            Rc::new(DecorationImageLease {
                image: DecorationImage::new(bytes, cx),
                registry: Rc::downgrade(&self.0),
                index,
            })
        });
        self.0.borrow_mut().decorations[index] = Rc::downgrade(&owner);
        ArtworkDecoration {
            owner,
            images: self.clone(),
        }
    }

    /// Called by the window root's paint, including after a panel was removed.
    pub(super) fn release_retired(&self, window: &mut Window) {
        let mut state = self.0.borrow_mut();
        if state.retired.is_empty() || state.pending_retired.is_some() {
            return;
        }
        state.pending_retired = Some(std::mem::take(&mut state.retired));
        state.retirement_generation = state.retirement_generation.wrapping_add(1);
        let generation = state.retirement_generation;
        let images = self.clone();
        window.on_next_frame(move |window, cx| {
            let retired = {
                let mut state = images.0.borrow_mut();
                if state.retirement_generation != generation {
                    return;
                }
                state.pending_retired.take().unwrap_or_default()
            };
            for image in retired {
                image.release(window, cx);
            }
        });
    }

    /// Hiding/closing a window cannot wait for an unguaranteed future frame.
    pub(super) fn release_all_retired(&self, window: &mut Window, cx: &mut App) {
        let (retired, pending) = {
            let mut state = self.0.borrow_mut();
            state.retirement_generation = state.retirement_generation.wrapping_add(1);
            (
                std::mem::take(&mut state.retired),
                state.pending_retired.take().unwrap_or_default(),
            )
        };
        for image in retired.into_iter().chain(pending) {
            image.release(window, cx);
        }
        // Releasing consumer leases can acknowledge guarded replacements.
        // Those decoded-only retirements cannot enqueue further consumers.
        let acknowledged = std::mem::take(&mut self.0.borrow_mut().retired);
        for image in acknowledged {
            image.release(window, cx);
        }
    }
}

enum RetiredArtworkImage {
    Artwork(ArtworkViewImage),
    Demand(Entity<ArtworkImage>, Vec<u64>),
    Decoration(Rc<DecorationImageLease>),
    Decoded(Arc<RenderImage>),
}

impl RetiredArtworkImage {
    fn release(self, window: &mut Window, cx: &mut App) {
        match self {
            Self::Artwork(image) => image.release(window, cx),
            Self::Demand(image, consumers) => image.update(cx, |image, cx| {
                let mut demand_changed = false;
                for consumer in consumers {
                    demand_changed |= image.demands.remove(&consumer).is_some();
                    image.views.remove(&consumer);
                }
                image.flush_replaced();
                if demand_changed {
                    image.reconcile_demand(window, cx);
                }
            }),
            Self::Decoration(owner) => owner.release(window, cx),
            Self::Decoded(decoded) => cx.drop_image(decoded, Some(window)),
        }
    }
}

/// A visible style's consumer lease. Scenes hold only the local image entity,
/// never this lease, so the root can retire the last consumer at a frame edge.
pub(super) struct ArtworkDecoration {
    owner: Rc<DecorationImageLease>,
    images: ArtworkImageRegistry,
}

impl ArtworkDecoration {
    pub(super) fn image(&self) -> Img {
        let image = self.owner.image.clone();
        img(move |window: &mut Window, cx: &mut App| {
            image.update(cx, |image, cx| image.load(window, cx))
        })
    }

    pub(super) fn retire(self) {
        self.images
            .0
            .borrow_mut()
            .retired
            .push(RetiredArtworkImage::Decoration(self.owner));
    }

    pub(super) fn release(self, window: &mut Window, cx: &mut App) {
        self.owner.release(window, cx);
    }
}

struct DecorationImageLease {
    image: Entity<DecorationImage>,
    registry: Weak<RefCell<ArtworkImageRegistryState>>,
    index: usize,
}

impl DecorationImageLease {
    fn release(self: Rc<Self>, window: &mut Window, cx: &mut App) {
        if Rc::strong_count(&self) == 1 {
            self.image.update(cx, |image, cx| {
                // A scene may retain this entity after the consumer is gone.
                // Released is terminal: it must not start a fresh global load.
                image.task = None;
                let previous = std::mem::replace(&mut image.load, DecorationLoad::Released);
                if let DecorationLoad::Ready(Ok(decoded)) = previous {
                    cx.drop_image(decoded, Some(window));
                }
            });
        }
    }
}

impl Drop for DecorationImageLease {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade() {
            let mut registry = registry.borrow_mut();
            if std::ptr::eq(registry.decorations[self.index].as_ptr(), self) {
                registry.decorations[self.index] = Weak::new();
            }
        }
    }
}

enum DecorationLoad {
    Unrequested,
    Loading(HashSet<EntityId>),
    Ready(Result<Arc<RenderImage>, ImageCacheError>),
    Released,
}

/// A local, cancellable decode. ImageCacheItem accepts Resource, not SVG bytes;
/// keep the equivalent task here rather than putting bytes in the global cache.
struct DecorationImage {
    bytes: &'static [u8],
    load: DecorationLoad,
    // Kept outside load so publishing Ready cannot cancel the publishing task.
    task: Option<Task<()>>,
}

impl DecorationImage {
    fn new(bytes: &'static [u8], cx: &mut App) -> Entity<Self> {
        let image = cx.new(|_| Self {
            bytes,
            load: DecorationLoad::Unrequested,
            task: None,
        });
        cx.observe_release(&image, |image, cx| {
            if let DecorationLoad::Ready(Ok(decoded)) = &image.load {
                cx.drop_image(decoded.clone(), None);
            }
        })
        .detach();
        image
    }

    fn start(
        &mut self,
        future: impl Future<Output = Result<Arc<RenderImage>, ImageCacheError>> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let task = cx.background_executor().spawn(future);
        let task = cx.spawn(async move |this, cx| {
            let result = task.await;
            if let Err(error) = &result {
                tracing::error!(?error, "album_decoration_decode_failed");
            }
            let _ = this.update(cx, |image, cx| {
                // Clearing the owner cancels this task. An already-finished
                // worker can never publish into a different style generation.
                if let DecorationLoad::Loading(consumers) = &mut image.load {
                    for consumer in consumers.drain() {
                        App::notify(cx, consumer);
                    }
                    image.load = DecorationLoad::Ready(result);
                }
            });
        });
        self.task = Some(task);
        self.load = DecorationLoad::Loading(HashSet::new());
    }

    fn load(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        if matches!(self.load, DecorationLoad::Unrequested) {
            let renderer = cx.svg_renderer();
            let bytes = self.bytes;
            // Same 2x SVG supersampling as Image::to_image_data: these 512px
            // sources remain 1024px, with rotation performed only by the GPU.
            self.start(
                async move { renderer.render_single_frame(bytes, 1.).map_err(Into::into) },
                cx,
            );
        }
        match &mut self.load {
            DecorationLoad::Loading(consumers) => {
                consumers.insert(window.current_view());
                None
            }
            DecorationLoad::Ready(result) => Some(result.clone()),
            DecorationLoad::Unrequested | DecorationLoad::Released => None,
        }
    }
}

/// A consumer lease, deliberately separate from the ImageCache entity held by
/// GPUI elements. Old scenes must not prevent the last consumer from unloading.
struct ArtworkImageLease {
    image: Entity<ArtworkImage>,
    registry: Weak<RefCell<ArtworkImageRegistryState>>,
    key: (Arc<Path>, usize),
}

impl ArtworkImageLease {
    fn release(self: Rc<Self>, window: &mut Window, cx: &mut App) {
        if Rc::strong_count(&self) == 1 {
            self.image.update(cx, |image, cx| image.clear(window, cx));
        }
    }
}

impl Drop for ArtworkImageLease {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade() {
            registry.borrow_mut().entries.remove(&self.key);
        }
    }
}

#[derive(Clone)]
pub(super) struct ArtworkView {
    state: Rc<RefCell<ArtworkViewState>>,
    images: ArtworkImageRegistry,
}

struct ArtworkViewImage {
    // Keep the exact lookup result and its file protection per consumer even
    // when another track's immutable content path shares the decoded image.
    artwork: LoadedArtwork,
    owner: Rc<ArtworkImageLease>,
    consumers: HashMap<u64, u64>,
}

impl ArtworkViewImage {
    fn release(self, window: &mut Window, cx: &mut App) {
        if !self.consumers.is_empty() {
            self.owner.image.update(cx, |image, cx| {
                let mut demand_changed = false;
                for consumer in self.consumers.into_values() {
                    demand_changed |= image.demands.remove(&consumer).is_some();
                    image.views.remove(&consumer);
                }
                image.flush_replaced();
                // A scene handle that was never measured owns no demand to
                // remove. Its retirement must not unload another live lease.
                if demand_changed {
                    image.reconcile_demand(window, cx);
                }
            });
        }
        self.owner.release(window, cx);
    }
}

#[derive(Default)]
struct ArtworkViewState {
    current: Option<ArtworkViewImage>,
}

/// Scene-held measurement handle, deliberately not a consumer/source lease.
#[derive(Clone)]
pub(super) struct ArtworkImageSizing {
    image: Entity<ArtworkImage>,
    token: u64,
    max_side: Option<u32>,
}

impl ArtworkImageSizing {
    fn register_demand(
        &self,
        image: &mut ArtworkImage,
        side: Pixels,
        window: &mut Window,
        cx: &mut Context<ArtworkImage>,
    ) {
        if image.artwork.is_none() {
            return;
        }
        image
            .views
            .insert(self.token, (window.current_view(), image.generation));
        image.flush_replaced();
        image.request(self.token, side, self.max_side, window, cx);
    }

    /// Register measured demand before subscribing to decode completion.
    pub(super) fn request_image(
        &self,
        side: Pixels,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Img> {
        let decoded = self
            .image
            .update(cx, |image, cx| {
                self.register_demand(image, side, window, cx);
                let path = image.artwork.as_ref()?.path();
                image.load(&Resource::from(path), window, cx)
            })?
            .ok()?;
        if decoded.frame_count() == 0 {
            return None;
        }
        let mut element = img(decoded);
        element.interactivity().element_id = Some(("artwork-cover", self.image.entity_id()).into());
        Some(element)
    }

    fn request_cover(&self, window: &mut Window, cx: &mut App) {
        self.image.update(cx, |image, cx| {
            let side = image.cover_side(window.viewport_size());
            self.register_demand(image, side, window, cx);
        });
    }
}

/// A frame-local source handle, not a consumer lease or a cached Img element.
#[derive(Clone)]
pub(super) struct ArtworkSource {
    sizing: ArtworkImageSizing,
    view: Weak<RefCell<ArtworkViewState>>,
}

impl ArtworkSource {
    fn active(&self) -> bool {
        self.view.upgrade().is_some_and(|state| {
            state
                .borrow()
                .current
                .as_ref()
                .is_some_and(|image| image.consumers.get(&u64::MAX) == Some(&self.sizing.token))
        })
    }

    fn request_cover(&self, window: &mut Window, cx: &mut App) -> bool {
        let active = self.active();
        if active {
            self.sizing.request_cover(window, cx);
        }
        active
    }

    fn load_ambient(
        &self,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        if !self.active() {
            return None;
        }
        self.sizing.image.update(cx, |image, cx| {
            image.artwork.as_ref()?;
            image
                .views
                .insert(self.sizing.token, (window.current_view(), image.generation));
            image.flush_replaced();
            image.load_ambient(self.sizing.token, window, cx)
        })
    }

    pub(super) fn ambient_image(&self) -> Img {
        let source = self.clone();
        img(move |window: &mut Window, cx: &mut App| source.load_ambient(window, cx))
    }

    fn load_static(
        &self,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        if !self.request_cover(window, cx) {
            return None;
        }
        self.sizing.image.update(cx, |image, cx| {
            let path = image.artwork.as_ref()?.path();
            image.load(&Resource::from(path), window, cx)
        })
    }

    pub(super) fn static_image(&self) -> Img {
        let source = self.clone();
        img(move |window: &mut Window, cx: &mut App| source.load_static(window, cx))
    }
}

impl ArtworkView {
    pub(super) fn new(images: ArtworkImageRegistry) -> Self {
        Self {
            state: Rc::default(),
            images,
        }
    }

    pub(super) fn replace(&self, next: Option<LoadedArtwork>, cx: &mut App) -> bool {
        let mut state = self.state.borrow_mut();
        let next = match (state.current.as_mut(), next) {
            (None, None) => return false,
            (Some(current), Some(artwork)) => {
                let same_handle = current.artwork == artwork;
                if same_handle
                    || (current.owner.key.1 == artwork.max_image_bytes()
                        && current.owner.key.0 == artwork.path())
                {
                    // Artwork equality only compares the file handle. Always
                    // adopt the incoming lookup lease, even when it compares equal.
                    current.artwork = artwork;
                    return !same_handle;
                }
                Some(artwork)
            }
            (_, next) => next,
        };
        let next = next.map(|artwork| ArtworkViewImage {
            owner: self.images.acquire(artwork.clone(), cx),
            artwork,
            consumers: HashMap::new(),
        });
        if let Some(old) = std::mem::replace(&mut state.current, next) {
            self.images.retire(old, cx);
        }
        true
    }

    #[cfg(test)]
    pub(super) fn has_artwork(&self) -> bool {
        self.state.borrow().current.is_some()
    }

    #[cfg(test)]
    pub(super) fn decode_failed(&self, cx: &App) -> bool {
        self.state
            .borrow()
            .current
            .as_ref()
            .and_then(|image| {
                image
                    .owner
                    .image
                    .read(cx)
                    .item
                    .as_ref()
                    .and_then(ImageCacheItem::get)
            })
            .is_some_and(|result| result.is_err())
    }

    pub(super) fn sizing(&self, consumer: u64) -> Option<ArtworkImageSizing> {
        let mut state = self.state.borrow_mut();
        let image = state.current.as_mut()?;
        let token = *image.consumers.entry(consumer).or_insert_with(|| {
            let mut registry = self.images.0.borrow_mut();
            registry.next_consumer = registry.next_consumer.wrapping_add(1);
            registry.next_consumer
        });
        Some(ArtworkImageSizing {
            image: image.owner.image.clone(),
            token,
            max_side: None,
        })
    }

    pub(super) fn retain_consumers(&self, visible: &[u64]) {
        let mut state = self.state.borrow_mut();
        let Some(image) = state.current.as_mut() else {
            return;
        };
        let mut retired = Vec::new();
        image.consumers.retain(|consumer, token| {
            if visible.contains(consumer) {
                true
            } else {
                retired.push(*token);
                false
            }
        });
        if !retired.is_empty() {
            self.images
                .0
                .borrow_mut()
                .retired
                .push(RetiredArtworkImage::Demand(
                    image.owner.image.clone(),
                    retired,
                ));
        }
    }

    /// Cache-only readiness for consumers that own animated-image frame pacing.
    /// Loading and failed sources do not start an animation clock. Img's normal
    /// completion notification redraws the consumer when the decode becomes ready.
    pub(super) fn is_animated(&self, cx: &App) -> bool {
        let state = self.state.borrow();
        state.current.as_ref().is_some_and(|image| {
            image
                .owner
                .image
                .read(cx)
                .item
                .as_ref()
                .and_then(ImageCacheItem::get)
                .and_then(Result::ok)
                .is_some_and(|decoded| decoded.frame_count() > 1)
        })
    }

    pub(super) fn source(&self) -> Option<ArtworkSource> {
        // One atmosphere observer belongs to this view's lease, not to each
        // frame-local Img. A ready derivative no longer needs source demand.
        self.sizing(u64::MAX).map(|sizing| ArtworkSource {
            sizing,
            view: Rc::downgrade(&self.state),
        })
    }

    /// Start/use the shared decode and report readiness without copying its pixels.
    /// A transition starts only once its target is renderable, never on I/O start.
    pub(super) fn ready_static_source(
        &self,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        self.sizing(u64::MAX)?.request_cover(window, cx);
        let state = self.state.borrow();
        let image = state.current.as_ref()?;
        let ready = image.owner.image.update(cx, |cache, cx| {
            cache.load(&Resource::from(image.artwork.path()), window, cx)
        })?;
        Some(ready)
    }

    /// Observe pending/ready work only; an obsolete source must not start cold I/O.
    pub(super) fn cached_static_source(
        &self,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        // A predecessor may acknowledge retained pixels, but must not create
        // demand or start I/O if it was never decoded.
        self.state
            .borrow()
            .current
            .as_ref()?
            .owner
            .image
            .read(cx)
            .item
            .as_ref()?;
        self.sizing(u64::MAX)?.request_cover(window, cx);
        let state = self.state.borrow();
        let image = state.current.as_ref()?;
        let ready = image
            .owner
            .image
            .read(cx)
            .item
            .as_ref()?
            .use_image(window)?;
        Some(ready)
    }

    pub(super) fn clear_ambient(&self, cx: &mut App) {
        let state = self.state.borrow();
        if let Some(image) = &state.current
            && let Some(decoded) = image.owner.image.update(cx, |image, _| {
                image
                    .ambient
                    .take()
                    .and_then(|item| item.get())
                    .and_then(Result::ok)
            })
        {
            self.images
                .0
                .borrow_mut()
                .retired
                .push(RetiredArtworkImage::Decoded(decoded));
        }
    }

    pub(super) fn aspect_ratio(&self, cx: &App) -> Option<f32> {
        let state = self.state.borrow();
        let image = state.current.as_ref()?.owner.image.read(cx);
        let decoded = image.item.as_ref()?.get()?.ok()?;
        let size = decoded.size(0);
        Some(size.width.0 as f32 / size.height.0 as f32)
    }

    pub(super) fn release_all_images(&self, window: &mut Window, cx: &mut App) {
        if let Some(image) = self.state.borrow_mut().current.take() {
            image.release(window, cx);
        }
    }
}

/// Measure the laid-out surface, and keep its placeholder until a frame is ready.
pub(super) fn measured_cover(
    sizing: Option<ArtworkImageSizing>,
    max_side: Option<u32>,
    corner_radius: Pixels,
    fallback: impl FnOnce(Pixels, &Window, &App) -> Img + 'static,
) -> gpui::AnyElement {
    canvas(
        move |bounds, window, cx| {
            let mut image = sizing
                .and_then(|mut sizing| {
                    sizing.max_side = max_side;
                    sizing.request_image(bounds.size.width.max(bounds.size.height), window, cx)
                })
                .unwrap_or_else(|| fallback(bounds.size.width.min(bounds.size.height), window, cx))
                .size_full()
                .object_fit(gpui::ObjectFit::Contain)
                .rounded(corner_radius)
                .into_any_element();
            let _ = image.prepaint_as_root(bounds.origin, bounds.size.map(Into::into), window, cx);
            image
        },
        |_, mut image, window, cx| image.paint(window, cx),
    )
    .size_full()
    .into_any_element()
}

struct ArtworkSourceInfo {
    animated: bool,
    width: u32,
    height: u32,
}

impl ArtworkSourceInfo {
    fn longest(&self) -> u32 {
        self.width.max(self.height)
    }
}

struct ReplacedArtworkImage {
    image: Arc<RenderImage>,
    generation: u64,
    // Derived-only observers must not pin obsolete source pixels.
    source_pixels: bool,
}

/// One immutable content path, shared maximum demand, and one in-flight decode.
struct ArtworkImage {
    // None is terminal: scene-held entities cannot reload or protect old files.
    artwork: Option<LoadedArtwork>,
    budget: decode::Budget,
    item: Option<ImageCacheItem>,
    tier: u32,
    target: u32,
    pending: Option<(u32, ImageCacheItem)>,
    source: Arc<OnceLock<ArtworkSourceInfo>>,
    failed_tier: Option<u32>,
    demands: HashMap<u64, u32>,
    views: HashMap<u64, (EntityId, u64)>,
    generation: u64,
    replaced: Vec<ReplacedArtworkImage>,
    downgrade: Option<(u32, Task<()>)>,
    registry: Weak<RefCell<ArtworkImageRegistryState>>,
    ambient: Option<ImageCacheItem>,
}

impl ArtworkImage {
    fn new(
        artwork: LoadedArtwork,
        budget: decode::Budget,
        registry: Weak<RefCell<ArtworkImageRegistryState>>,
        cx: &mut App,
    ) -> Entity<Self> {
        let image = cx.new(|_| Self {
            artwork: Some(artwork),
            budget,
            item: None,
            ambient: None,
            tier: decode::requested_tier(0),
            target: decode::requested_tier(0),
            pending: None,
            source: Arc::default(),
            failed_tier: None,
            demands: HashMap::new(),
            views: HashMap::new(),
            generation: 0,
            replaced: Vec::new(),
            downgrade: None,
            registry,
        });
        cx.observe_release(&image, |image, cx| {
            for decoded in image.take_pixels() {
                cx.drop_image(decoded, None);
            }
        })
        .detach();
        image
    }

    fn take_pixels(&mut self) -> impl Iterator<Item = Arc<RenderImage>> + use<> {
        self.take_guarded_pixels(self.generation)
            .map(|retired| retired.image)
    }

    fn take_guarded_pixels(
        &mut self,
        generation: u64,
    ) -> impl Iterator<Item = ReplacedArtworkImage> + use<> {
        let ambient = self
            .ambient
            .take()
            .and_then(|item| item.get())
            .and_then(Result::ok)
            .map(|image| ReplacedArtworkImage {
                image,
                generation,
                source_pixels: false,
            });
        self.take_source_pixels()
            .map(move |image| ReplacedArtworkImage {
                image,
                generation,
                source_pixels: true,
            })
            .chain(ambient)
            .chain(
                std::mem::take(&mut self.replaced)
                    .into_iter()
                    .map(move |mut retired| {
                        retired.generation = generation;
                        retired
                    }),
            )
    }

    fn take_source_pixels(&mut self) -> impl Iterator<Item = Arc<RenderImage>> + use<> {
        self.downgrade = None;
        self.failed_tier = None;
        [self.item.take(), self.pending.take().map(|(_, item)| item)]
            .into_iter()
            .filter_map(|item| item.and_then(|item| item.get()).and_then(Result::ok))
    }

    fn clear(&mut self, window: &mut Window, cx: &mut App) {
        self.artwork = None;
        for decoded in self.take_pixels() {
            cx.drop_image(decoded, Some(window));
        }
    }

    fn cover_side(&self, viewport: gpui::Size<Pixels>) -> Pixels {
        let Some(source) = self.source.get() else {
            // Bootstrap at viewport resolution, then promote once decode has
            // supplied the exact oriented source dimensions.
            return viewport.width.max(viewport.height);
        };
        let longest = source.longest() as f32;
        (viewport.width * (longest / source.width as f32))
            .max(viewport.height * (longest / source.height as f32))
    }

    fn request(
        &mut self,
        consumer: u64,
        side: Pixels,
        max_side: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.artwork.is_none() {
            return;
        }
        let physical = (f32::from(side).max(0.) * window.scale_factor()).ceil() as u32;
        let physical = physical.min(max_side.unwrap_or(u32::MAX));
        let tier = decode::requested_tier(physical);
        if self.demands.insert(consumer, tier) != Some(tier) {
            self.reconcile_demand(window, cx);
        }
    }

    fn reconcile_demand(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.artwork.is_none() {
            return;
        }
        let Some(target) = self.demands.values().copied().max() else {
            // The scene that used these pixels has already crossed a frame edge.
            self.target = decode::requested_tier(0);
            for decoded in self.take_source_pixels() {
                cx.drop_image(decoded, Some(window));
            }
            return;
        };
        self.flush_replaced();
        if self.source.get().is_some_and(|source| source.animated) {
            self.downgrade = None;
            self.target = target;
            return;
        }
        if target >= self.target || self.item.is_none() {
            self.downgrade = None;
            self.target = target;
        } else if self.downgrade.as_ref().map(|(tier, _)| *tier) != Some(target) {
            let timer = cx.background_executor().timer(Duration::from_millis(300));
            self.downgrade = Some((
                target,
                cx.spawn_in(window, async move |this, cx| {
                    timer.await;
                    let _ = this.update_in(cx, |image, window, _| {
                        image.target = target;
                        image.downgrade = None;
                        window.refresh();
                    });
                }),
            ));
        }
    }

    fn decode_item(&self, tier: u32, cx: &mut App) -> ImageCacheItem {
        let artwork = self.artwork.as_ref().expect("live artwork source").clone();
        let budget = self.budget;
        let source = Arc::clone(&self.source);
        if !cx.has_global::<decode::DecodeWorkspace>() {
            cx.set_global(decode::DecodeWorkspace::default());
        }
        let decoder = cx.global::<decode::DecodeWorkspace>().clone();
        ImageCacheItem::from_future(
            async move {
                // Hold the source lease throughout background I/O/decode.
                let mut workspace = decoder.acquire().await;
                let result =
                    workspace.load(&artwork.path(), artwork.max_image_bytes(), budget, tier);
                if let Err(error) = &result {
                    tracing::error!(?error, "artwork_decode_failed");
                }
                result.map(|decoded| {
                    source.get_or_init(|| ArtworkSourceInfo {
                        animated: decoded.animated,
                        width: decoded.source_dimensions.0,
                        height: decoded.source_dimensions.1,
                    });
                    decoded.image
                })
            },
            cx,
        )
    }

    fn invalidate_consumers(&self, cx: &mut App) {
        if self.views.is_empty() {
            return;
        }
        let views: HashSet<_> = self.views.values().map(|(view, _)| *view).collect();
        // Promotion happens inside prepaint. A synchronous notify there marks
        // cached views dirty but does not schedule a frame for their new ACKs.
        cx.defer(move |cx| {
            for view in views {
                cx.notify(view);
            }
        });
    }

    fn flush_replaced(&mut self) {
        if self.replaced.is_empty() {
            return;
        }
        let acknowledged = self
            .views
            .values()
            .map(|(_, generation)| *generation)
            .min()
            .unwrap_or(self.generation);
        let source_acknowledged = self
            .views
            .iter()
            .filter(|(consumer, _)| self.demands.contains_key(*consumer))
            .map(|(_, (_, generation))| *generation)
            .min()
            .unwrap_or(self.generation);
        let mut index = 0;
        while index < self.replaced.len() {
            let retired = &self.replaced[index];
            let acknowledged = if retired.source_pixels {
                source_acknowledged
            } else {
                acknowledged
            };
            if retired.generation <= acknowledged {
                let retired = self.replaced.swap_remove(index);
                self.retire_pixels(retired.image);
            } else {
                index += 1;
            }
        }
    }

    fn retire_pixels(&self, decoded: Arc<RenderImage>) {
        if let Some(registry) = self.registry.upgrade() {
            registry
                .borrow_mut()
                .retired
                .push(RetiredArtworkImage::Decoded(decoded));
        }
    }

    fn load_ambient(
        &mut self,
        consumer: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        if self.ambient.is_none() {
            self.request(consumer, gpui::px(64.), None, window, cx);
            let source =
                match self.load(&Resource::from(self.artwork.as_ref()?.path()), window, cx)? {
                    Ok(source) => source,
                    Err(error) => return Some(Err(error)),
                };
            self.ambient = Some(ImageCacheItem::from_future(
                async move { Ok(ambient::filtered(&source)) },
                cx,
            ));
        }
        let ready = self.ambient.as_ref()?.use_image(window);
        if ready.is_some() && self.demands.remove(&consumer).is_some() {
            self.flush_replaced();
            if self.demands.is_empty() {
                self.target = decode::requested_tier(0);
                // The derivative owns its pixels. Source-only pixels may still
                // belong to the old scene, so retire them at the normal fence.
                for decoded in self.take_source_pixels() {
                    self.retire_pixels(decoded);
                }
            } else {
                self.reconcile_demand(window, cx);
            }
        }
        ready
    }
}

impl ImageCache for ArtworkImage {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        let artwork = self.artwork.as_ref()?;
        debug_assert_eq!(resource, &Resource::from(artwork.path()));
        if self.item.is_none() {
            self.tier = self.target;
            self.item = Some(self.decode_item(self.tier, cx));
        }
        let current = self.item.as_ref()?.use_image(window)?;
        // Animated sources always use their original frames, independent of tier.
        if self.source.get().is_some_and(|source| source.animated) {
            return Some(current);
        }
        let Ok(mut current) = current else {
            return Some(current);
        };
        if let Some((tier, pending)) = &self.pending
            && let Some(result) = pending.use_image(window)
        {
            let tier = *tier;
            let (_, pending) = self.pending.take().expect("completed pending decode");
            let useful = if self.tier < self.target {
                tier > self.tier
            } else {
                tier >= self.target && tier < self.tier
            };
            if let Ok(decoded) = result {
                if useful {
                    self.generation = self.generation.wrapping_add(1);
                    self.item = Some(pending);
                    self.replaced.push(ReplacedArtworkImage {
                        image: std::mem::replace(&mut current, decoded),
                        generation: self.generation,
                        source_pixels: true,
                    });
                    // A cached sibling may never have requested this pending load.
                    // Invalidate every measured consumer, and retain its old atlas
                    // pixels until all consumers have prepainted the new generation.
                    self.invalidate_consumers(cx);
                    self.flush_replaced();
                    self.tier = tier;
                    self.failed_tier = None;
                } else {
                    self.retire_pixels(decoded);
                }
            } else {
                self.failed_tier = Some(tier);
            }
        }
        let size = current.size(0);
        let side = size.width.0.max(size.height.0) as u32;
        let native_satisfies = self
            .source
            .get()
            .is_some_and(|source| source.longest() == side && self.target >= side);
        if self.pending.is_none()
            && !native_satisfies
            && self.tier != self.target
            && self.failed_tier != Some(self.target)
        {
            self.pending = Some((self.target, self.decode_item(self.target, cx)));
            self.pending.as_ref().unwrap().1.use_image(window);
        }
        // Never replace a usable old image with a loading or failed upgrade.
        Some(Ok(current))
    }
}

pub(super) fn owned_artwork_source(source: &OwnedArtworkSource) -> Source<'_> {
    Source {
        id: source.id,
        fingerprint: source.fingerprint.as_deref(),
        path: &source.path,
    }
}

pub(super) struct ArtworkDemand {
    pub(super) artwork: Option<LoadedArtwork>,
    pub(super) resolved: bool,
    pub(super) load: Option<OwnedArtworkSource>,
}

/// One physical executor load; the consumer owns the latest demand.
#[derive(Default)]
pub(super) struct ArtworkLoader {
    active: Option<ArtworkIdentity>,
    negative: Option<ArtworkIdentity>,
}

impl ArtworkLoader {
    pub(super) fn resolve(
        &mut self,
        manager: &ArtworkManager,
        source: Option<Source<'_>>,
    ) -> ArtworkDemand {
        self.retain_negative(source);
        let Some(source) = source else {
            return ArtworkDemand {
                artwork: None,
                resolved: true,
                load: None,
            };
        };
        if let Some(artwork) = manager.cached_result(source) {
            self.negative = artwork.is_none().then(|| ArtworkIdentity::new(source));
            return ArtworkDemand {
                artwork,
                resolved: true,
                load: None,
            };
        }
        ArtworkDemand {
            artwork: None,
            resolved: false,
            load: self.prepare(source),
        }
    }

    /// A visible consumer owns its completed miss independently of cache eviction.
    /// This is demand state, not a lease on a shared cache entry.
    pub(super) fn retain_negative(&mut self, source: Option<Source<'_>>) {
        if !source.is_some_and(|source| {
            self.negative
                .as_ref()
                .is_some_and(|identity| identity.matches(source))
        }) {
            self.negative = None;
        }
    }

    pub(super) fn remember_result(&mut self, identity: ArtworkIdentity, positive: bool) {
        self.negative = (!positive).then_some(identity);
    }

    /// Reserve a worker for a source already checked by the caller.
    pub(super) fn prepare(&mut self, source: Source<'_>) -> Option<OwnedArtworkSource> {
        if self.active.is_some()
            || self
                .negative
                .as_ref()
                .is_some_and(|identity| identity.matches(source))
        {
            return None;
        }
        self.active = Some(ArtworkIdentity::new(source));
        Some(OwnedArtworkSource {
            id: source.id,
            fingerprint: source.fingerprint.map(str::to_owned),
            path: source.path.to_owned(),
        })
    }

    pub(super) fn finish(&mut self, source: Source<'_>) -> Option<ArtworkIdentity> {
        self.active.take_if(|identity| identity.matches(source))
    }
}

// Final BGRA images are memory-only. Limit both key count and bytes, including
// pending assets, so resizing cannot queue unbounded unique-size work.
const DEFAULT_ARTWORK_MAX_SIDE: u32 = 2048;
const DEFAULT_ARTWORK_MAX_ENTRIES: usize = 16;
const DEFAULT_ARTWORK_MAX_BYTES: u64 = 32 * 1024 * 1024;

fn default_artwork_side(side: Pixels, scale: f32) -> u32 {
    (f32::from(side).max(0.) * scale)
        .ceil()
        .clamp(1., DEFAULT_ARTWORK_MAX_SIDE as f32) as u32
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum DefaultArtworkKey {
    Cover(u32),
    Atmosphere,
}

impl DefaultArtworkKey {
    fn side(self) -> u32 {
        match self {
            Self::Cover(side) => side,
            Self::Atmosphere => ambient::SIDE,
        }
    }
}

#[derive(Default)]
struct DefaultArtworkSizes {
    recent: VecDeque<DefaultArtworkKey>,
    bytes: u64,
}

impl DefaultArtworkSizes {
    fn touch(&mut self, key: DefaultArtworkKey) -> bool {
        if self.recent.back() == Some(&key) {
            return true;
        }
        let Some(index) = self.recent.iter().position(|&cached| cached == key) else {
            return false;
        };
        self.recent.remove(index);
        self.recent.push_back(key);
        true
    }

    fn evict_for(&mut self, key: DefaultArtworkKey) -> Option<DefaultArtworkKey> {
        if self.recent.len() < DEFAULT_ARTWORK_MAX_ENTRIES
            && self.bytes + u64::from(key.side()).pow(2) * 4 <= DEFAULT_ARTWORK_MAX_BYTES
        {
            return None;
        }
        let evicted = self.recent.pop_front()?;
        self.bytes -= u64::from(evicted.side()).pow(2) * 4;
        Some(evicted)
    }

    fn insert(&mut self, key: DefaultArtworkKey) {
        self.bytes += u64::from(key.side()).pow(2) * 4;
        self.recent.push_back(key);
    }
}

struct DefaultArtworkRasterizer {
    renderer: SvgRenderer,
    // The lock is async and acquired only by background asset futures. There is
    // one rasterization at a time, not one worker per card or size.
    parsed: futures::lock::Mutex<Option<ParsedSvg>>,
}

#[derive(Clone)]
struct DefaultArtworkSource {
    key: DefaultArtworkKey,
    rasterizer: Arc<DefaultArtworkRasterizer>,
}

impl Hash for DefaultArtworkSource {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key.hash(state);
        Arc::as_ptr(&self.rasterizer).hash(state);
    }
}

struct DefaultArtworkBitmap;

impl Asset for DefaultArtworkBitmap {
    type Source = DefaultArtworkSource;
    type Output = Result<Arc<RenderImage>, ImageCacheError>;

    fn load(
        source: Self::Source,
        _: &mut App,
    ) -> impl Future<Output = Self::Output> + Send + 'static {
        Self::rasterize(source)
    }
}

impl DefaultArtworkBitmap {
    async fn rasterize(source: DefaultArtworkSource) -> Result<Arc<RenderImage>, ImageCacheError> {
        let result = async {
            let mut parsed = source.rasterizer.parsed.lock().await;
            if parsed.is_none() {
                *parsed = Some(
                    source
                        .rasterizer
                        .renderer
                        .parse_svg(rivu_presentation::DEFAULT_ARTWORK_SVG)?,
                );
            }
            let side = source.key.side() as i32;
            let image = source.rasterizer.renderer.render_parsed(
                parsed.as_ref().expect("parsed default artwork"),
                SvgSize::ExactSize(gpui::size(
                    gpui::DevicePixels(side),
                    gpui::DevicePixels(side),
                )),
            )?;
            Ok(match source.key {
                DefaultArtworkKey::Cover(_) => image,
                DefaultArtworkKey::Atmosphere => ambient::filtered(&image),
            })
        }
        .await;
        if let Err(error) = &result {
            tracing::error!(?error, key = ?source.key, "default_artwork_raster_failed");
        }
        result
    }
}

struct DefaultArtworkCache {
    sizes: DefaultArtworkSizes,
    rasterizer: Arc<DefaultArtworkRasterizer>,
}

impl DefaultArtworkCache {
    fn new(cx: &mut App) -> Entity<Self> {
        let renderer = cx.svg_renderer();
        let cache = cx.new(|_| Self {
            sizes: DefaultArtworkSizes::default(),
            rasterizer: Arc::new(DefaultArtworkRasterizer {
                renderer,
                parsed: futures::lock::Mutex::new(None),
            }),
        });
        cx.observe_release(&cache, |cache, cx| {
            for &key in &cache.sizes.recent {
                let source = cache.source(key);
                let result = cx.fetch_asset::<DefaultArtworkBitmap>(&source);
                cx.remove_asset::<DefaultArtworkBitmap>(&source);
                if let Some(Ok(image)) = result {
                    cx.drop_image(image, None);
                }
            }
        })
        .detach();
        cache
    }

    fn source(&self, key: DefaultArtworkKey) -> DefaultArtworkSource {
        DefaultArtworkSource {
            key,
            rasterizer: Arc::clone(&self.rasterizer),
        }
    }

    fn load(
        &mut self,
        key: DefaultArtworkKey,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        if !self.sizes.touch(key) {
            while let Some(evicted) = self.sizes.evict_for(key) {
                let source = self.source(evicted);
                let result = cx.fetch_asset::<DefaultArtworkBitmap>(&source);
                // Removing the Asset cancels a pending load, including waiters
                // for the rasterizer. Immutable keys never replace another size.
                cx.remove_asset::<DefaultArtworkBitmap>(&source);
                if let Some(Ok(image)) = result {
                    // Keep the old scene's image until the frame boundary.
                    window.on_next_frame(move |window, cx| {
                        cx.drop_image(image, Some(window));
                    });
                }
            }
            self.sizes.insert(key);
        }
        window.use_asset::<DefaultArtworkBitmap>(&self.source(key), cx)
    }
}

/// Square/circular consumers share size-keyed immutable background assets.
#[derive(Clone)]
pub(super) struct DefaultArtwork {
    fallback: gpui::SharedString,
    cache: Entity<DefaultArtworkCache>,
    circular: bool,
}

impl DefaultArtwork {
    pub(super) fn new(i18n: &rivu_presentation::i18n::Localizer, cx: &mut App) -> Self {
        Self {
            fallback: i18n.text("artwork-unavailable").to_owned().into(),
            cache: DefaultArtworkCache::new(cx),
            circular: false,
        }
    }

    pub(super) fn circular(&self) -> Self {
        Self {
            fallback: self.fallback.clone(),
            cache: self.cache.clone(),
            circular: true,
        }
    }

    pub(super) fn ready(
        &self,
        side: Pixels,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        let side = default_artwork_side(side, window.scale_factor());
        self.cache.update(cx, |cache, cx| {
            cache.load(DefaultArtworkKey::Cover(side), window, cx)
        })
    }

    #[cfg(test)]
    pub(super) fn assert_composed_cover(&self, cx: &mut App, expected: bool) {
        let cache = self.cache.read(cx);
        if !expected {
            assert!(
                cache.sizes.recent.is_empty(),
                "pending artwork requested fallback"
            );
            return;
        }
        assert_eq!(cache.sizes.recent.len(), 1);
        let key = cache.sizes.recent[0];
        assert!(matches!(key, DefaultArtworkKey::Cover(_)));
        let source = cache.source(key);
        // fetch_asset starts an absent load: check presence before inspecting pixels.
        assert!(cx.has_asset::<DefaultArtworkBitmap>(&source));
        let image = cx
            .fetch_asset::<DefaultArtworkBitmap>(&source)
            .unwrap()
            .unwrap();
        let (pixels, _) = image.as_bytes(0).unwrap().as_chunks::<4>();
        assert!(pixels.iter().any(|pixel| pixel[3] != 0));
    }

    /// A real source owns the surface while loading. Missing or terminally
    /// failed sources use the shared SVG with the same atmosphere processing.
    pub(super) fn background_pixels(
        &self,
        source: Option<&ArtworkSource>,
        ambient: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        if let Some(source) = source {
            let result = if ambient {
                source.load_ambient(window, cx)
            } else {
                source.load_static(window, cx)
            };
            if !matches!(result, Some(Err(_))) {
                return result;
            }
        }
        if ambient {
            self.cache.update(cx, |cache, cx| {
                cache.load(DefaultArtworkKey::Atmosphere, window, cx)
            })
        } else {
            let viewport = window.viewport_size();
            self.ready(viewport.width.max(viewport.height), window, cx)
        }
    }

    pub(super) fn background_image(&self, source: Option<ArtworkSource>, ambient: bool) -> Img {
        let fallback = self.clone();
        img(move |window: &mut Window, cx: &mut App| {
            fallback.background_pixels(source.as_ref(), ambient, window, cx)
        })
    }

    pub(super) fn image(
        &self,
        theme: &'static rivu_format::palette::Palette,
        side: Pixels,
        window: &Window,
    ) -> Img {
        let side = default_artwork_side(side, window.scale_factor());
        let cache = self.cache.clone();
        let fallback = self.fallback.clone();
        img(move |window: &mut Window, cx: &mut App| {
            cache.update(cx, |cache, cx| {
                cache.load(DefaultArtworkKey::Cover(side), window, cx)
            })
        })
        .with_fallback(move || rivu_ui::caption(theme, fallback.clone()).into_any_element())
    }
}

impl Render for DefaultArtwork {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = rivu_ui::theme::palette(cx);
        let cache = self.cache.clone();
        let fallback = self.fallback.clone();
        div()
            .size_full()
            .rounded_md()
            .when(self.circular, |view| view.rounded_full())
            .overflow_hidden()
            .bg(rgb(theme.bg))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let artwork = DefaultArtwork {
                            fallback,
                            cache,
                            circular: false,
                        };
                        let mut image = artwork
                            .image(theme, bounds.size.width, window)
                            .size(bounds.size.width)
                            .into_any_element();
                        let _ = image.prepaint_as_root(
                            bounds.origin,
                            gpui::size(bounds.size.width, bounds.size.width).map(Into::into),
                            window,
                            cx,
                        );
                        image
                    },
                    |_, mut image, window, cx| image.paint(window, cx),
                )
                .size_full()
                .aspect_ratio(1.),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests;
