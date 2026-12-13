use super::*;

use rivu_presentation::refresh::RefreshDeadline;

#[derive(Default)]
pub(in crate::terminal) struct Details {
    pub(in crate::terminal) target: Option<i64>,
    pub(in crate::terminal) source_label: &'static str,
    pub(in crate::terminal) state: DetailState,
    pub(in crate::terminal) stamp: Option<rivu_protocol::model::QueryStamp>,
    pub(in crate::terminal) scroll: usize,
    pub(in crate::terminal) max_scroll: usize,
    pub(in crate::terminal) error_scroll: usize,
    pub(in crate::terminal) error_max_scroll: usize,
    pub(in crate::terminal) layout: Option<crate::terminal::render::DetailsLayout>,
    pub(in crate::terminal) failed_request: Option<Arc<ReadSpec>>,
    pub(in crate::terminal) retained: Option<DetailState>,
    pub(in crate::terminal) retention: RefreshDeadline,
}

impl Details {
    pub(super) fn current_stamp(
        &self,
        state: &TuiSnapshot,
    ) -> Option<rivu_protocol::model::QueryStamp> {
        let query = Query::Track {
            track_id: self.target?,
        };
        let revisions = state.query_revisions(None).for_query(
            &query,
            &state.library.playlist_entry_revisions,
            &state.library.metadata_revisions,
        );
        Some(query.stamp(revisions))
    }

    pub(super) fn demand(&self, state: &TuiSnapshot) -> Option<ReadDemand<'_>> {
        let track_id = self.target?;
        if self.stamp.is_some() && self.stamp == self.current_stamp(state) {
            return None;
        }
        let demand = ReadDemand {
            kind: ReadKind::Track(track_id),
            filter: None,
            offset: 0,
            limit: 1,
        };
        (!self
            .failed_request
            .as_ref()
            .is_some_and(|failed| demand.matches(failed, state)))
        .then_some(demand)
    }

    pub(super) fn sync_snapshot(&mut self, state: &TuiSnapshot, now: Instant) -> bool {
        if self.stamp.is_some() && self.stamp != self.current_stamp(state) {
            self.begin_query(now);
            return true;
        }
        false
    }

    pub(super) fn begin_query(&mut self, now: Instant) {
        self.expire_refresh(now);
        self.stamp = None;
        let previous = std::mem::take(&mut self.state);
        if matches!(&previous, DetailState::Ready(track) if Some(track.id) == self.target)
            && self.retained.is_none()
        {
            self.retention.begin(now);
            if self.retention.visible(now) {
                self.retained = Some(previous);
            }
        }
    }

    pub(in crate::terminal) fn display_state(&self) -> &DetailState {
        self.retained
            .as_ref()
            .filter(|_| self.retention.visible(Instant::now()))
            .unwrap_or(&self.state)
    }

    pub(in crate::terminal) fn refresh_deadline(&self) -> Option<Instant> {
        self.retained.as_ref().and(self.retention.deadline())
    }

    pub(in crate::terminal) fn expire_refresh(&mut self, now: Instant) -> bool {
        if self.retention.expire(now) {
            self.retained = None;
            return true;
        }
        false
    }

    pub(super) fn accept(
        &mut self,
        stamp: rivu_protocol::model::QueryStamp,
        view: ViewResponse,
    ) -> bool {
        let state = match view {
            ViewResponse::Track(Some(track)) if Some(track.id) == self.target => {
                DetailState::Ready(Arc::new(track))
            }
            ViewResponse::Track(None) => DetailState::Removed,
            _ => return false,
        };
        self.retained = None;
        self.retention.clear();
        self.error_scroll = 0;
        self.stamp = Some(stamp);
        self.state = state;
        true
    }
}

#[derive(Clone, Default)]
pub(in crate::terminal) enum DetailState {
    #[default]
    Loading,
    Retired,
    Ready(Arc<rivu_protocol::model::Track>),
    Removed,
    Error(Arc<str>),
    Container(Arc<str>),
}

