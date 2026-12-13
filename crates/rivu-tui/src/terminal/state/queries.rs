use super::*;

use rivu_presentation::{collections::forest_page, navigation::QueueLocateMiss};
use rivu_protocol::query_tracking::QueryTracker;

#[derive(Default)]
pub(in crate::terminal) struct ReadCoordinator {
    pub(in crate::terminal) requested: Option<QueryRequest>,
    pub(super) tracker: QueryTracker,
}

impl ReadCoordinator {
    // Retire the submission. Each view keeps its own failed demand until its
    // identity or selected freshness changes, or an explicit retry clears it.
    fn retire(&mut self) {
        self.requested = None;
        self.tracker.cancel();
    }

    fn submit(
        &mut self,
        demand: ReadSpec,
        state: &TuiSnapshot,
    ) -> (QueryRequest, rivu_protocol::query_tracking::QueryTicket) {
        // A new page demand is a new submission even when protocol identity
        // deliberately excludes its offset and limit (including A-B-A).
        self.tracker.cancel();
        let submission = self.tracker.submit(demand.query(), demand.revisions(state));
        let request = QueryRequest {
            demand: Arc::new(demand),
            submission,
        };
        self.requested = Some(request.clone());
        (request, self.tracker.ticket())
    }
}

impl View {
    fn demand<'a>(
        &'a self,
        state: &TuiSnapshot,
        queue: &'a QueuePage,
        query: &'a str,
    ) -> Option<ReadDemand<'a>> {
        let limit = state.configuration.query_batch_size as usize;
        let available = |kind, offset, failed: Option<&ReadSpec>| {
            let filter = (!matches!(
                kind,
                ReadKind::Search(_)
                    | ReadKind::OtherTracksCount
                    | ReadKind::PlaylistSummary(_)
                    | ReadKind::Track(_)
            ) && !query.is_empty())
            .then_some(query);
            let demand = ReadDemand {
                kind,
                filter,
                offset,
                limit: if matches!(kind, ReadKind::PlaylistSummary(_)) {
                    1
                } else {
                    limit
                },
            };
            (!failed.is_some_and(|failed| demand.matches(failed, state))).then_some(demand)
        };
        if let Some((kind, offset)) = self.query_demand(state, queue, query, limit)
            && let Some(demand) = available(kind, offset, self.page_failure(queue))
        {
            return Some(demand);
        }
        let Self::PlaylistDetail { detail, .. } = self else {
            return None;
        };
        detail
            .summary_dirty
            .then(|| {
                available(
                    ReadKind::PlaylistSummary(detail.playlist_id),
                    0,
                    detail.failed_summary.as_deref(),
                )
            })
            .flatten()
    }

    fn query_demand<'a>(
        &'a self,
        state: &TuiSnapshot,
        queue: &'a QueuePage,
        query: &'a str,
        limit: usize,
    ) -> Option<(ReadKind<'a>, usize)> {
        Some(match self {
            View::Queue => queue.demand(state, limit)?,
            View::LibraryResults(results) => results.demand(query, limit)?,
            View::Tree(tree) if tree.other_tracks => (
                tree.other_query(),
                if tree.anchor.is_some() {
                    0
                } else {
                    tree.entries.next_offset(limit)?
                },
            ),
            View::Tree(tree) if !tree.directory.as_os_str().is_empty() => match tree.anchor {
                Some(track_id) => (
                    ReadKind::DirectorySelection {
                        track_id,
                        path: &tree.directory,
                    },
                    0,
                ),
                None => {
                    let offset = tree.entries.next_offset(limit)?;
                    (ReadKind::Directory(&tree.directory), offset)
                }
            },
            View::Tree(tree) if tree.other_present.is_none() => (ReadKind::OtherTracksCount, 0),
            View::Playlists(playlists) => (ReadKind::Playlists, playlists.next_offset(limit)?),
            View::PlaylistDetail { detail, .. }
                if state
                    .library
                    .playlist_entry_revisions
                    .contains_key(&detail.playlist_id) =>
            {
                match detail.entry_anchor {
                    Some(entry_id) => (
                        ReadKind::PlaylistSelection {
                            playlist_id: detail.playlist_id,
                            entry_id,
                        },
                        0,
                    ),
                    None => (
                        ReadKind::Playlist(detail.playlist_id),
                        detail.entries.next_offset(limit)?,
                    ),
                }
            }
            _ => return None,
        })
    }

    fn page_failure<'a>(&'a self, queue: &'a QueuePage) -> Option<&'a ReadSpec> {
        let page = match self {
            Self::Queue => &queue.rows.failed_request,
            Self::LibraryResults(rows) => &rows.rows.failed_request,
            Self::Tree(tree) => &tree.entries.failed_request,
            Self::Playlists(rows) => &rows.failed_request,
            Self::PlaylistDetail { detail, .. } => &detail.entries.failed_request,
            Self::Recent(recent) => &recent.entries.failed_request,
        };
        page.as_deref()
    }

    fn page_failure_slot<'a>(
        &'a mut self,
        queue: &'a mut QueuePage,
    ) -> &'a mut Option<Arc<ReadSpec>> {
        match self {
            Self::Queue => &mut queue.rows.failed_request,
            Self::LibraryResults(rows) => &mut rows.rows.failed_request,
            Self::Tree(tree) => &mut tree.entries.failed_request,
            Self::Playlists(rows) => &mut rows.failed_request,
            Self::PlaylistDetail { detail, .. } => &mut detail.entries.failed_request,
            Self::Recent(recent) => &mut recent.entries.failed_request,
        }
    }
}

