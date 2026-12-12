//! Playlist demand and physical gates; cancellation never releases a worker.
use super::{PlaylistBrowser, PlaylistModel, PlaylistRefresh};
use rivu_protocol::query_tracking::QueryTracker;
use rivu_protocol::{
    model::{Page, PlaylistSummary, Query},
    response::{QueryError, QueryResponse, QueryRevisions, ViewResponse},
};
use std::time::{Duration, Instant};
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::gui) enum ViewRequestKind {
    Summaries,
    Entries,
    Selection,
}

impl ViewRequestKind {
    fn for_query(query: &Query) -> Option<Self> {
        Some(match query {
            Query::PlaylistSummaries { .. } => Self::Summaries,
            Query::PlaylistEntries { .. } => Self::Entries,
            Query::PlaylistSummary { .. } => Self::Selection,
            _ => return None,
        })
    }
}
struct ViewDemand {
    query: Query,
    stamp: rivu_protocol::model::QueryStamp,
    selection_generation: u64,
    quiet_until: Instant,
    retired: bool,
}

pub(in crate::gui) type SelectionKey = (u64, rivu_protocol::model::QueryStamp);

#[derive(Default, PartialEq, Eq)]
enum PublicationPhase {
    #[default]
    None,
    Queued,
    Taken,
}

/// One lane owns logical demand and publication independently of physical occupancy.
#[derive(Default)]
struct ViewRequestSlot {
    projection: QueryTracker,
    publication: PublicationPhase,
    worker_active: bool,
    // Latest intent outlives logical cancellation, hiding and worker completion.
    demand: Option<ViewDemand>,
    immediate: bool,
}

enum ViewPublication {
    Obsolete,
    Cancelled,
    Retired,
    Publish,
}

impl ViewRequestSlot {
    fn pending_generation(&self) -> Option<u64> {
        (self.publication != PublicationPhase::None).then(|| self.projection.generation())
    }

    fn request(&self, kind: ViewRequestKind) -> ViewRequest {
        ViewRequest {
            kind,
            pending_generation: self.pending_generation(),
            read: None,
        }
    }

    fn prepare(
        &mut self,
        kind: ViewRequestKind,
        query: Query,
        revisions: QueryRevisions,
        selection_generation: u64,
        now: Instant,
        explicit: bool,
    ) -> ViewRequest {
        let stamp = query.stamp(revisions);
        let changed = self.demand.as_ref().is_none_or(|demand| {
            demand.query != query
                || demand.stamp != stamp
                || demand.selection_generation != selection_generation
        });
        if changed || explicit {
            self.demand = Some(ViewDemand {
                query,
                stamp,
                selection_generation,
                quiet_until: now + Duration::from_millis(80),
                retired: false,
            });
        }
        let demand = self.demand.as_mut().expect("prepared view demand");
        if std::mem::take(&mut self.immediate) {
            demand.quiet_until = now;
        }
        // Replaying an identical rejected snapshot cannot repair it.
        if demand.retired {
            return self.request(kind);
        }
        // Every new intent revokes the old ticket, including offset-only changes
        // and same-query retries, before waiting for the physical worker.
        if !self.projection.sync(&demand.query, revisions) {
            self.projection.cancel();
        }
        self.publication = PublicationPhase::Queued;
        self.take_read(kind, revisions, now)
    }

    fn take_read(
        &mut self,
        kind: ViewRequestKind,
        revisions: QueryRevisions,
        now: Instant,
    ) -> ViewRequest {
        if self.publication != PublicationPhase::Queued || self.worker_active {
            return self.request(kind);
        }
        let demand = self.demand.as_mut().expect("queued view demand");
        let stamp = demand.query.stamp(revisions);
        if demand.stamp != stamp {
            demand.stamp = stamp;
            demand.quiet_until = now + Duration::from_millis(80);
            self.projection.sync(&demand.query, revisions);
        }
        self.publication = PublicationPhase::Taken;
        self.worker_active = true;
        let read = ViewRead {
            query: demand.query.clone(),
            kind,
            generation: self.projection.generation(),
            delay: demand.quiet_until.saturating_duration_since(now),
            selection_generation: demand.selection_generation,
        };
        ViewRequest {
            kind,
            pending_generation: self.pending_generation(),
            read: Some((read, self.projection.ticket())),
        }
    }

