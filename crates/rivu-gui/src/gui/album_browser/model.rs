use std::{ops::Range, time::Instant};

use rivu_protocol::query_tracking::{QueryTicket, QueryTracker};
use rivu_protocol::{
    model::{AlbumKey, AlbumSort, AlbumSummary, LibraryRow, Query},
    response::{QueryError, QueryResponse, QueryRevisions, ViewResponse},
};

use super::super::paged::PagedRows;

const ALBUM_PAGE: usize = 24;

#[derive(Clone, Copy, Default)]
pub(super) struct DataChange {
    pub albums: bool,
    pub tracks: bool,
}

impl DataChange {
    pub fn any(&self) -> bool {
        self.albums || self.tracks
    }
}

pub(super) struct SyncChange {
    pub data: DataChange,
    pub visibility: bool,
    pub demand: bool,
}

pub(super) struct SelectionChange {
    pub data: DataChange,
    pub reset_tracks: bool,
}

pub(super) struct Request {
    pub query: Query,
    pub generation: u64,
    pub ticket: QueryTicket,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) enum Published {
    #[default]
    None,
    Albums,
    Tracks,
}

pub(super) struct Completion {
    pub data: DataChange,
    pub published: Published,
    pub changed: bool,
}

/// Owns both logical listings and their shared physical query slot. Cancelling a
/// listing never releases that slot: only delivery of the detached worker does.
pub(super) struct AlbumModel {
    visible: bool,
    revisions: QueryRevisions,
    albums_projection: QueryTracker,
    tracks_projection: QueryTracker,
    tracks_key: Option<AlbumKey>,
    page_size: usize,
    worker_pending: bool,
    page_timed_out: bool,
    selected: Option<AlbumKey>,
    selected_revision: u64,
    albums: PagedRows<AlbumSummary>,
    tracks: PagedRows<LibraryRow>,
    query: Option<String>,
    tracks_query: Option<String>,
    sort: AlbumSort,
}

impl Default for AlbumModel {
    fn default() -> Self {
        Self {
            visible: false,
            revisions: QueryRevisions::default(),
            albums_projection: QueryTracker::default(),
            tracks_projection: QueryTracker::default(),
            tracks_key: None,
            page_size: 1,
            worker_pending: false,
            page_timed_out: false,
            selected: None,
            selected_revision: 0,
            albums: PagedRows::default(),
            tracks: PagedRows::default(),
            query: None,
            tracks_query: None,
            sort: AlbumSort::default(),
        }
    }
}

impl AlbumModel {
    pub fn visible(&self) -> bool {
        self.visible
    }
    pub fn selected(&self) -> Option<&AlbumKey> {
        self.selected.as_ref()
    }
    pub fn album_revision(&self) -> u64 {
        self.revisions.album
    }
    pub fn selected_revision(&self) -> u64 {
        self.selected_revision
    }
    pub fn albums(&self) -> &PagedRows<AlbumSummary> {
        &self.albums
    }
    pub fn tracks(&self) -> &PagedRows<LibraryRow> {
        &self.tracks
    }
    pub fn query(&self) -> Option<&str> {
        self.query.as_deref()
    }
    pub fn tracks_query(&self) -> Option<&str> {
        self.tracks_query.as_deref()
    }
    pub fn sort(&self) -> AlbumSort {
        self.sort
    }
    pub fn generation(&self) -> u64 {
        self.active_projection().generation()
    }

