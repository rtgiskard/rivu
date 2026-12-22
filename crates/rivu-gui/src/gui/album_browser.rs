use rivu_metadata::artwork::{Artwork as LoadedArtwork, ArtworkIdentity, ArtworkManager};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, VecDeque},
    ops::Range,
    rc::Rc,
    sync::Arc,
    time::Instant,
};

use gpui::{prelude::*, *};

use crate::frontend::FrontendHandle;
use rivu_presentation::track::track_title;
use rivu_protocol::{
    model::{AlbumKey, AlbumSort, ArtworkSource, CollectionDestination, CollectionSource, Command},
    response::QueryRevisions,
};

use super::{
    artwork::{
        ArtworkImageRegistry, ArtworkLoader, ArtworkView, DefaultArtwork, measured_cover,
        owned_artwork_source,
    },
    components::{
        search::{SearchScope, new_search},
        track::{TrackMarker, TrackText, track_list_row},
    },
    list_interaction::{ContentDrag, ContentMenuRequest, TrackSource},
    scrolling::ScrollViews,
};
use rivu_ui::{
    ButtonTooltip, IconButton, IconButtonDensity, IconButtonGroup, IconButtonStyle, VirtualList,
    caption, column, panel_surface,
    refresh::RefreshWake,
    row,
    search::{SearchEvent, SearchField},
};

mod model;
use model::{AlbumModel, DataChange, Published, Request};

const ALBUM_TITLE_LINE: f32 = 1.25;
const ALBUM_ARTIST_LINE: f32 = 1.125;

#[derive(Clone, Copy, PartialEq)]
struct AlbumGridLayout {
    columns: usize,
    artwork_size: Pixels,
    metadata_lift: Pixels,
    row_height: Pixels,
    typography_scale: f32,
}

impl AlbumGridLayout {
    fn measured(width: Pixels, rem: Pixels, typography_scale: f32) -> Self {
        let columns = ((width / rem) / 12.).floor().max(1.) as usize;
        let card_width = (width - rem * 0.5 * columns.saturating_sub(1) as f32) / columns as f32;
        let artwork_size = (card_width - rem).max(px(0.));
        let typography_scale = typography_scale.max(1.);
        let metadata_lift = rem * ((ALBUM_TITLE_LINE + ALBUM_ARTIST_LINE) * typography_scale + 0.5);
        let metadata_lift = metadata_lift.min(artwork_size);
        Self {
            columns,
            artwork_size,
            metadata_lift,
            typography_scale,
            // Two metadata lines overlap the square cover, with half a rem below.
            row_height: artwork_size
                + rem * (2. + (ALBUM_TITLE_LINE + ALBUM_ARTIST_LINE) * typography_scale)
                - metadata_lift,
        }
    }
}

struct AlbumCover {
    view: ArtworkView,
    // Only explicit negative results outlive shared-cache eviction, and only
    // for this visibly demanded source. Positive results live in the view.
    negative: Option<ArtworkIdentity>,
}

impl AlbumCover {
    fn new(images: ArtworkImageRegistry) -> Self {
        Self {
            view: ArtworkView::new(images),
            negative: None,
        }
    }

    /// Reconcile a cached completion before deciding whether to schedule a load.
    /// Returns whether the view changed and whether the source is still cold.
    fn sync(
        &mut self,
        track: &ArtworkSource,
        manager: &ArtworkManager,
        cx: &mut App,
    ) -> (bool, bool) {
        if self
            .negative
            .as_ref()
            .is_some_and(|negative| negative.matches(owned_artwork_source(track)))
        {
            return (false, false);
        }
        let cached = manager.cached_result(owned_artwork_source(track));
        let cold = cached.is_none();
        self.negative = cached
            .as_ref()
            .is_some_and(Option::is_none)
            .then(|| ArtworkIdentity::new(owned_artwork_source(track)));
        (self.view.replace(cached.flatten(), cx), cold)
    }

    fn complete(
        &mut self,
        source: &ArtworkSource,
        current: Option<&ArtworkSource>,
        loaded: Option<&LoadedArtwork>,
        cx: &mut App,
    ) -> bool {
        if !current.is_some_and(|current| {
            current.id == source.id
                && current.fingerprint == source.fingerprint
                && current.path == source.path
        }) {
            return false;
        }
        self.negative = loaded
            .is_none()
            .then(|| ArtworkIdentity::new(owned_artwork_source(source)));
        self.view.replace(loaded.cloned(), cx)
    }
}

/// Only viewport/page changes rebuild demand. A completed source addresses its
/// current cards directly; scheduling consumes the remaining viewport once.
#[derive(Default)]
struct AlbumCovers {
    views: BTreeMap<usize, AlbumCover>,
    sources: BTreeMap<i64, Vec<usize>>,
    pending: VecDeque<usize>,
}

impl AlbumCovers {
    fn clear(&mut self, cx: &mut App) {
        self.sources.clear();
        self.pending.clear();
        for cover in std::mem::take(&mut self.views).into_values() {
            cover.view.replace(None, cx);
        }
    }