    fn dispatch_queued(
        &mut self,
        kind: ViewRequestKind,
        demanded: bool,
        revisions: QueryRevisions,
        now: Instant,
    ) -> (ViewRequest, bool) {
        if self.publication != PublicationPhase::Queued {
            return (self.request(kind), false);
        }
        if !demanded {
            self.cancel();
            return (self.request(kind), true);
        }
        (self.take_read(kind, revisions, now), false)
    }

    fn is_current(&self, generation: u64) -> bool {
        self.pending_generation() == Some(generation)
    }

    fn accepts(
        &self,
        read: &ViewRead,
        revisions: QueryRevisions,
        selection_generation: u64,
    ) -> bool {
        self.is_current(read.generation)
            && (read.kind == ViewRequestKind::Summaries
                || read.selection_generation == selection_generation)
            && self
                .projection
                .accepts(&read.query, read.generation, revisions)
    }

    fn finish(&mut self, generation: u64) -> bool {
        if !self.is_current(generation) {
            return false;
        }
        self.cancel();
        true
    }

    fn cancel(&mut self) {
        self.publication = PublicationPhase::None;
        self.projection.cancel();
    }

    fn release_worker(&mut self) -> bool {
        std::mem::take(&mut self.worker_active)
    }

    fn publish(
        &mut self,
        read: &ViewRead,
        current: QueryRevisions,
        selection_generation: u64,
        response: &QueryResponse,
    ) -> ViewPublication {
        if !self.is_current(read.generation) {
            return ViewPublication::Obsolete;
        }
        let publication = if !self.accepts(read, current, selection_generation) {
            ViewPublication::Cancelled
        } else {
            let expected_payload = matches!(
                (&response.result, read.kind),
                (
                    Ok(ViewResponse::PlaylistSummaries(_)),
                    ViewRequestKind::Summaries
                ) | (
                    Ok(ViewResponse::PlaylistEntries(_)),
                    ViewRequestKind::Entries
                ) | (
                    Ok(ViewResponse::PlaylistSummary(_)),
                    ViewRequestKind::Selection
                )
            );
            if matches!(
                &response.result,
                Err(QueryError::RevisionChanged | QueryError::Cancelled)
            ) || (expected_payload
                && !self
                    .projection
                    .accepts(&read.query, read.generation, response.revisions))
            {
                self.demand.as_mut().expect("prepared view demand").retired = true;
                ViewPublication::Retired
            } else {
                ViewPublication::Publish
            }
        };
        // Timeout and final completion share this one-shot publication right;
        // neither consumption nor cancellation releases physical occupancy.
        self.finish(read.generation);
        publication
    }
}

#[derive(Default)]
pub(super) struct ViewRequests {
    summaries: ViewRequestSlot,
    entries: ViewRequestSlot,
    selection: ViewRequestSlot,
    selection_baseline: Option<SelectionKey>,
    selection_failure: Option<(SelectionKey, String)>,
}

impl ViewRequests {
    fn slot(&self, kind: ViewRequestKind) -> &ViewRequestSlot {
        match kind {
            ViewRequestKind::Summaries => &self.summaries,
            ViewRequestKind::Entries => &self.entries,
            ViewRequestKind::Selection => &self.selection,
        }
    }

    fn slot_mut(&mut self, kind: ViewRequestKind) -> &mut ViewRequestSlot {
        match kind {
            ViewRequestKind::Summaries => &mut self.summaries,
            ViewRequestKind::Entries => &mut self.entries,
            ViewRequestKind::Selection => &mut self.selection,
        }
    }

    fn prepare_view(
        &mut self,
        kind: ViewRequestKind,
        query: Query,
        explicit: bool,
        revisions: QueryRevisions,
        selection_generation: u64,
        now: Instant,
    ) -> ViewRequest {
        let selection_generation = if kind == ViewRequestKind::Summaries {
            0
        } else {
            selection_generation
        };
        self.slot_mut(kind)
            .prepare(kind, query, revisions, selection_generation, now, explicit)
    }
}

/// The demand lane remains observable even while its physical read is queued.
/// Construction stays with the owner, so dispatch cannot supply a different kind.
pub(in crate::gui) struct ViewRequest {
    kind: ViewRequestKind,
    pending_generation: Option<u64>,
    read: Option<(ViewRead, rivu_protocol::query_tracking::QueryTicket)>,
}