impl View {
    fn accept(
        &mut self,
        queue: &mut QueuePage,
        request: &QueryRequest,
        view: ViewResponse,
    ) -> Result<Option<QueueLocateMiss>, ()> {
        match (self, view) {
            (View::Queue, ViewResponse::QueuePage(page)) if request.demand.kind() == ReadKind::Queue => {
                queue.accept_page(&request.demand, page);
            }
            (View::Queue, ViewResponse::QueueEntryLocations(rows)) => {
let demand = request.demand.borrowed();
                let ReadKind::QueueSelection(queue_id) = demand.kind else { return Err(()); };
                return Ok(queue.locate(queue_id, &rows, demand.filter.is_some()));
            }
            (View::LibraryResults(rows), ViewResponse::LibraryLocate(location)) => rows.locate(location),
            (View::LibraryResults(rows), ViewResponse::LibraryPage(page)) => rows.accept_page(&request.demand, page),
            (View::Tree(tree), ViewResponse::OtherTracksCount(total))
                if !tree.other_tracks && tree.directory.as_os_str().is_empty() =>
            {
                tree.other_present = Some(total != 0);
                tree.entries.clear();
            }
            (View::Tree(tree), ViewResponse::LibraryPage(page)) if tree.other_tracks => {
                tree.entries.insert(
                    request.demand.offset,
                    request.demand.limit,
                    page.total,
                    page.rows.into_iter().map(DirectoryRow::Track).collect(),
                );
                if let Some(DirectoryRow::Track(track)) = tree.entries.selected() {
                    tree.selected_track_id = Some(track.id);
                } else if tree.entries.total == 0 {
                    tree.selected_track_id = None;
                }
            }
            (View::Tree(tree), ViewResponse::LibraryLocate(location)) => {
                let anchor = tree.anchor.take();
                tree.selected_track_id = None;
                if let rivu_protocol::model::LibraryLocateResult::Located(location) = location {
                    tree.selected_track_id = anchor;
                    tree.entries.total = location.total;
                    tree.entries.loaded = true;
                    tree.entries.selection.select(Some(location.offset));
                    tree.entries.set_viewport(tree.entries.viewport_rows);
                }
            }
            (View::Tree(tree), ViewResponse::DirectoryPage(page)) => {
                if tree.entries.resolve_identity(request.demand.offset, page.total, &page.rows, matches_directory_identity) {
                    tree.entries.insert(request.demand.offset, request.demand.limit, page.total, page.rows);
                }
                if tree.entries.identity_lookup.is_some() {
                    tree.selected_track_id = None;
                } else if let Some(DirectoryRow::Track(track)) = tree.entries.selected() {
                    tree.selected_track_id = Some(track.id);
                } else if tree.entries.total == 0 {
                    tree.selected_track_id = None;
                }
            }
            (View::Playlists(playlists), ViewResponse::PlaylistSummaries(page)) => {
                if playlists.resolve_identity(request.demand.offset, page.total, &page.rows, |row, id| {
                    matches!(id, ContainerIdentity::Playlist(target) if row.id == *target)
                }) {
                    playlists.insert(request.demand.offset, request.demand.limit, page.total, page.rows);
                }
            }
            (View::PlaylistDetail { detail, .. }, ViewResponse::PlaylistSummary(summary))
                if request.demand.kind() == ReadKind::PlaylistSummary(detail.playlist_id) =>
            {
                if let Some(summary) = summary
                    && summary.id == detail.playlist_id
                {
                    detail.name = summary.name;
                }
                detail.summary_dirty = false;
            }
            (View::PlaylistDetail { detail, .. }, ViewResponse::PlaylistEntries(page)) => {
                detail
                    .entries
                    .insert(request.demand.offset, request.demand.limit, page.total, page.rows);
                if let Some(entry) = detail.entries.selected() {
                    detail.selected_entry_id = Some(entry.id);
                } else if detail.entries.total == 0 {
                    detail.selected_entry_id = None;
                }
            }
            (
                View::PlaylistDetail { detail, .. },
                ViewResponse::PlaylistEntryLocations(entries),
            ) => {
                if let ReadKind::PlaylistSelection { entry_id, .. } = request.demand.kind() {
                    let located = entries.and_then(|batch| {
                        batch.rows.into_iter().find(|row| row.id == entry_id).map(|row| (row, batch.total))
                    });
                    detail.selected_entry_id = located.as_ref().map(|(row, _)| row.id);
                    if let Some((entry, total)) = located {
                        detail.entries.total = total;
                        detail.entries.loaded = true;
                        detail.entries.selection.select(Some(entry.offset));
                        detail.entries.set_viewport(detail.entries.viewport_rows);
                    }
                    detail.entry_anchor = None;
                } else {
                    return Err(());
                }
            }
            _ => {
                return Err(());
            }
        }
        Ok(None)
    }
}