#[derive(Default)]
pub(in crate::terminal) enum View {
    #[default]
    Queue,
    LibraryResults(LibraryPage),
    Tree(LibraryTree),
    Playlists(PagedList<PlaylistSummary>),
    Recent(RecentTracks),
    PlaylistDetail {
        playlists: (ListState, usize),
        detail: PlaylistDetail,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::terminal) enum TopTab {
    Queue,
    Playlists,
    Library,
    Recent,
}

impl View {
    pub(in crate::terminal) fn tab(&self) -> TopTab {
        match self {
            Self::Queue => TopTab::Queue,
            Self::Playlists(_) | Self::PlaylistDetail { .. } => TopTab::Playlists,
            Self::Tree(_) | Self::LibraryResults(_) => TopTab::Library,
            Self::Recent(_) => TopTab::Recent,
        }
    }

    fn query_kind<'a>(&'a self, query: &'a str, selection: bool) -> Option<ReadKind<'a>> {
        match self {
            Self::Recent(_) => None,
            Self::Queue => Some(ReadKind::Queue),
            Self::LibraryResults(_) => Some(ReadKind::Search(query)),
            Self::Tree(tree) if tree.other_tracks => Some(tree.other_query()),
            Self::Tree(tree) if !tree.directory.as_os_str().is_empty() => {
                Some(ReadKind::Directory(&tree.directory))
            }
            Self::Tree(_) => Some(ReadKind::OtherTracksCount),
            Self::Playlists(_) => Some(ReadKind::Playlists),
            Self::PlaylistDetail { detail, .. } => Some(match detail.entry_anchor {
                Some(entry_id) if selection => ReadKind::PlaylistSelection {
                    playlist_id: detail.playlist_id,
                    entry_id,
                },
                _ => ReadKind::Playlist(detail.playlist_id),
            }),
        }
    }

    // Hidden pages follow the same revision rules as the visible page, without
    // fetching data or disturbing the visible page's query generation.
    pub(super) fn sync_snapshot(
        &mut self,
        previous: &TuiSnapshot,
        next: &TuiSnapshot,
        page_size_changed: bool,
        query: &str,
        retain_display: bool,
    ) -> bool {
        if let Self::Recent(recent) = self {
            recent.sync(next, query);
            return false;
        }
        let changes = self
            .query_kind(query, false)
            .map(|kind| kind.changes(previous, next, query))
            .unwrap_or_default();
        let rows_changed = changes.rows_changed;
        let coordinates_changed = changes.coordinates_changed;
        let query_changed = if matches!(self, Self::PlaylistDetail { detail, .. } if detail.entry_anchor.is_some())
        {
            self.query_kind(query, true)
                .is_some_and(|kind| kind.changes(previous, next, query).rows_changed)
        } else {
            rows_changed
        };
        if let Self::PlaylistDetail { detail, playlists } = self {
            if ReadKind::PlaylistSummary(detail.playlist_id)
                .changes(previous, next, "")
                .rows_changed
            {
                detail.summary_dirty = true;
            }
            let filtered = !query.is_empty();
            let stamp = |revisions| {
                Query::playlist_entry_locations_stamp(detail.playlist_id, filtered, revisions)
            };
            let scope = Some(detail.playlist_id);
            if stamp(previous.query_revisions(scope)) != stamp(next.query_revisions(scope)) {
                detail.entry_anchor = detail
                    .entry_anchor
                    .or(detail.selected_entry_id)
                    .or_else(|| detail.entries.selected().map(|entry| entry.id));
            }
            if !next
                .library
                .playlist_entry_revisions
                .contains_key(&detail.playlist_id)
            {
                let playlists = std::mem::take(playlists);
                *self = Self::Playlists(PagedList {
                    selection: playlists.0,
                    viewport_rows: playlists.1,
                    ..PagedList::default()
                });
                return true;
            }
        }
        if let Self::Tree(tree) = self
            && ReadKind::OtherTracksCount
                .changes(previous, next, "")
                .rows_changed
        {
            tree.other_present = None;
        }
        if rows_changed && !coordinates_changed && !page_size_changed {
            self.invalidate_payload(retain_display);
        } else if coordinates_changed && matches!(self, Self::Tree(_) | Self::Playlists(_)) {
            self.retain_container_identity(next, page_size_changed, retain_display);
        } else if rows_changed || page_size_changed {
            match self {
                Self::LibraryResults(results) => {
                    if page_size_changed {
                        results.clear();
                    } else {
                        results.invalidate(coordinates_changed, retain_display);
                    }
                }
                Self::Tree(tree) => {
                    if tree.entries.identity_lookup.is_none()
                        && (tree.other_tracks || !tree.directory.as_os_str().is_empty())
                    {
                        tree.preserve_track();
                    }
                    tree.entries.clear();
                }
                Self::Playlists(playlists) => playlists.clear(),
                Self::PlaylistDetail { detail, .. } => {
                    if page_size_changed {
                        detail.entries.clear();
                    } else {
                        detail.entries.invalidate(retain_display);
                    }
                }
                Self::Queue | Self::Recent(_) => {}
            }
        }
        if !previous.same_library_roots(next)
            && let Self::Tree(tree) = self
        {
            tree.roots = LibraryTree::roots(&next.configuration.library_roots);
            tree.other_present = None;
            if !tree.other_tracks && tree.directory.as_os_str().is_empty() {
                tree.entries.clear();
            }
        }
        query_changed && !matches!(self, Self::Queue)
    }