impl ViewRequest {
    pub(in crate::gui) fn kind(&self) -> ViewRequestKind {
        self.kind
    }

    pub(in crate::gui) fn pending_generation(&self) -> Option<u64> {
        self.pending_generation
    }

    pub(in crate::gui) fn into_read(
        self,
    ) -> Option<(ViewRead, rivu_protocol::query_tracking::QueryTicket)> {
        self.read
    }
}

/// A reserved physical read. Only completion (including preflight abandonment)
/// releases its gate; logical cancellation only retires its publication rights.
pub(in crate::gui) struct ViewRead {
    pub(in crate::gui) query: Query,
    kind: ViewRequestKind,
    pub(in crate::gui) generation: u64,
    pub(in crate::gui) delay: Duration,
    selection_generation: u64,
}

impl PlaylistModel {
    pub(in crate::gui::playlists) fn sync_entry_projection(
        &mut self,
        revisions: QueryRevisions,
    ) -> bool {
        let Some(id) = self.playlists.selected() else {
            return false;
        };
        let query = self.playlists.entries().query.clone();
        self.playlists
            .track_selection
            .sync_projection(id, query, revisions)
    }

    pub(in crate::gui::playlists) fn playlists(&self) -> &PlaylistBrowser {
        &self.playlists
    }

    /// Selection jobs may mutate identities, never the paired page lifecycle.
    pub(in crate::gui::playlists) fn playlist_selection_mut(
        &mut self,
    ) -> &mut super::super::selection::EntrySelection {
        &mut self.playlists.track_selection
    }

    pub(in crate::gui::playlists) fn view_pending(&self, kind: ViewRequestKind) -> bool {
        self.requests.slot(kind).pending_generation().is_some()
    }

    pub(in crate::gui::playlists) fn view_loading(
        &self,
        kind: ViewRequestKind,
        token: u64,
    ) -> bool {
        self.requests.slot(kind).is_current(token)
    }

    pub(in crate::gui::playlists) fn sync_active_playlist_entry(&mut self) {
        self.playlists.sync_active_entry();
    }

    pub(in crate::gui::playlists) fn accept_playlist_entry_locations(
        &mut self,
        page: Option<Page<rivu_protocol::model::PlaylistEntryLocationRow>>,
    ) {
        self.playlists.accept_entry_locations(page);
    }

    pub(in crate::gui::playlists) fn focus(&self) -> Option<crate::gui::BrowserFocus> {
        self.focus
    }

    pub(in crate::gui::playlists) fn focus_list(&mut self, focus: crate::gui::ListFocus) {
        self.focus = Some(crate::gui::BrowserFocus::List(focus));
    }

    pub(in crate::gui::playlists) fn focus_playlists(&mut self) {
        self.focus = Some(crate::gui::BrowserFocus::Playlists);
    }
    pub(in crate::gui::playlists) fn remove_playlist_selection(&mut self) {
        self.cancel_playlist_read(ViewRequestKind::Selection);
        self.cancel_playlist_read(ViewRequestKind::Entries);
        self.playlists.clear_selection();
    }

    fn accept_playlist_summaries(
        &mut self,
        page: Page<PlaylistSummary>,
        revisions: QueryRevisions,
    ) {
        let removed = page.total == 0
            && self.playlists.summaries().query.is_none()
            && self.playlists.selected().is_some();
        if removed {
            self.remove_playlist_selection();
        }
        if self.playlists.accept_summaries(page) {
            let key = self.playlist_lookup(revisions).map(|(_, key)| key);
            if self
                .requests
                .selection_failure
                .as_ref()
                .map(|(key, _)| *key)
                == key
            {
                // A page can restore the fact, but cannot retire a newer lookup intent.
                self.requests.selection_failure = None;
            }
        }
    }

    /// Resolve selection by identity independently of catalog order and pagination.
    pub(in crate::gui::playlists) fn accept_playlist_lookup(
        &mut self,
        id: i64,
        first: Option<PlaylistSummary>,
    ) {
        if self.playlists.selected() != Some(id) {
            return;
        }
        if let Some(summary) = first.filter(|summary| summary.id == id) {
            self.playlists.accept_selected_summary(summary);
            self.requests.selection_failure = None;
        } else {
            self.remove_playlist_selection();
        }
    }
    fn playlist_request(&self, kind: ViewRequestKind) -> ViewRequest {
        self.requests.slot(kind).request(kind)
    }