fn matches_directory_identity(row: &DirectoryRow, identity: &ContainerIdentity) -> bool {
    match (row, identity) {
        (DirectoryRow::Directory { path }, ContainerIdentity::Directory(target)) => path == target,
        (DirectoryRow::OtherTracks, ContainerIdentity::OtherTracks) => true,
        _ => false,
    }
}

impl UiState {
    pub(in crate::terminal) fn prepare_local_view(&mut self, state: &TuiSnapshot) -> bool {
        let View::Tree(tree) = &mut self.view else {
            return false;
        };
        if tree.other_tracks || !tree.directory.as_os_str().is_empty() {
            return false;
        }
        // Do not clamp the saved selection against a provisional root-only total.
        let Some(other_present) = tree.other_present else {
            return false;
        };
        let limit = (state.configuration.query_batch_size as usize).max(1);
        let root_count = tree.roots.len();

        let mut changed = tree.entries.locate_identity(|identity| match identity {
            ContainerIdentity::Directory(path) => tree.roots.binary_search(path).ok(),
            ContainerIdentity::OtherTracks => other_present.then_some(root_count),
            ContainerIdentity::Playlist(_) => None,
        });
        while let Some(offset) = tree.entries.next_offset(limit) {
            let page = forest_page(&tree.roots, other_present, offset, limit);
            tree.entries.insert(offset, limit, page.total, page.rows);
            changed = true;
        }
        changed
    }

    pub(super) fn reconcile_read(&mut self, state: &TuiSnapshot) {
        if self.reads.requested.as_ref().is_some_and(|request| {
            !self
                .next_demand(state)
                .is_some_and(|demand| demand.matches(&request.demand, state))
        }) {
            self.reads.retire();
        }
    }

    // A pending demand is borrowed on every input-loop tick. Own its query only
    // when it actually replaces the worker's submission.
    pub(in crate::terminal) fn prepare_query_request(
        &mut self,
        state: &TuiSnapshot,
    ) -> Option<(QueryRequest, rivu_protocol::query_tracking::QueryTicket)> {
        let Some(demand) = self.next_demand(state) else {
            if self.reads.requested.is_some() {
                self.reads.retire();
            }
            return None;
        };
        if self
            .reads
            .requested
            .as_ref()
            .is_some_and(|request| demand.matches(&request.demand, state))
        {
            return None;
        }
        let demand = demand.own(state);
        let request = self.reads.submit(demand, state);
        if self.details_active {
            self.details.begin_query(Instant::now());
        }
        Some(request)
    }

    #[cfg(test)]
    pub(in crate::terminal) fn query_request(
        &mut self,
        state: &TuiSnapshot,
    ) -> Option<QueryRequest> {
        self.prepare_query_request(state);
        self.reads.requested.clone()
    }