    // Payload-only changes keep membership, counts and navigation coordinates.
    fn invalidate_payload(&mut self, retain_display: bool) {
        match self {
            Self::LibraryResults(results) => results.invalidate_pages(retain_display),
            Self::Tree(tree) => tree.entries.invalidate_pages(retain_display),
            Self::PlaylistDetail { detail, .. } => detail.entries.invalidate_pages(retain_display),
            Self::Queue | Self::Recent(_) => {}
            Self::Playlists(_) => {}
        }
    }

    pub(super) fn refresh_deadline(&self) -> Option<Instant> {
        match self {
            Self::LibraryResults(rows) => rows.refresh_deadline(),
            Self::Tree(tree) => tree.entries.refresh_deadline(),
            Self::Playlists(rows) => rows.refresh_deadline(),
            Self::PlaylistDetail { detail, .. } => detail.entries.refresh_deadline(),
            Self::Queue | Self::Recent(_) => None,
        }
    }

    pub(super) fn expire_refresh(&mut self, now: Instant) -> bool {
        match self {
            Self::LibraryResults(rows) => rows.expire_refresh(now),
            Self::Tree(tree) => tree.entries.expire_refresh(now),
            Self::Playlists(rows) => rows.expire_refresh(now),
            Self::PlaylistDetail { detail, .. } => detail.entries.expire_refresh(now),
            Self::Queue | Self::Recent(_) => false,
        }
    }

    pub(super) fn discard_refresh(&mut self) {
        match self {
            Self::LibraryResults(rows) => rows.discard_refresh(),
            Self::Tree(tree) => tree.entries.discard_refresh(),
            Self::Playlists(rows) => rows.discard_refresh(),
            Self::PlaylistDetail { detail, .. } => detail.entries.discard_refresh(),
            Self::Queue | Self::Recent(_) => {}
        }
    }
}

impl View {
    fn retain_container_identity(
        &mut self,
        state: &TuiSnapshot,
        reset_lookup: bool,
        retain_display: bool,
    ) {
        match self {
            View::Tree(tree) => {
                let container = tree
                    .entries
                    .identity_lookup
                    .as_ref()
                    .map(|(id, _, _)| id.clone())
                    .or_else(|| tree.entries.selected().and_then(directory_identity));
                if container.is_some() {
                    tree.anchor = None;
                    tree.selected_track_id = None;
                } else {
                    tree.preserve_track();
                }
                if reset_lookup {
                    tree.entries.retain_identity(container);
                } else {
                    tree.entries.invalidate_identity(container, retain_display);
                }
                if tree.anchor.is_some() {
                    tree.entries.identity_lookup = None;
                    tree.entries.selection.select(Some(0));
                }
            }
            View::Playlists(rows) => {
                let identity = rows
                    .identity_lookup
                    .as_ref()
                    .and_then(|(identity, _, _)| match identity {
                        ContainerIdentity::Playlist(id) => Some(*id),
                        _ => None,
                    })
                    .or_else(|| rows.selected().map(|row| row.id))
                    // An extant playlist can still be excluded by the filter.
                    .filter(|id| state.library.playlist_entry_revisions.contains_key(id))
                    .map(ContainerIdentity::Playlist);
                if reset_lookup {
                    rows.retain_identity(identity);
                } else {
                    rows.invalidate_identity(identity, retain_display);
                }
            }
            _ => unreachable!("only container views retain container identities"),
        }
    }