    pub(in crate::gui) fn select_playlist(
        &mut self,
        id: i64,
        name: String,
        index: usize,
        now: Instant,
    ) -> bool {
        if !self.playlists.select(id, name, index) {
            return false;
        }
        self.cancel_playlist_read(ViewRequestKind::Selection);
        self.cancel_playlist_read(ViewRequestKind::Entries);
        self.playlists.prepare_entries(id, now);
        true
    }

    pub(in crate::gui) fn request_playlist_summaries(
        &mut self,
        offset: usize,
        page_size: usize,
        revisions: QueryRevisions,
    ) -> ViewRequest {
        self.prepare_playlist_page(false, offset, page_size, true, revisions)
    }

    pub(in crate::gui) fn request_playlist_entries(
        &mut self,
        id: i64,
        offset: usize,
        page_size: usize,
        revisions: QueryRevisions,
        now: Instant,
    ) -> ViewRequest {
        if self.playlists.entries().playlist_id != Some(id) {
            self.cancel_playlist_read(ViewRequestKind::Entries);
            self.playlists.prepare_entries(id, now);
        }
        self.prepare_playlist_page(true, offset, page_size, true, revisions)
    }

    pub(in crate::gui) fn refresh_playlists(&mut self, now: Instant, refresh: PlaylistRefresh) {
        if refresh.summaries {
            self.cancel_playlist_read(ViewRequestKind::Summaries);
            self.playlists.invalidate_summaries(now);
            self.requests.selection_failure = None;
        }
        if refresh.entries {
            self.cancel_playlist_read(ViewRequestKind::Entries);
            if refresh.entry_payload_only {
                self.playlists.invalidate_entry_payload(now);
            } else if let Some(id) = self.playlists.entries().playlist_id {
                self.playlists.prepare_entries(id, now);
            }
        }
    }
    pub(in crate::gui) fn search_playlists(&mut self, query: Option<String>) {
        self.remove_playlist_selection();
        self.cancel_playlist_read(ViewRequestKind::Summaries);
        self.playlists.search_summaries(query);
        self.requests.slot_mut(ViewRequestKind::Summaries).immediate = true;
    }

    pub(in crate::gui) fn search_playlist_entries(&mut self, query: Option<String>) {
        self.cancel_playlist_read(ViewRequestKind::Entries);
        self.playlists.search_entries(query);
        self.requests.slot_mut(ViewRequestKind::Entries).immediate = true;
    }

    pub(in crate::gui) fn cancel_playlist_read(&mut self, kind: ViewRequestKind) {
        self.requests.slot_mut(kind).cancel();
        self.cancel_playlist_state(kind);
    }

    fn cancel_playlist_state(&mut self, kind: ViewRequestKind) {
        match kind {
            ViewRequestKind::Summaries => self.playlists.cancel_page(false),
            ViewRequestKind::Entries => self.playlists.cancel_page(true),
            ViewRequestKind::Selection => {
                self.requests.selection_baseline = None;
                self.requests.selection_failure = None;
            }
        }
    }

    pub(in crate::gui) fn cancel_window_reads(&mut self) {
        for kind in [
            ViewRequestKind::Summaries,
            ViewRequestKind::Entries,
            ViewRequestKind::Selection,
        ] {
            if self.view_pending(kind) {
                self.cancel_playlist_read(kind);
            }
        }
    }
    pub(in crate::gui) fn configure_page_size(&mut self, page_size: usize) {
        if self.page_size == page_size {
            return;
        }
        self.page_size = page_size;
        // Lookup is not a page. Identity, pins and scroll survive size changes.
        self.cancel_playlist_read(ViewRequestKind::Summaries);
        self.cancel_playlist_read(ViewRequestKind::Entries);
        self.playlists.configure_page_size(page_size);
    }
    pub(in crate::gui) fn demand_playlist_summaries(
        &mut self,
        range: std::ops::Range<usize>,
        page_size: usize,
        revisions: QueryRevisions,
    ) -> ViewRequest {
        self.demand_playlist_page(false, range, page_size, revisions)
    }

    pub(in crate::gui) fn demand_playlist_entries(
        &mut self,
        range: std::ops::Range<usize>,
        page_size: usize,
        revisions: QueryRevisions,
    ) -> ViewRequest {
        self.demand_playlist_page(true, range, page_size, revisions)
    }