    pub fn refresh_deadline(&self) -> Option<Instant> {
        [
            self.albums.refresh_deadline(),
            self.tracks.refresh_deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub fn expire_refresh(&mut self, now: Instant) -> DataChange {
        DataChange {
            albums: self.albums.expire(now),
            tracks: self.tracks.expire(now),
        }
    }

    /// Lets the view preserve its anchor before a revision invalidates rows.
    /// Search/sort transitions reset that anchor explicitly instead.
    pub fn albums_need_refresh(&self, revisions: QueryRevisions) -> bool {
        let stamp = Query::Albums {
            query: None,
            sort: self.sort,
            offset: 0,
            limit: ALBUM_PAGE,
        }
        .stamp(revisions);
        self.albums_projection.stamp() != Some(stamp)
    }

    /// The active listing's count, including its retained presentation during refresh.
    pub fn display_total(&self, now: Instant) -> Option<usize> {
        if self.selected.is_some() {
            self.tracks.display_total(now)
        } else {
            self.albums.display_total(now)
        }
    }

    pub fn sync(
        &mut self,
        visible: bool,
        revisions: QueryRevisions,
        page_size: usize,
        now: Instant,
    ) -> SyncChange {
        let visibility = self.visible != visible;
        let demand = self.page_size != page_size.max(1);
        if demand {
            self.tracks_projection.cancel();
            self.tracks.configure_page_size(page_size.max(1));
        }
        self.page_size = page_size.max(1);
        let data = self.sync_data(revisions, now);
        if visibility && !visible {
            self.cancel();
        }
        self.visible = visible;
        SyncChange {
            data,
            visibility,
            demand,
        }
    }

    pub fn select(&mut self, selected: Option<AlbumKey>, now: Instant) -> SelectionChange {
        let reset_tracks = selected
            .as_ref()
            .is_some_and(|key| self.tracks_key.as_ref() != Some(key));
        if reset_tracks {
            self.tracks_key = selected.clone();
            self.tracks_query = None;
            self.tracks.clear();
            self.selected_revision = self.revisions.album;
        }
        self.selected = selected;
        self.cancel();
        SelectionChange {
            data: self.sync_data(self.revisions, now),
            reset_tracks,
        }
    }

    pub fn set_query(&mut self, query: Option<String>, now: Instant) -> Option<DataChange> {
        if self.query == query {
            return None;
        }
        self.query = query;
        self.albums.clear();
        self.cancel();
        Some(self.sync_data(self.revisions, now))
    }

    pub fn set_tracks_query(&mut self, query: Option<String>, now: Instant) -> Option<DataChange> {
        if self.tracks_query == query {
            return None;
        }
        self.tracks_query = query;
        self.tracks.clear();
        self.cancel();
        Some(self.sync_data(self.revisions, now))
    }

    pub fn toggle_sort(&mut self, now: Instant) -> DataChange {
        self.sort = match self.sort {
            AlbumSort::Title => AlbumSort::Artist,
            AlbumSort::Artist => AlbumSort::Title,
        };
        self.albums.clear();
        self.cancel();
        self.sync_data(self.revisions, now)
    }

    pub fn cancel(&mut self) {
        cancel_pages(&mut self.albums_projection, &mut self.albums);
        cancel_pages(&mut self.tracks_projection, &mut self.tracks);
    }

    pub fn demand_albums(&mut self, range: Range<usize>) {
        self.albums.set_viewport(range, ALBUM_PAGE);
    }

    pub fn demand_tracks(&mut self, range: Range<usize>, generation: u64) -> bool {
        if !self.visible || self.selected.is_none() || generation != self.generation() {
            return false;
        }
        self.tracks.set_viewport(range, self.page_size);
        true
    }

    pub fn retired(&self) -> bool {
        if self.selected.is_some() {
            self.tracks.retired()
        } else {
            self.albums.retired()
        }
    }

    pub fn retry(&mut self, now: Instant) {
        if self.selected.is_some() {
            if self.tracks.retired() {
                self.tracks.refresh_at(now);
            }
            self.tracks.retry();
        } else {
            if self.albums.retired() {
                self.albums.refresh_at(now);
            }
            self.albums.retry();
        }
    }

    pub fn prepare(&mut self) -> Option<Request> {
        if !self.visible || self.worker_pending {
            return None;
        }
        let query = match &self.selected {
            Some(key) => {
                let offset = self.tracks.begin_next(self.page_size)?;
                Query::AlbumTracks {
                    key: key.clone(),
                    query: self.tracks_query.clone(),
                    offset,
                    limit: self.page_size,
                }
            }
            None => {
                let offset = self.albums.begin_next(ALBUM_PAGE)?;
                Query::Albums {
                    query: self.query.clone(),
                    sort: self.sort,
                    offset,
                    limit: ALBUM_PAGE,
                }
            }
        };
        self.worker_pending = true;
        self.page_timed_out = false;
        let generation = self.generation();
        let ticket = if self.selected.is_some() {
            self.tracks_projection.ticket()
        } else {
            self.albums_projection.ticket()
        };
        Some(Request {
            query,
            generation,
            ticket,
        })
    }

    pub fn timeout(
        &mut self,
        query: &Query,
        generation: u64,
        response: QueryResponse,
        current_revisions: QueryRevisions,
        now: Instant,
    ) -> DataChange {
        let data = self.sync_data(current_revisions, now);
        // Timeout consumes this worker's publication rights, not its physical slot.
        self.page_timed_out = true;
        if self.visible
            && self
                .active_projection()
                .accepts(query, generation, current_revisions)
            && let Err(error) = response.result
        {
            self.fail_page(error.to_string());
        }
        data
    }

    pub fn complete_page(
        &mut self,
        query: &Query,
        generation: u64,
        response: QueryResponse,
        current_revisions: QueryRevisions,
        unexpected_response: &str,
        now: Instant,
    ) -> Completion {
        // Re-read authority at delivery, not merely the worker's captured revision.
        let data = self.sync_data(current_revisions, now);
        let mut completion = Completion {
            data,
            published: Published::None,
            changed: false,
        };
        if self.page_timed_out {
            return completion;
        }
        if !self.visible
            || !self
                .active_projection()
                .accepts(query, generation, current_revisions)
        {
            return completion;
        }
        if matches!(
            &response.result,
            Err(QueryError::RevisionChanged | QueryError::Cancelled)
        ) || (matches!(
            (query, &response.result),
            (Query::Albums { .. }, Ok(ViewResponse::Albums(_)))
                | (Query::AlbumTracks { .. }, Ok(ViewResponse::AlbumTracks(_)))
        ) && !self
            .active_projection()
            .accepts(query, generation, response.revisions))
        {
            self.retire_page();
            completion.changed = true;
            return completion;
        }
        match response.result {
            Ok(ViewResponse::Albums(page)) if matches!(query, Query::Albums { .. }) => {
                completion.changed = self.albums.accept_at(page, now);
                completion.published = Published::Albums;
            }
            Ok(ViewResponse::AlbumTracks(page)) if matches!(query, Query::AlbumTracks { .. }) => {
                self.tracks.accept(page);
                self.selected_revision = current_revisions.album;
                completion.published = Published::Tracks;
            }
            Err(error) => {
                self.fail_page(error.to_string());
                completion.changed = true;
            }
            _ => {
                self.fail_page(unexpected_response.to_owned());
                completion.changed = true;
            }
        }
        completion
    }

    /// Only physical completion releases the shared slot, including obsolete work.
    pub fn retire_worker(&mut self) {
        self.worker_pending = false;
        self.page_timed_out = false;
    }

    fn albums_query(&self) -> Query {
        Query::Albums {
            query: self.query.clone(),
            sort: self.sort,
            offset: 0,
            limit: ALBUM_PAGE,
        }
    }

    fn sync_data(&mut self, revisions: QueryRevisions, now: Instant) -> DataChange {
        self.revisions = revisions;
        let albums_query = self.albums_query();
        let albums = sync_pages(
            &mut self.albums_projection,
            &mut self.albums,
            &albums_query,
            revisions,
            now,
        );
        let tracks = self.tracks_key.as_ref().is_some_and(|key| {
            sync_pages(
                &mut self.tracks_projection,
                &mut self.tracks,
                &Query::AlbumTracks {
                    key: key.clone(),
                    query: self.tracks_query.clone(),
                    offset: 0,
                    limit: self.page_size,
                },
                revisions,
                now,
            )
        });
        DataChange { albums, tracks }
    }

    fn active_projection(&self) -> &QueryTracker {
        if self.selected.is_some() {
            &self.tracks_projection
        } else {
            &self.albums_projection
        }
    }

    fn retire_page(&mut self) {
        if self.selected.is_some() {
            self.tracks_projection.cancel();
            self.tracks.retire_pending();
        } else {
            self.albums_projection.cancel();
            self.albums.retire_pending();
        }
    }

    fn fail_page(&mut self, message: String) {
        if self.selected.is_some() {
            self.tracks.fail(message);
        } else {
            self.albums.fail(message);
        }
    }
}

fn sync_pages<T>(
    projection: &mut QueryTracker,
    pages: &mut PagedRows<T>,
    query: &Query,
    revisions: QueryRevisions,
    now: Instant,
) -> bool {
    let impact = projection.impact(query, revisions);
    if !projection.sync(query, revisions) {
        return false;
    }
    if impact.identity_changed {
        pages.clear();
    } else if impact.coordinates_changed {
        // Same-query rows remain display-only until replacement or the owner wake.
        pages.refresh_at(now);
    } else {
        pages.invalidate_payload(now);
    }
    true
}

fn cancel_pages<T>(projection: &mut QueryTracker, pages: &mut PagedRows<T>) {
    projection.cancel();
    pages.cancel_pending();
}

#[cfg(test)]
mod tests;