    pub(super) fn refilter(&mut self, queue: &mut QueuePage, state: &TuiSnapshot, query: &str) {
        match self {
            View::Queue => queue.refilter(state),
            View::LibraryResults(results) => results.refilter(),
            View::Tree(_) | View::Playlists(_) => {
                self.retain_container_identity(state, true, false)
            }
            View::PlaylistDetail { detail, .. } => {
                detail.entry_anchor = detail
                    .entry_anchor
                    .or_else(|| detail.entries.selected().map(|entry| entry.id))
                    .or(detail.selected_entry_id);
                detail.entries.clear();
                detail.entries.selection.select(Some(0));
            }
            View::Recent(recent) => {
                let selected_id = recent.selected().map(|entry| entry.track_id);
                recent.entries.loaded = false;
                recent.sync(state, query);
                if selected_id
                    .is_some_and(|id| recent.selected().is_none_or(|entry| entry.track_id != id))
                {
                    recent
                        .entries
                        .selection
                        .select((recent.entries.total != 0).then_some(0));
                    recent.entries.set_viewport(recent.entries.viewport_rows);
                }
            }
        }
    }
}

fn directory_identity(row: &DirectoryRow) -> Option<ContainerIdentity> {
    match row {
        DirectoryRow::Directory { path } => Some(ContainerIdentity::Directory(path.clone())),
        DirectoryRow::OtherTracks => Some(ContainerIdentity::OtherTracks),
        DirectoryRow::Track(_) => None,
    }
}

impl UiState {
    pub(super) fn open_details(&mut self) {
        let (target, source_label, container) = match &self.view {
            View::Recent(recent) => (
                recent.selected().map(|entry| entry.track_id),
                "terminal-recent",
                None,
            ),
            View::Queue => (
                self.queue.selected().map(|row| row.track.id),
                "shell-panel-queue",
                None,
            ),
            View::LibraryResults(results) => (
                results.selected().map(|track| track.id),
                "terminal-search",
                None,
            ),
            View::PlaylistDetail { detail, .. } => (
                detail.entries.selected().map(|entry| entry.track_id),
                "shell-panel-playlists",
                None,
            ),
            View::Tree(tree) => match tree.entries.selected() {
                Some(DirectoryRow::Track(track)) => (Some(track.id), "shell-panel-library", None),
                Some(DirectoryRow::Directory { path }) => (
                    None,
                    "shell-panel-library",
                    Some(path.to_string_lossy().into_owned()),
                ),
                Some(DirectoryRow::OtherTracks) => (
                    None,
                    "library-other",
                    Some(self.i18n.text("library-other").into()),
                ),
                None => (None, "shell-panel-library", None),
            },
            View::Playlists(playlists) => (
                None,
                "shell-panel-playlists",
                playlists.selected().map(|playlist| playlist.name.clone()),
            ),
        };
        self.details = Details {
            target,
            source_label,
            state: container.map_or(DetailState::Loading, |text| {
                DetailState::Container(text.into())
            }),
            ..Details::default()
        };
        self.details_active = true;
        self.startup_hint_deadline = None;
        self.cancel_query();
        self.mark_local_change();
    }

    pub(super) fn sync_details(&mut self, next: &TuiSnapshot) {
        if self.details.sync_snapshot(next, Instant::now()) {
            self.mark_local_change();
        }
    }
}