    pub(in crate::gui) fn retry_playlist_summaries(
        &mut self,
        page_size: usize,
        revisions: QueryRevisions,
    ) -> ViewRequest {
        self.retry_playlist_page(false, page_size, revisions)
    }

    pub(in crate::gui) fn retry_playlist_entries(
        &mut self,
        page_size: usize,
        revisions: QueryRevisions,
    ) -> ViewRequest {
        self.retry_playlist_page(true, page_size, revisions)
    }

    fn prepare_playlist_page(
        &mut self,
        entries: bool,
        offset: usize,
        page_size: usize,
        explicit: bool,
        revisions: QueryRevisions,
    ) -> ViewRequest {
        let query = self.playlists.prepare_page(entries, offset, page_size);
        let request = self.prepare_playlist_read(query, explicit, revisions);
        if request.pending_generation().is_none() {
            self.playlists.cancel_page(entries);
        }
        request
    }

    fn demand_playlist_page(
        &mut self,
        entries: bool,
        range: std::ops::Range<usize>,
        page_size: usize,
        revisions: QueryRevisions,
    ) -> ViewRequest {
        self.request_playlist_page(entries, page_size, revisions, |browser| {
            browser.demand_page(entries, range, page_size)
        })
    }

    fn retry_playlist_page(
        &mut self,
        entries: bool,
        page_size: usize,
        revisions: QueryRevisions,
    ) -> ViewRequest {
        self.request_playlist_page(entries, page_size, revisions, |browser| {
            browser.retry_page(entries, page_size)
        })
    }

    fn request_playlist_page(
        &mut self,
        entries: bool,
        page_size: usize,
        revisions: QueryRevisions,
        offset: impl FnOnce(&mut PlaylistBrowser) -> Option<usize>,
    ) -> ViewRequest {
        let kind = if entries {
            ViewRequestKind::Entries
        } else {
            ViewRequestKind::Summaries
        };
        if entries && self.playlists.entries().playlist_id.is_none() {
            return self.playlist_request(kind);
        }
        let Some(offset) = offset(&mut self.playlists) else {
            return self.playlist_request(kind);
        };
        self.prepare_playlist_page(entries, offset, page_size, false, revisions)
    }

    fn playlist_lookup(&self, revisions: QueryRevisions) -> Option<(Query, SelectionKey)> {
        let id = self.playlists.selected()?;
        let query = Query::PlaylistSummary { playlist_id: id };
        let key = (
            self.playlists.selection_generation(),
            query.stamp(revisions),
        );
        Some((query, key))
    }

    pub(in crate::gui::playlists) fn playlist_lookup_failure(
        &self,
    ) -> Option<(SelectionKey, &str)> {
        self.requests
            .selection_failure
            .as_ref()
            .map(|(key, message)| (*key, message.as_str()))
    }

    pub(in crate::gui) fn prepare_playlist_lookup(
        &mut self,
        revisions: QueryRevisions,
    ) -> ViewRequest {
        let Some((query, key)) = self.playlist_lookup(revisions) else {
            return self.playlist_request(ViewRequestKind::Selection);
        };
        if self.requests.selection_baseline == Some(key) {
            return self.playlist_request(ViewRequestKind::Selection);
        }
        self.requests.selection_failure = None;
        self.requests.selection_baseline = Some(key);
        self.prepare_playlist_read(query, false, revisions)
    }

    pub(in crate::gui::playlists) fn retry_playlist_lookup(
        &mut self,
        failed_key: SelectionKey,
        revisions: QueryRevisions,
    ) -> ViewRequest {
        let Some((query, key)) = self.playlist_lookup(revisions) else {
            return self.playlist_request(ViewRequestKind::Selection);
        };
        if key != failed_key
            || self.playlist_lookup_failure().map(|(key, _)| key) != Some(failed_key)
            || self
                .requests
                .slot(ViewRequestKind::Selection)
                .pending_generation()
                .is_some()
        {
            return self.playlist_request(ViewRequestKind::Selection);
        }
        self.requests.selection_failure = None;
        self.requests.selection_baseline = Some(key);
        self.prepare_playlist_read(query, false, revisions)
    }

    fn prepare_playlist_read(
        &mut self,
        query: Query,
        explicit: bool,
        revisions: QueryRevisions,
    ) -> ViewRequest {
        let kind = ViewRequestKind::for_query(&query).expect("playlist read query");
        let selection_generation = self.playlists.selection_generation();
        self.requests.prepare_view(
            kind,
            query,
            explicit,
            revisions,
            selection_generation,
            Instant::now(),
        )
    }