    fn next_demand(&self, state: &TuiSnapshot) -> Option<ReadDemand<'_>> {
        if self.details_active {
            return self.details.demand(state);
        }
        if self.show_help {
            return None;
        }
        self.view
            .demand(state, &self.queue, &self.search.applied_query)
    }

    fn fail_query(&mut self, request: &QueryRequest, error: QueryError) -> bool {
        self.reads.requested = None;
        match request.demand.kind() {
            ReadKind::Track(_) => {
                self.details.retained = None;
                self.details.failed_request = Some(request.demand.clone());
            }
            ReadKind::PlaylistSummary(_) => {
                if let View::PlaylistDetail { detail, .. } = &mut self.view {
                    detail.failed_summary = Some(request.demand.clone());
                }
            }
            _ => {
                *self.view.page_failure_slot(&mut self.queue) = Some(request.demand.clone());
                let retained = if matches!(self.view, View::Queue) {
                    self.queue.refresh_deadline()
                } else {
                    self.view.refresh_deadline()
                };
                self.view.discard_refresh();
                if matches!(self.view, View::Queue) {
                    self.queue.discard_refresh();
                }
                if retained.is_some() {
                    self.mark_local_change();
                }
            }
        }
        // An obsolete demand is parked quietly until its identity or freshness changes.
        if matches!(error, QueryError::RevisionChanged | QueryError::Cancelled) {
            if self.details_active {
                self.details.state = DetailState::Retired;
                self.mark_local_change();
            }
            return false;
        }
        let message = error.to_string();
        if self.details_active {
            self.details.stamp = Some(request.demand.stamp);
            self.details.error_scroll = 0;
            self.details.state = DetailState::Error(message.into());
            self.mark_local_change();
        } else {
            self.set_notice(message, NoticeKind::Error);
        }
        true
    }

    fn unexpected_query(&mut self, request: &QueryRequest) -> bool {
        self.fail_query(
            request,
            QueryError::Message(self.i18n.text("terminal-unexpected-response").into()),
        )
    }

    pub(in crate::terminal) fn apply_query(
        &mut self,
        state: &TuiSnapshot,
        request: &QueryRequest,
        result: Result<QueryResult, QueryError>,
    ) -> bool {
        if !self
            .next_demand(state)
            .is_some_and(|demand| demand.matches(&request.demand, state))
            || !self
                .reads
                .tracker
                .accepts_submission(request.submission, request.demand.revisions(state))
        {
            if self.reads.requested.as_ref() == Some(request) {
                self.reads.requested = None;
            }
            if self.details_active
                && matches!(request.demand.kind(), ReadKind::Track(id) if Some(id) == self.details.target)
                && self.details.retained.take().is_some()
            {
                self.mark_local_change();
            }
            return false;
        }
        let result = match result {
            Ok(result) => result,
            Err(error) => return self.fail_query(request, error),
        };
        if !request.demand.accepts_view(&result.view) {
            return self.unexpected_query(request);
        }
        if !self
            .reads
            .tracker
            .accepts_submission(request.submission, result.revisions)
        {
            return self.fail_query(request, QueryError::RevisionChanged);
        }
        if self.details_active {
            if !self.details.accept(request.demand.stamp, result.view) {
                return self.unexpected_query(request);
            }
            self.reads.requested = None;
            self.mark_local_change();
            return true;
        }
        let now_missed = match self.view.accept(&mut self.queue, request, result.view) {
            Ok(now_missed) => now_missed,
            Err(()) => return self.unexpected_query(request),
        };
        if let Some(miss) = now_missed {
            let message = match miss {
                QueueLocateMiss::Missing => "terminal-now-unavailable",
                QueueLocateMiss::Filtered => "terminal-now-filtered",
            };
            self.set_notice(self.i18n.text(message).into(), NoticeKind::Warning);
        }
        self.prepare_local_view(state);
        self.mark_local_change();
        true
    }

    // Entry navigation retires submissions and retries entry reads, but cannot
    // reopen an unchanged failed playlist-title demand.
    pub(super) fn cancel_query(&mut self) {
        self.reads.retire();
        if self.details_active {
            self.details.failed_request = None;
        } else {
            *self.view.page_failure_slot(&mut self.queue) = None;
        }
    }

    pub(super) fn reopen_view_queries(&mut self) {
        self.cancel_query();
        if let View::PlaylistDetail { detail, .. } = &mut self.view {
            detail.failed_summary = None;
        }
    }
}