    fn sync<'a>(
        &mut self,
        demand: Range<usize>,
        source: impl Fn(usize) -> Option<&'a ArtworkSource>,
        manager: &ArtworkManager,
        images: &ArtworkImageRegistry,
        cx: &mut App,
    ) -> bool {
        self.sources.clear();
        self.pending.clear();
        for (_, cover) in self.views.extract_if(.., |index, _| {
            !demand.contains(index) || source(*index).is_none()
        }) {
            cover.view.replace(None, cx);
        }
        let mut changed = false;
        for index in demand {
            let Some(track) = source(index) else {
                continue;
            };
            let cover = self
                .views
                .entry(index)
                .or_insert_with(|| AlbumCover::new(images.clone()));
            let (updated, cold) = cover.sync(track, manager, cx);
            changed |= updated;
            if cold {
                self.pending.push_back(index);
            }
            self.sources.entry(track.id).or_default().push(index);
        }
        changed
    }

    fn prepare<'a>(
        &mut self,
        source: impl Fn(usize) -> Option<&'a ArtworkSource>,
        manager: &ArtworkManager,
        loader: &mut ArtworkLoader,
        cx: &mut App,
    ) -> (Option<ArtworkSource>, bool) {
        let mut changed = false;
        while let Some(&index) = self.pending.front() {
            if let Some(track) = source(index)
                && let Some(cover) = self.views.get_mut(&index)
            {
                let (updated, cold) = cover.sync(track, manager, cx);
                changed |= updated;
                if cold {
                    // Keep this candidate while an obsolete physical worker retires.
                    let next = loader.prepare(owned_artwork_source(track));
                    if next.is_some() {
                        self.pending.pop_front();
                    }
                    return (next, changed);
                }
            }
            self.pending.pop_front();
        }
        (None, changed)
    }

    fn complete<'a>(
        &mut self,
        track: &ArtworkSource,
        loaded: Option<&LoadedArtwork>,
        source: impl Fn(usize) -> Option<&'a ArtworkSource>,
        cx: &mut App,
    ) -> bool {
        let Some(indices) = self.sources.get(&track.id) else {
            return false;
        };
        let mut changed = false;
        for &index in indices {
            if let Some(cover) = self.views.get_mut(&index) {
                changed |= cover.complete(track, source(index), loaded, cx);
            }
        }
        changed
    }
}

/// Sparse absolute rows and viewport-owned covers per panel. Visibility cancels
/// submissions and cover demand, not unchanged album or track data.
pub(super) struct AlbumBrowser {
    panel_id: u64,
    scroll_views: Rc<RefCell<ScrollViews>>,
    handle: FrontendHandle,
    snapshots: Rc<super::feature::SnapshotSource>,
    i18n: Arc<rivu_presentation::i18n::Localizer>,
    localized_text: Rc<HashMap<String, SharedString>>,
    manager: Arc<ArtworkManager>,
    images: ArtworkImageRegistry,
    default_artwork: Entity<DefaultArtwork>,
    model: AlbumModel,
    refresh_wake: RefreshWake,
    loading_text: rivu_ui::loading::LoadingText<()>,
    error: Option<String>,
    dismissed_actions: Option<Rc<AlbumKey>>,
    covers: AlbumCovers,
    loader: ArtworkLoader,
    demand: Range<usize>,
    grid_layout: AlbumGridLayout,
    grid_scroll: UniformListScrollHandle,
    track_scroll: UniformListScrollHandle,
    grid_anchor: Option<AlbumKey>,
    grid_anchor_index: usize,
    grid_reset: bool,
    album_search: Entity<SearchField>,
    tracks_search: Entity<SearchField>,
    _search_subscriptions: Vec<Subscription>,
}

impl EventEmitter<ContentMenuRequest> for AlbumBrowser {}

pub(super) struct AlbumPlayRequest(pub AlbumKey);
impl EventEmitter<AlbumPlayRequest> for AlbumBrowser {}

impl AlbumBrowser {
    pub(super) fn new(
        panel_id: u64,
        context: super::feature::FeatureContext,
        manager: Arc<ArtworkManager>,
        default_artwork: Entity<DefaultArtwork>,
        images: ArtworkImageRegistry,
        cx: &mut Context<Self>,
    ) -> Self {
        let handle = context.handle().clone();
        let i18n = context.i18n;
        let scroll_views = context.scroll;
        let localized_text = context.labels;
        let album_search = cx.new(|cx| new_search(&i18n, SearchScope::Albums, cx));
        let tracks_search = cx.new(|cx| new_search(&i18n, SearchScope::Tracks, cx));
        let album_subscription = cx.subscribe(&album_search, |this, _, event, cx| {
            let SearchEvent::Changed(query) = event;
            let now = cx.background_executor().now();
            if let Some(change) = this.model.set_query(query.clone(), now) {
                this.reset_grid();
                this.reload(change, now, cx);
            }
        });
        let tracks_subscription = cx.subscribe(&tracks_search, |this, _, event, cx| {
            let SearchEvent::Changed(query) = event;
            let now = cx.background_executor().now();
            if let Some(change) = this.model.set_tracks_query(query.clone(), now) {
                this.track_scroll
                    .scroll_to_item_strict(0, ScrollStrategy::Top);
                this.reload(change, now, cx);
            }
        });
        Self {
            panel_id,
            scroll_views,
            i18n,
            localized_text,
            handle,
            snapshots: context.snapshots,
            manager,
            images,
            default_artwork,
            model: AlbumModel::default(),
            refresh_wake: RefreshWake::default(),
            loading_text: rivu_ui::loading::LoadingText::new(std::time::Duration::from_millis(150)),
            error: None,
            dismissed_actions: None,
            covers: AlbumCovers::default(),
            loader: ArtworkLoader::default(),
            demand: 0..0,
            grid_layout: AlbumGridLayout::measured(
                px(192.),
                px(16.),
                rivu_ui::theme::font_size_scale(cx),
            ),
            grid_scroll: UniformListScrollHandle::new(),
            track_scroll: UniformListScrollHandle::new(),
            grid_anchor: None,
            grid_anchor_index: 0,
            grid_reset: false,
            album_search,
            tracks_search,
            _search_subscriptions: vec![album_subscription, tracks_subscription],
        }
    }