    pub(in crate::gui) fn queued_playlist_read(
        &mut self,
        kind: ViewRequestKind,
        demanded: bool,
        revisions: QueryRevisions,
    ) -> ViewRequest {
        let (request, cancelled) =
            self.requests
                .slot_mut(kind)
                .dispatch_queued(kind, demanded, revisions, Instant::now());
        if cancelled {
            self.cancel_playlist_state(kind);
        }
        if kind == ViewRequestKind::Selection && request.pending_generation().is_some() {
            self.requests.selection_baseline = self.playlist_lookup(revisions).map(|(_, key)| key);
        }
        request
    }

    pub(in crate::gui) fn playlist_read_current(
        &mut self,
        read: &ViewRead,
        revisions: QueryRevisions,
    ) -> bool {
        self.requests.slot(read.kind).accepts(
            read,
            revisions,
            self.playlists.selection_generation(),
        )
    }

    pub(in crate::gui) fn abandon_playlist_read(&mut self, read: &ViewRead) {
        self.requests.slot_mut(read.kind).release_worker();
        if self.requests.slot_mut(read.kind).finish(read.generation) {
            self.cancel_playlist_state(read.kind);
        }
    }

    pub(in crate::gui) fn complete_playlist_read(
        &mut self,
        read: &ViewRead,
        current: QueryRevisions,
        response: QueryResponse,
    ) -> Option<String> {
        self.requests.slot_mut(read.kind).release_worker();
        self.publish_playlist_read(read, current, response)
    }

    /// Timeout ends publication/loading, but only final completion releases the worker.
    pub(in crate::gui) fn timeout_playlist_read(
        &mut self,
        read: &ViewRead,
        current: QueryRevisions,
        response: QueryResponse,
    ) -> Option<String> {
        self.publish_playlist_read(read, current, response)
    }

    fn publish_playlist_read(
        &mut self,
        read: &ViewRead,
        current: QueryRevisions,
        response: QueryResponse,
    ) -> Option<String> {
        match self.requests.slot_mut(read.kind).publish(
            read,
            current,
            self.playlists.selection_generation(),
            &response,
        ) {
            ViewPublication::Obsolete => return None,
            ViewPublication::Cancelled => {
                self.cancel_playlist_state(read.kind);
                return None;
            }
            ViewPublication::Retired => {
                match read.kind {
                    ViewRequestKind::Summaries => self.playlists.cancel_page(false),
                    ViewRequestKind::Entries => self.playlists.cancel_page(true),
                    // Preserve the baseline so render cannot resubmit this lookup.
                    ViewRequestKind::Selection => {}
                }
                return None;
            }
            ViewPublication::Publish => {}
        }
        match response.result {
            Err(error) => self.fail_playlist_read(read, current, error.to_string()),
            Ok(ViewResponse::PlaylistSummaries(page))
                if read.kind == ViewRequestKind::Summaries =>
            {
                self.accept_playlist_summaries(page, current);
                None
            }
            Ok(ViewResponse::PlaylistEntries(page)) if read.kind == ViewRequestKind::Entries => {
                self.playlists.accept_entries(page);
                None
            }
            Ok(ViewResponse::PlaylistSummary(summary))
                if read.kind == ViewRequestKind::Selection =>
            {
                if let Query::PlaylistSummary { playlist_id: id } = &read.query {
                    self.accept_playlist_lookup(*id, summary);
                }
                None
            }
            _ => {
                self.fail_playlist_read(read, current, "Unexpected playlist query response".into())
            }
        }
    }

    fn fail_playlist_read(
        &mut self,
        read: &ViewRead,
        current: QueryRevisions,
        message: String,
    ) -> Option<String> {
        match read.kind {
            ViewRequestKind::Summaries => self.playlists.fail_page(false, message.clone()),
            ViewRequestKind::Entries => self.playlists.fail_page(true, message.clone()),
            ViewRequestKind::Selection => {
                let key = (read.selection_generation, read.query.stamp(current));
                self.requests.selection_failure = Some((key, message.clone()));
            }
        }
        Some(message)
    }
}

#[cfg(test)]
#[path = "requests/tests.rs"]
mod tests;