    fn tr(&self, id: &str) -> SharedString {
        self.localized_text
            .get(id)
            .expect("cached localized GUI text")
            .clone()
    }

    fn active_search(&self) -> &Entity<SearchField> {
        if self.model.selected().is_some() {
            &self.tracks_search
        } else {
            &self.album_search
        }
    }

    pub(super) fn input_focused(&self, window: &Window, cx: &App) -> bool {
        self.model.visible() && self.active_search().read(cx).input_focused(window, cx)
    }

    pub(super) fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.active_search()
            .update(cx, |search, cx| search.focus(window, cx));
    }

    pub(super) fn escape_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.active_search()
            .update(cx, |search, cx| search.escape(window, cx))
    }

    pub(super) fn sync(
        &mut self,
        visible: bool,
        revisions: QueryRevisions,
        page_size: usize,
        cx: &mut Context<Self>,
    ) {
        if self.model.albums_need_refresh(revisions) || (self.model.visible() && !visible) {
            self.capture_grid_anchor();
        }
        let now = cx.background_executor().now();
        let change = self.model.sync(visible, revisions, page_size, now);
        let data_changed = change.data.any();
        if data_changed || change.demand {
            self.apply_data_change(change.data, now, cx);
        }
        self.schedule_refresh(cx);
        if change.visibility && !visible {
            self.loading_text.clear();
            self.clear_covers(cx);
        }
        if !visible {
            let mut scroll_views = self.scroll_views.borrow_mut();
            scroll_views.begin_panel(self.panel_id);
            scroll_views.finish_frame();
            self.dismissed_actions = None;
        }
        if visible && (change.visibility || data_changed || change.demand) {
            if change.visibility && self.model.selected().is_none() {
                self.restore_grid_anchor();
            }
            self.request_next(cx);
        }
        if change.visibility || data_changed || change.demand {
            cx.notify();
        }
    }

    fn clear_covers(&mut self, cx: &mut App) {
        self.demand = 0..0;
        self.covers.clear(cx);
    }

    fn apply_data_change(&mut self, change: DataChange, now: Instant, cx: &mut App) {
        self.update_search_counts(now, cx);
        if (self.model.selected().is_none() && change.albums)
            || (self.model.selected().is_some() && change.tracks)
        {
            self.loading_text.clear();
        }
    }

    /// Match the count's lifetime to the current or retained page presentation.
    fn update_search_counts(&self, now: Instant, cx: &mut App) {
        for (search, count) in [
            (&self.album_search, self.model.albums().display_total(now)),
            (&self.tracks_search, self.model.tracks().display_total(now)),
        ] {
            search.update(cx, |search, cx| match count {
                Some(count) => {
                    search.set_count_parts(Some(count), None, |_, _| count.to_string().into(), cx)
                }
                None => search.clear_counts(cx),
            });
        }
    }

    fn sync_viewport_count(&self, previous: Option<usize>, now: Instant, cx: &mut Context<Self>) {
        if self.model.display_total(now) != previous {
            self.update_search_counts(now, cx);
            cx.notify();
        }
    }

    fn schedule_refresh(&mut self, cx: &mut Context<Self>) {
        RefreshWake::sync(
            self,
            cx,
            |this| &mut this.refresh_wake,
            |this| this.model.refresh_deadline(),
            |this, now, cx| {
                let expired = this.model.expire_refresh(now);
                this.update_search_counts(now, cx);
                if expired.albums {
                    this.sync_covers(cx);
                }
                expired.any()
            },
        );
    }

    fn reload(&mut self, change: DataChange, now: Instant, cx: &mut Context<Self>) {
        self.loading_text.clear();
        self.clear_covers(cx);
        self.apply_data_change(change, now, cx);
        self.schedule_refresh(cx);
        if !self.model.visible() {
            return;
        }
        if self.model.selected().is_none() {
            self.restore_grid_anchor();
        }
        self.error = None;
        self.request_next(cx);
        cx.notify();
    }

    fn request_next(&mut self, cx: &mut Context<Self>) {
        let Some(Request {
            query,
            generation,
            ticket,
        }) = self.model.prepare()
        else {
            return;
        };
        self.loading_text
            .begin((), generation, cx.background_executor().now());
        self.loading_text
            .schedule(cx, |this| &mut this.loading_text);
        let handle = self.handle.clone();
        cx.spawn(async move |this, cx| {
            let worker_query = query.clone();
            let (response, _) = super::query::run(
                handle,
                cx,
                move |handle| async move { handle.query_if_current(worker_query, ticket).await },
                |response, cx| {
                    let _ = this.update(cx, |this, cx| {
                        this.loading_text.finish(&(), generation);
                        this.loading_text
                            .schedule(cx, |this| &mut this.loading_text);
                        let revisions = this.snapshots.read().query_revisions(None);
                        if this.model.albums_need_refresh(revisions) {
                            this.capture_grid_anchor();
                        }
                        let now = cx.background_executor().now();
                        let data = this
                            .model
                            .timeout(&query, generation, response, revisions, now);
                        this.apply_data_change(data, now, cx);
                        this.schedule_refresh(cx);
                        this.sync_covers(cx);
                        cx.notify();
                    });
                },
            )
            .await;
            let _ = this.update(cx, |this, cx| {
                this.loading_text.finish(&(), generation);
                this.loading_text
                    .schedule(cx, |this| &mut this.loading_text);
                let revisions = this.snapshots.read().query_revisions(None);
                if this.model.albums_need_refresh(revisions) {
                    this.capture_grid_anchor();
                }
                let now = cx.background_executor().now();
                let completion = this.model.complete_page(
                    &query,
                    generation,
                    response,
                    revisions,
                    this.i18n.text("gl-album-response"),
                    now,
                );
                this.apply_completion(completion, now, cx);
                this.model.retire_worker();
                this.request_next(cx);
            });
        })
        .detach();
    }

    fn apply_completion(
        &mut self,
        completion: model::Completion,
        now: Instant,
        cx: &mut Context<Self>,
    ) {
        // Equal payloads still restore row controls that were disabled while stale.
        let changed =
            completion.changed || completion.data.any() || completion.published != Published::None;
        // Failure or rejection may also withdraw retained cards and their cover demand.
        let albums_changed = completion.data.albums
            || (completion.changed && completion.published != Published::Tracks);
        if changed {
            self.apply_data_change(completion.data, now, cx);
        }
        self.schedule_refresh(cx);
        if albums_changed {
            self.sync_covers(cx);
        } else if completion.published == Published::Albums {
            self.load_next_cover(cx);
        }
        if changed {
            cx.notify();
        }
    }

    pub(super) fn retry(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        self.model.retry(now);
        self.update_search_counts(now, cx);
        self.schedule_refresh(cx);
        self.request_next(cx);
        cx.notify();
    }

    fn loading_row(&self, index: usize, cx: &mut Context<Self>) -> Div {
        let theme = rivu_ui::theme::palette(cx);
        let error = self.model.albums().error(index);
        column()
            .overflow_hidden()
            .child(
                caption(
                    theme,
                    error.unwrap_or(self.i18n.text("shell-loading")).to_owned(),
                )
                .when(!self.loading_text.show(&(), error.is_some()), |text| {
                    text.invisible()
                }),
            )
            .when(error.is_some(), |view| {
                view.child(
                    IconButton::new(("album-retry", index), "󰑐", self.tr("gl-retry-loading"))
                        .surface(crate::gui::appearance::material::surface(cx))
                        .build(
                            IconButtonStyle::Surface,
                            IconButtonDensity::Regular,
                            cx,
                            |this, _, cx| this.retry(cx),
                        )
                        .self_start(),
                )
            })
    }

    fn track_loading_row(
        &self,
        index: usize,
        height: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let error = self.model.tracks().error(index);
        rivu_ui::loading::paged_loading_row(
            ("album-track-loading", index),
            error,
            self.loading_text.show(&(), error.is_some()),
            rivu_ui::loading::LoadingRowLabels {
                message: self.tr(if error.is_some() {
                    "shell-loading-failed"
                } else {
                    "shell-loading"
                }),
                retry: self.tr("gl-retry-loading"),
                copy_error: self.tr("shell-copy-message"),
            },
            height,
            cx,
            |this, _, cx| this.retry(cx),
        )
    }

    fn send(&mut self, command: Command, cx: &mut Context<Self>) {
        if let Err(error) = self.handle.send(command) {
            self.error = Some(format!("{error:#}"));
        }
        cx.notify();
    }

    fn append_album(&mut self, key: AlbumKey, revision: u64, cx: &mut Context<Self>) {
        self.send(
            Command::TransferCollection {
                source: CollectionSource::Album { key, revision },
                destination: CollectionDestination::Queue { insertion: None },
            },
            cx,
        );
    }

    fn open(&mut self, key: AlbumKey, cx: &mut Context<Self>) {
        self.capture_grid_anchor();
        let now = cx.background_executor().now();
        let change = self.model.select(Some(key), now);
        if change.reset_tracks {
            self.tracks_search.update(cx, |search, cx| search.reset(cx));
            self.track_scroll
                .scroll_to_item_strict(0, ScrollStrategy::Top);
        }
        self.reload(change.data, now, cx);
    }

    fn reset_grid(&mut self) {
        self.dismissed_actions = None;
        self.reset_grid_scroll();
    }

    fn reset_grid_scroll(&mut self) {
        self.grid_anchor = None;
        self.grid_anchor_index = 0;
        self.grid_reset = true;
        self.grid_scroll
            .scroll_to_item_strict(0, ScrollStrategy::Top);
    }

    fn capture_grid_anchor(&mut self) {
        if self.grid_reset || self.model.selected().is_some() || self.model.albums().is_empty() {
            return;
        }
        let state = self.grid_scroll.0.borrow();
        let grid_row = state.deferred_scroll_to_item.as_ref().map_or_else(
            || {
                // UniformList virtualizes its children; ScrollHandle's child index
                // is not the logical row. Use measured content height instead.
                state.last_item_size.map_or(0, |size| {
                    let height = size.contents.height
                        / self.model.albums().len().div_ceil(self.grid_layout.columns) as f32;
                    (-state.base_handle.offset().y / height).floor().max(0.) as usize
                })
            },
            |target| target.item_index,
        );
        let previous = self
            .grid_anchor
            .as_ref()
            .and_then(|key| self.model.albums().position(|album| &album.key == key))
            .or(Some(self.grid_anchor_index));
        let index = anchored_index(
            previous,
            grid_row,
            self.grid_layout.columns,
            self.model.albums().len(),
        );
        self.grid_anchor = self
            .model
            .albums()
            .get(index)
            .map(|album| album.key.clone());
        self.grid_anchor_index = index;
    }

    fn restore_grid_anchor(&mut self) {
        let index = self
            .grid_anchor
            .as_ref()
            .and_then(|key| self.model.albums().position(|album| &album.key == key))
            .unwrap_or(self.grid_anchor_index)
            .min(self.model.albums().len().saturating_sub(1));
        self.grid_scroll
            .scroll_to_item_strict(index / self.grid_layout.columns, ScrollStrategy::Top);
        self.grid_anchor = self
            .model
            .albums()
            .get(index)
            .map(|album| album.key.clone());
        self.grid_anchor_index = index;
        self.grid_reset = false;
    }

    fn cover_demand(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        if !self.model.visible() || self.model.selected().is_some() {
            return;
        }
        let end = range
            .end
            .saturating_mul(self.grid_layout.columns)
            .min(self.model.albums().len());
        let start = range
            .start
            .saturating_mul(self.grid_layout.columns)
            .min(end);
        let changed = self.demand != (start..end);
        self.demand = start..end;
        // Updating demand while a request is pending still records the latest viewport.
        let now = cx.background_executor().now();
        let previous = self.model.display_total(now);
        self.model.demand_albums(self.demand.clone());
        self.sync_viewport_count(previous, now, cx);
        if changed {
            self.sync_covers(cx);
        }
        self.request_next(cx);
    }

    fn sync_covers(&mut self, cx: &mut Context<Self>) {
        if !self.model.visible() || self.model.selected().is_some() {
            return;
        }
        let albums = self.model.albums();
        let now = cx.background_executor().now();
        let changed = self.covers.sync(
            self.demand.clone(),
            |index| {
                albums
                    .display(index, now)
                    .map(|album| &album.representative)
            },
            &self.manager,
            &self.images,
            cx,
        );
        if changed {
            cx.notify();
        }
        self.load_next_cover(cx);
    }

    fn load_next_cover(&mut self, cx: &mut Context<Self>) {
        let albums = self.model.albums();
        let (next, changed) = self.covers.prepare(
            |index| albums.get(index).map(|album| &album.representative),
            &self.manager,
            &mut self.loader,
            cx,
        );
        if changed {
            cx.notify();
        }
        if let Some(track) = next {
            let manager = Arc::clone(&self.manager);
            cx.spawn(async move |this, cx| {
                let (track, loaded) = cx
                    .background_executor()
                    .spawn(async move {
                        let loaded = manager.load(owned_artwork_source(&track));
                        (track, loaded)
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    // The worker result remains leased through direct delivery.
                    // Hidden/obsolete demand can warm the shared cache only.
                    if this.loader.finish(owned_artwork_source(&track)).is_none()
                        || !this.model.visible()
                        || this.model.selected().is_some()
                    {
                        return;
                    }
                    let albums = this.model.albums();
                    let changed = this.covers.complete(
                        &track,
                        loaded.as_ref(),
                        |index| albums.get(index).map(|album| &album.representative),
                        cx,
                    );
                    if changed {
                        cx.notify();
                    }
                    this.load_next_cover(cx);
                });
            })
            .detach();
        }
    }

    pub(super) fn retire_all_images(&mut self, cx: &mut App) {
        self.clear_covers(cx);
    }

    pub(super) fn release_all_images(&mut self, window: &mut Window, cx: &mut App) {
        for cover in self.covers.views.values() {
            cover.view.release_all_images(window, cx);
        }
    }

    fn card(
        &self,
        index: usize,
        now: Instant,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = rivu_ui::theme::palette(cx);
        let albums = self.model.albums();
        let summary = albums.get(index);
        let current = summary.is_some();
        let Some(album) = summary.or_else(|| albums.display(index, now)) else {
            return self
                .loading_row(index, cx)
                .flex_1()
                .min_w_0()
                .h_full()
                .p_2()
                .into_any_element();
        };
        let key = Rc::new(album.key.clone());
        let play_key = key.clone();
        let enqueue_key = key.clone();
        let menu_key = key.clone();
        let drag_key = key.clone();
        let revision = self.model.album_revision();
        let hover_key = key.clone();
        let corner_radius = self.grid_layout.artwork_size * 0.04;
        let default_artwork = self.default_artwork.clone();
        let artwork_size = self.grid_layout.artwork_size;
        let fallback = move |window: &Window, cx: &App| {
            default_artwork.read(cx).image(theme, artwork_size, window)
        };
        let image = if let Some(sizing) = self
            .covers
            .views
            .get(&index)
            .and_then(|cover| cover.view.sizing(0))
        {
            measured_cover(
                Some(sizing),
                Some(560),
                corner_radius,
                move |_, window, cx| fallback(window, cx),
            )
        } else {
            fallback(window, cx)
                .size_full()
                .rounded(corner_radius)
                .into_any_element()
        };
        let directory = key.directory.to_string_lossy().into_owned();
        let title = key.title.clone();
        let drag_label: SharedString = title.clone().into();
        let card_id = gpui::ElementId::NamedChild(
            Arc::new(gpui::ElementId::Path(Arc::from(key.directory.as_path()))),
            drag_label.clone(),
        );
        let surface = crate::gui::appearance::material::surface(cx);
        let count = self
            .i18n
            .format("gl-track-count", &[("count", album.track_count.into())]);
        let actions = row()
            .id(("album-actions", index))
            .absolute()
            .right_3()
            .bottom_3()
            .max_w(relative(1.))
            .gap_0()
            .when(self.dismissed_actions.as_ref() == Some(&key), |view| {
                view.invisible()
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(rivu_ui::floating_action_surface(
                surface,
                theme.panel,
                rivu_ui::hover_reveal(
                    ("album-action-reveal", index),
                    "album-card",
                    IconButtonGroup::new(IconButtonStyle::Bare, IconButtonDensity::Compact)
                        .surface(surface)
                        .button_with(
                            IconButton::new(("play-album", index), "", self.tr("gl-play-album")),
                            cx,
                            move |this, window, cx| {
                                this.dismissed_actions = Some(play_key.clone());
                                cx.notify();
                                window.blur(cx);
                                cx.emit(AlbumPlayRequest(play_key.as_ref().clone()));
                            },
                            |button| button.min_w(rems(1.25)).min_h(rems(1.5)).py_1(),
                        )
                        .button_with(
                            IconButton::new(
                                ("enqueue-album", index),
                                "󰐕",
                                self.tr("gl-enqueue-album"),
                            ),
                            cx,
                            move |this, window, cx| {
                                this.dismissed_actions = Some(enqueue_key.clone());
                                cx.notify();
                                window.blur(cx);
                                this.append_album(enqueue_key.as_ref().clone(), revision, cx);
                            },
                            |button| button.min_w(rems(1.25)).min_h(rems(1.5)).py_1(),
                        )
                        .into_div(),
                )
                .rounded_md(),
            ));
        column()
            .id(card_id)
            .group("album-card")
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .p_2()
            .gap_0()
            .when(current, |view| {
                view.cursor_pointer()
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        if !hovered && this.dismissed_actions.as_ref() == Some(&hover_key) {
                            this.dismissed_actions = None;
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                        if event.click_count() == 2 && revision == this.model.album_revision() {
                            this.open(key.as_ref().clone(), cx);
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |_, event: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            cx.emit(ContentMenuRequest {
                                source: TrackSource::Album {
                                    key: menu_key.as_ref().clone(),
                                    revision,
                                },
                                position: event.position,
                                play: Some(Command::PlayAlbum {
                                    key: menu_key.as_ref().clone(),
                                }),
                            });
                        }),
                    )
                    .on_drag(ContentDrag::pending(), move |drag, _, window, cx| {
                        drag.initialize(TrackSource::Album {
                            key: drag_key.as_ref().clone(),
                            revision,
                        });
                        rivu_ui::begin_list_drag(window, cx);
                        cx.new(|_| rivu_ui::ListDragPreview {
                            label: drag_label.clone(),
                        })
                    })
            })
            .rounded_md()
            .hover({
                let surface = crate::gui::appearance::material::surface(cx);
                move |style| style.bg(surface.fill(theme.highlight))
            })
            .overflow_hidden()
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(self.grid_layout.artwork_size)
                    .flex_shrink_0()
                    .overflow_hidden()
                    .child(div().absolute().size_full().child(image)),
            )
            .child(
                column()
                    .relative()
                    .mt(-self.grid_layout.metadata_lift)
                    .id(("album-metadata", index))
                    .tooltip({
                        let directory = directory.clone();
                        let title = title.clone();
                        move |_, cx| {
                            cx.new(|_| ButtonTooltip {
                                text: format!("{title}\n{directory}\n{count}").into(),
                            })
                            .into()
                        }
                    })
                    .self_center()
                    .max_w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .px_3()
                    .gap_0()
                    .rounded_full()
                    .shadow(vec![BoxShadow {
                        color: rgb(theme.panel).alpha(0.9).into(),
                        offset: point(px(0.), px(0.)),
                        blur_radius: window.rem_size() * 1.25,
                        spread_radius: px(0.),
                        inset: false,
                    }])
                    .child(
                        row()
                            .min_w_0()
                            .gap_1()
                            .items_center()
                            .justify_center()
                            .h(rems(ALBUM_TITLE_LINE * self.grid_layout.typography_scale))
                            .line_height(rems(ALBUM_TITLE_LINE))
                            .flex_shrink_0()
                            .text_sm()
                            .text_color(rgb(theme.text))
                            .child(div().min_w_0().truncate().child(title))
                            .when_some(album.source_label.as_ref(), |line, source| {
                                let source = source.clone();
                                line.child(
                                    rivu_ui::icon("󰉋", cx)
                                        .id(("album-source", index))
                                        .w(rems(1.))
                                        .text_center()
                                        .text_color(rgb(theme.accent))
                                        .hover(|style| style.text_color(rgb(theme.accent_hover)))
                                        .tooltip(move |_, cx| {
                                            cx.new(|_| ButtonTooltip {
                                                text: source.clone().into(),
                                            })
                                            .into()
                                        }),
                                )
                            }),
                    )
                    .child(
                        caption(
                            theme,
                            if album.artist.trim().is_empty() {
                                "-".into()
                            } else {
                                album.artist.clone()
                            },
                        )
                        .min_w_0()
                        .text_center()
                        .truncate()
                        .h(rems(ALBUM_ARTIST_LINE * self.grid_layout.typography_scale))
                        .line_height(rems(ALBUM_ARTIST_LINE))
                        .flex_shrink_0(),
                    ),
            )
            .when(current, |view| view.child(actions))
            .into_any_element()
    }
}

// Reflow can place earlier cards before the anchor in its new row. Keep the
// identity until the user actually scrolls to a different row.
fn anchored_index(previous: Option<usize>, row: usize, columns: usize, count: usize) -> usize {
    previous
        .filter(|index| *index / columns == row)
        .unwrap_or_else(|| row.saturating_mul(columns))
        .min(count.saturating_sub(1))
}

impl Render for AlbumBrowser {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.scroll_views.borrow_mut().begin_panel(self.panel_id);
        let theme = rivu_ui::theme::palette(cx);
        let now = cx.background_executor().now();
        let header;
        if let Some(key) = self.model.selected() {
            let revision = self.model.selected_revision();
            let play_key = key.clone();
            let enqueue_key = key.clone();
            let menu_key = key.clone();
            let heading = row()
                .gap_1()
                .child(
                    IconButton::new("albums-back", "", self.tr("gl-back-albums"))
                        .surface(crate::gui::appearance::material::surface(cx))
                        .build(
                            IconButtonStyle::Quiet,
                            IconButtonDensity::Regular,
                            cx,
                            |this, _, cx| {
                                let now = cx.background_executor().now();
                                let change = this.model.select(None, now);
                                this.reload(change.data, now, cx);
                            },
                        ),
                )
                .child(
                    div()
                        .id("album-selected-title")
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |_, event: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                cx.emit(ContentMenuRequest {
                                    source: TrackSource::Album {
                                        key: menu_key.clone(),
                                        revision,
                                    },
                                    position: event.position,
                                    play: Some(Command::PlayAlbum {
                                        key: menu_key.clone(),
                                    }),
                                });
                            }),
                        )
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(rgb(theme.text))
                        .child(key.title.clone()),
                );
            let actions = rivu_ui::panel_header_actions()
                .child(self.tracks_search.clone())
                .when(self.model.retired(), |actions| {
                    actions.child(
                        IconButton::new("album-retired-retry", "󰑐", self.tr("gl-retry-loading"))
                            .surface(crate::gui::appearance::material::surface(cx))
                            .build(
                                IconButtonStyle::Surface,
                                IconButtonDensity::Regular,
                                cx,
                                |this, _, cx| this.retry(cx),
                            ),
                    )
                })
                .child(
                    IconButton::new("album-play-all", "", self.tr("gl-play-album"))
                        .surface(crate::gui::appearance::material::surface(cx))
                        .build(
                            IconButtonStyle::Surface,
                            IconButtonDensity::Regular,
                            cx,
                            move |_, _, cx| {
                                cx.emit(AlbumPlayRequest(play_key.clone()));
                            },
                        ),
                )
                .child(
                    IconButton::new("album-add-all", "󰐕", self.tr("gl-enqueue-album"))
                        .enabled(revision == self.model.album_revision())
                        .surface(crate::gui::appearance::material::surface(cx))
                        .build(
                            IconButtonStyle::Surface,
                            IconButtonDensity::Regular,
                            cx,
                            move |this, _, cx| {
                                this.append_album(enqueue_key.clone(), revision, cx);
                            },
                        ),
                );
            header = rivu_ui::panel_heading_row(heading, actions);
        } else {
            let total = self.model.display_total(now);
            let heading = rivu_ui::list_panel_header(
                theme,
                self.tr("shell-panel-albums"),
                total.map_or_else(
                    || "—".to_owned(),
                    |count| {
                        self.i18n
                            .format("gl-entry-count", &[("count", count.into())])
                    },
                ),
            );
            let actions = rivu_ui::panel_header_actions()
                .child(self.album_search.clone())
                .when(self.model.retired(), |actions| {
                    actions.child(
                        IconButton::new("albums-retired-retry", "󰑐", self.tr("gl-retry-loading"))
                            .surface(crate::gui::appearance::material::surface(cx))
                            .build(
                                IconButtonStyle::Surface,
                                IconButtonDensity::Regular,
                                cx,
                                |this, _, cx| this.retry(cx),
                            ),
                    )
                })
                .child(
                    IconButton::new(
                        "albums-sort",
                        match self.model.sort() {
                            AlbumSort::Title => "󰉿",
                            AlbumSort::Artist => "󰀄",
                        },
                        match self.model.sort() {
                            AlbumSort::Title => self.tr("gl-album-sort-title"),
                            AlbumSort::Artist => self.tr("gl-album-sort-artist"),
                        },
                    )
                    .surface(crate::gui::appearance::material::surface(cx))
                    .build(
                        IconButtonStyle::Surface,
                        IconButtonDensity::Regular,
                        cx,
                        |this, _, cx| {
                            let now = cx.background_executor().now();
                            let change = this.model.toggle_sort(now);
                            this.reset_grid();
                            this.reload(change, now, cx);
                        },
                    ),
                );
            header = rivu_ui::panel_heading_row(heading, actions);
        }
        let generation = self.model.generation();
        let track_demand_owner = cx.weak_entity();
        let content = if self.model.selected().is_some() {
            if self.model.tracks().is_empty() {
                column()
                    .child(caption(
                        theme,
                        self.tr(if self.model.tracks_query().is_some() {
                            "gl-album-tracks-no-matches"
                        } else {
                            "gl-album-no-tracks"
                        }),
                    ))
                    .into_any_element()
            } else {
                if self.model.visible() {
                    self.scroll_views
                        .borrow_mut()
                        .register_list(("album-tracks", self.panel_id), &self.track_scroll);
                }
                VirtualList::new(
                    "album-tracks",
                    self.model.tracks().len(),
                    &self.track_scroll,
                    cx.processor(move |this, range: Range<usize>, window, cx| {
                        let row_height = rivu_ui::list_row_height(window, cx);
                        range
                            .map(|index| {
                                let tracks = this.model.tracks();
                                let row = tracks.get(index);
                                let current = row.is_some();
                                let Some(track) = row.or_else(|| tracks.display(index, now)) else {
                                    return this
                                        .track_loading_row(index, row_height, cx)
                                        .into_any_element();
                                };
                                let id = track.id;
                                let drag_label: SharedString =
                                    track_title(&track.title, &track.path, track.cue_number)
                                        .into_owned()
                                        .into();
                                track_list_row(
                                    theme,
                                    rivu_ui::list_row(
                                        theme,
                                        ("album-track", id as u64),
                                        false,
                                        row_height,
                                        crate::gui::appearance::material::surface(cx),
                                    ),
                                    TrackText {
                                        album: None,
                                        ..TrackText::from(track)
                                    },
                                    TrackMarker::Index(index),
                                    &this.i18n,
                                )
                                .group("album-track-row")
                                .relative()
                                .gap_0()
                                .when(current, |row| {
                                    row.on_click(cx.listener(
                                        move |this, event: &ClickEvent, _, cx| {
                                            if event.click_count() == 2 {
                                                this.send(Command::Play { track_id: id }, cx);
                                            }
                                        },
                                    ))
                                    .on_mouse_down(
                                        MouseButton::Right,
                                        cx.listener(move |_, event: &MouseDownEvent, _, cx| {
                                            cx.stop_propagation();
                                            cx.emit(ContentMenuRequest {
                                                source: TrackSource::Tracks(vec![id]),
                                                position: event.position,
                                                play: Some(Command::Play { track_id: id }),
                                            });
                                        }),
                                    )
                                    .on_drag(
                                        ContentDrag::new(TrackSource::Tracks(vec![id])),
                                        move |_, _, window, cx| {
                                            rivu_ui::begin_list_drag(window, cx);
                                            cx.new(|_| rivu_ui::ListDragPreview {
                                                label: drag_label.clone(),
                                            })
                                        },
                                    )
                                })
                                .when(track.missing, |row| {
                                    row.child(caption(theme, this.tr("gl-missing")))
                                })
                                .when(current, |row| {
                                    row.child(
                                        rivu_ui::hover_actions(
                                            theme,
                                            ("album-track-actions", id as u64),
                                            "album-track-row",
                                            false,
                                            crate::gui::appearance::material::surface(cx),
                                        )
                                        .on_click(|_, _, cx| cx.stop_propagation())
                                        .child(
                                            IconButtonGroup::new(
                                                IconButtonStyle::RowAction,
                                                IconButtonDensity::Compact,
                                            )
                                            .surface(crate::gui::appearance::material::surface(cx))
                                            .button(
                                                IconButton::new(
                                                    ("album-track-play", id as u64),
                                                    "",
                                                    this.tr("gl-play-track"),
                                                ),
                                                cx,
                                                move |this, _, cx| {
                                                    this.send(Command::Play { track_id: id }, cx)
                                                },
                                            )
                                            .button(
                                                IconButton::new(
                                                    ("album-track-add", id as u64),
                                                    "󰐕",
                                                    this.tr("gl-enqueue-track"),
                                                ),
                                                cx,
                                                move |this, _, cx| {
                                                    this.send(
                                                        Command::Enqueue {
                                                            track_ids: vec![id],
                                                        },
                                                        cx,
                                                    )
                                                },
                                            )
                                            .into_div(),
                                        ),
                                    )
                                })
                                .into_any_element()
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .on_viewport_deferred(track_demand_owner, move |this, range, cx| {
                    let now = cx.background_executor().now();
                    let previous = this.model.display_total(now);
                    if this.model.demand_tracks(range, generation) {
                        this.sync_viewport_count(previous, now, cx);
                        this.request_next(cx);
                    }
                })
                .size_full()
                .scrollbar(
                    "album-tracks-scrollbar",
                    crate::gui::appearance::material::surface(cx),
                )
                .into_any_element()
            }
        } else if self.model.albums().is_empty() {
            column()
                .child(caption(
                    theme,
                    if self.model.query().is_some() {
                        self.tr("gl-albums-no-matches")
                    } else {
                        self.tr("gl-albums-empty")
                    },
                ))
                .into_any_element()
        } else {
            if self.model.visible() {
                self.scroll_views
                    .borrow_mut()
                    .register_list(("album-grid", self.panel_id), &self.grid_scroll);
            }
            let layout = self.grid_layout;
            let columns = layout.columns;
            let generation = self.model.generation();
            let demand_owner = cx.weak_entity();
            let measure_owner = cx.weak_entity();
            let surface = crate::gui::appearance::material::surface(cx);
            VirtualList::new(
                "album-grid",
                self.model.albums().len().div_ceil(columns),
                &self.grid_scroll,
                cx.processor(move |this, range: Range<usize>, window, cx| {
                    range
                        .map(|grid_row| {
                            let start = grid_row * columns;
                            let end = (start + columns).min(this.model.albums().len());
                            let mut cards = div()
                                .grid()
                                .grid_cols(columns as u16)
                                .gap_2()
                                .w_full()
                                .h(layout.row_height)
                                .pb_2();
                            for index in start..end {
                                cards = cards.child(this.card(index, now, window, cx));
                            }
                            cards
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .on_viewport(move |range, _, cx| {
                let owner = demand_owner.clone();
                cx.defer(move |cx| {
                    let _ = owner.update(cx, |this, cx| {
                        if generation == this.model.generation() && layout == this.grid_layout {
                            this.cover_demand(range, cx);
                        }
                    });
                });
            })
            .size_full()
            .scrollbar_with("album-grid-scrollbar", surface, |list| {
                div()
                    .relative()
                    .size_full()
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |bounds, _, window, cx| {
                                let measured = AlbumGridLayout::measured(
                                    bounds.size.width,
                                    window.rem_size(),
                                    rivu_ui::theme::font_size_scale(cx),
                                );
                                if measured == layout {
                                    return;
                                }
                                let owner = measure_owner.clone();
                                cx.defer(move |cx| {
                                    let _ = owner.update(cx, |this, cx| {
                                        if this.grid_layout != measured {
                                            this.capture_grid_anchor();
                                            this.grid_layout = measured;
                                            this.restore_grid_anchor();
                                            cx.notify();
                                        }
                                    });
                                });
                            },
                        )
                        .absolute()
                        .size_full(),
                    )
                    .child(list)
            })
            .into_any_element()
        };
        self.scroll_views.borrow_mut().finish_frame();
        panel_surface("albums-browser")
            .child(header)
            .when_some(self.error.clone(), |view, error| {
                view.child(caption(theme, error))
            })
            .child(div().flex_1().min_h_0().min_w_0().child(content))
    }
}

#[cfg(test)]
mod tests;
