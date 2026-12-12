//! Playlist occurrence selection is independent of bounded metadata pages.
//! Jobs retain compact identities and publish atomically for their original token.
//! Metadata-only changes retry pending navigation without invalidating occurrence identities.
//! The feature owns selection jobs; the window arbitrates newest manual intent.
use super::{PlaylistEvent, PlaylistSelectionRequest, Playlists};
use crate::gui::{coordination::manual_actions::ManualIntentId, occurrence_selection};
use gpui::Context;
pub(in crate::gui) use rivu_protocol::model::PlaylistEntryLocationRow as EntryIdentity;
use rivu_protocol::{
    model::{Command, Page, PlaylistEntryRow, Query},
    response::{PlaylistEntryRevision, QueryError, QueryRevisions, ViewResponse},
};
use std::collections::HashMap;

pub(in crate::gui) struct EntryCommit {
    scope: EntryNavigationScope,
    generation: u64,
    pub(in crate::gui) target: EntryIdentity,
    anchor: Option<EntryIdentity>,
    rows: Option<Vec<EntryIdentity>>,
    multi: bool,
    scroll: bool,
}

enum EntryTarget {
    Row(EntryIdentity),
    Offset(usize),
}

/// Frozen before root cancellation: subsequent input builds on the desired row,
/// not the last committed row, even while range reads are pending.
pub(in crate::gui) struct PreparedEntrySelection {
    scope: EntryNavigationScope,
    target: EntryTarget,
    shift: bool,
    multi: bool,
    all: bool,
}

struct EntryRangeRequest {
    intent: ManualIntentId,
    commit: EntryCommit,
    start: usize,
    end: usize,
}

pub(in crate::gui) fn entry_identity(row: &PlaylistEntryRow) -> EntryIdentity {
    EntryIdentity {
        id: row.id,
        track_id: row.track_id,
        position: row.position,
        offset: row.offset,
    }
}

#[derive(Clone, Copy, Debug, Eq)]
struct EntryNavigationScope {
    playlist_id: i64,
    revision: u64,
    metadata: u64,
    bitrate: u64,
}
impl EntryNavigationScope {
    fn revisions(self) -> QueryRevisions {
        QueryRevisions {
            bitrate: self.bitrate,
            playlist_metadata: Some(PlaylistEntryRevision {
                playlist_id: self.playlist_id,
                revision: self.metadata,
            }),
            playlist_entries: Some(PlaylistEntryRevision {
                playlist_id: self.playlist_id,
                revision: self.revision,
            }),
            ..Default::default()
        }
    }

    fn same_occurrences(self, other: Self) -> bool {
        let stamp =
            |revisions| Query::playlist_entry_locations_stamp(self.playlist_id, false, revisions);
        stamp(self.revisions()) == stamp(other.revisions())
    }
}

impl PartialEq for EntryNavigationScope {
    fn eq(&self, other: &Self) -> bool {
        let query = Query::PlaylistEntries {
            query: None,
            playlist_id: self.playlist_id,
            offset: 0,
            limit: 1,
        };
        query.stamp(self.revisions()) == query.stamp(other.revisions())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EntryNavigationJob {
    scope: EntryNavigationScope,
    generation: u64,
    offset: usize,
    shift: bool,
    multi: bool,
    all: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct EntryNavigationRange {
    start: usize,
    end: usize,
    anchor: EntryIdentity,
    additive: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum EntryNavigationEffect {
    None,
    Reload,
    Retired,
    Failed(String),
    Selected {
        target: EntryIdentity,
        range: Option<EntryNavigationRange>,
    },
}

#[derive(Default)]
pub(in crate::gui) struct EntrySelection {
    selected: HashMap<i64, EntryIdentity>,
    pub(in crate::gui) active: Option<EntryIdentity>,
    anchor: Option<EntryIdentity>,
    generation: u64,
    projection: rivu_protocol::query_tracking::QueryTracker,
    navigation_projection: rivu_protocol::query_tracking::QueryTracker,
    pub(in crate::gui) busy: bool,
    pub(in crate::gui) error: Option<String>,
    pub(in crate::gui) retired: bool,
    navigation: Option<EntryNavigationJob>,
    navigation_target: Option<(EntryNavigationScope, usize)>,
    // Logical cancellation skips queued reads; dispatched reads retain the gate.
    navigation_in_flight: Option<EntryNavigationJob>,
    intent: Option<ManualIntentId>,
    range_request: Option<EntryRangeRequest>,
    range_in_flight: Option<u64>,
    refresh_in_flight: bool,
    refresh_pending: bool,
}
impl EntrySelection {
    fn reclaim_selection_capacity(&mut self, len: usize) {
        occurrence_selection::reclaim_capacity(&mut self.selected, len);
    }
    pub(in crate::gui) fn sync_projection(
        &mut self,
        playlist_id: i64,
        query: Option<String>,
        revisions: QueryRevisions,
    ) -> bool {
        let changed = self.projection.sync(
            &Query::PlaylistEntryLocations {
                query: query.clone(),
                playlist_id,
                entry_ids: Vec::new(),
            },
            revisions,
        );
        if changed {
            self.request_refresh();
        }
        self.navigation_projection.sync(
            &Query::PlaylistEntries {
                query,
                playlist_id,
                offset: 0,
                limit: 1,
            },
            revisions,
        );
        changed
    }

    fn request_refresh(&mut self) {
        self.invalidate();
        self.refresh_pending = true;
    }

    fn prepare_refresh(
        &mut self,
    ) -> Option<(Vec<i64>, u64, rivu_protocol::query_tracking::QueryTicket)> {
        if self.refresh_in_flight || !self.refresh_pending {
            return None;
        }
        self.refresh_pending = false;
        let ids = self.ids();
        if ids.is_empty() {
            return None;
        }
        self.refresh_in_flight = true;
        Some((ids, self.generation, self.projection.ticket()))
    }

    fn retire_refresh(&mut self) -> bool {
        self.refresh_in_flight = false;
        self.refresh_pending
    }

    pub(in crate::gui) fn len(&self) -> usize {
        self.selected.len()
    }
    pub(in crate::gui) fn contains(&self, id: i64) -> bool {
        self.selected.contains_key(&id)
    }
    pub(in crate::gui) fn ready(&self) -> bool {
        !self.busy && self.error.is_none() && !self.retired
    }
    pub(in crate::gui) fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.projection.cancel();
        self.navigation_projection.cancel();
        self.refresh_pending = false;
        self.busy = false;
        self.error = None;
        self.retired = false;
        // The physical worker owns its gate until completion, including after a switch.
        self.navigation = None;
        self.navigation_target = None;
        self.intent = None;
        self.range_request = None;
    }
    pub(in crate::gui) fn cancel_manual(&mut self) {
        if self.intent.is_some() || self.range_request.is_some() {
            self.cancel();
        }
    }
    pub(in crate::gui) fn clear(&mut self) {
        self.cancel();
        self.selected.clear();
        self.reclaim_selection_capacity(0);
        self.active = None;
        self.anchor = None;
    }
    pub(in crate::gui) fn invalidate(&mut self) {
        self.cancel();
        self.busy = !self.selected.is_empty() || self.active.is_some() || self.anchor.is_some();
    }
    pub(in crate::gui) fn select(&mut self, row: EntryIdentity, multi: bool) {
        self.cancel();
        if !multi {
            self.selected.clear();
            self.reclaim_selection_capacity(1);
        }
        if !multi || self.selected.remove(&row.id).is_none() {
            self.selected.insert(row.id, row);
        }
        self.reclaim_selection_capacity(self.selected.len());
        self.active = Some(row);
        self.anchor = Some(row);
    }
    fn begin_selection(
        &mut self,
        intent: ManualIntentId,
        scope: EntryNavigationScope,
        row: EntryIdentity,
        shift: bool,
        multi: bool,
    ) -> Option<EntryCommit> {
        self.intent = Some(intent);
        self.navigation_target = Some((scope, row.offset));
        let commit = EntryCommit {
            scope,
            generation: self.generation,
            target: row,
            anchor: self.anchor,
            rows: None,
            multi,
            scroll: false,
        };
        if shift && let Some(anchor) = self.anchor {
            self.queue_range(
                intent,
                commit,
                anchor.offset.min(row.offset),
                anchor.offset.max(row.offset) + 1,
            );
            None
        } else {
            Some(commit)
        }
    }

    fn queue_range(
        &mut self,
        intent: ManualIntentId,
        commit: EntryCommit,
        start: usize,
        end: usize,
    ) {
        self.busy = true;
        self.intent = Some(intent);
        self.range_request = Some(EntryRangeRequest {
            intent,
            commit,
            start,
            end,
        });
    }

    fn finish_read(&mut self, intent: ManualIntentId, generation: u64) -> bool {
        if self.intent != Some(intent) || !self.current(generation) {
            return false;
        }
        self.busy = false;
        true
    }

    fn begin_navigation(
        &mut self,
        intent: ManualIntentId,
        scope: EntryNavigationScope,
        offset: usize,
        shift: bool,
        multi: bool,
        all: bool,
    ) {
        self.navigate_to(scope, offset, shift, multi, all);
        self.intent = Some(intent);
    }
    pub(in crate::gui) fn ids(&self) -> Vec<i64> {
        let mut ids: Vec<_> = self.selected.keys().copied().collect();
        for owner in [self.active, self.anchor].into_iter().flatten() {
            if !ids.contains(&owner.id) {
                ids.push(owner.id);
            }
        }
        ids
    }
    pub(in crate::gui) fn ordered(&self) -> Vec<EntryIdentity> {
        if !self.ready() {
            return Vec::new();
        }
        occurrence_selection::ordered_by_position(self.selected.values().copied(), |row| {
            row.position
        })
    }
    pub(in crate::gui) fn ordered_ids(&self) -> Vec<i64> {
        if !self.ready() {
            return Vec::new();
        }
        occurrence_selection::ordered_by_position(self.selected.values(), |row| row.position)
            .into_iter()
            .map(|row| row.id)
            .collect()
    }
    fn retire(&mut self) {
        self.cancel();
        self.retired = true;
    }

    fn fail(&mut self, message: String) {
        self.busy = false;
        self.error = Some(message);
        self.navigation = None;
        self.navigation_target = None;
        self.intent = None;
    }
    fn timeout(&mut self, generation: u64, message: String) -> bool {
        if !self.current(generation) {
            return false;
        }
        // Retire publication rights, never the physical navigation/range/refresh gates.
        self.cancel();
        self.fail(message);
        true
    }
    fn current(&self, generation: u64) -> bool {
        self.generation == generation
    }
    pub(in crate::gui) fn reconcile(&mut self, rows: Vec<EntryIdentity>) {
        let restored = occurrence_selection::reconcile(
            rows,
            self.active,
            self.anchor,
            &self.selected,
            |row| row.id,
        );
        self.active = restored.active;
        self.anchor = restored.anchor;
        self.selected = restored.selected;
        self.reclaim_selection_capacity(self.selected.len());
        self.busy = false;
        self.error = None;
        self.retired = false;
    }
    fn complete_range(
        &mut self,
        generation: u64,
        anchor: Option<EntryIdentity>,
        target: EntryIdentity,
        rows: Vec<EntryIdentity>,
        additive: bool,
    ) -> bool {
        if !self.current(generation) {
            return false;
        }
        if !additive {
            self.selected.clear();
            self.reclaim_selection_capacity(rows.len());
        }
        self.selected
            .extend(rows.into_iter().map(|row| (row.id, row)));
        self.anchor = anchor.or(Some(target));
        self.active = Some(target);
        self.busy = false;
        self.navigation = None;
        self.navigation_target = None;
        self.intent = None;
        true
    }
    fn can_select_all(&self, total: usize) -> bool {
        total > 0 && (self.ready() || (self.busy && self.intent.is_some()))
    }

    fn prepare_request(
        &self,
        scope: EntryNavigationScope,
        total: usize,
        request: PlaylistSelectionRequest,
        row: Option<EntryIdentity>,
    ) -> Option<PreparedEntrySelection> {
        let (target, shift, multi, all) = match request {
            PlaylistSelectionRequest::Entry { shift, multi, .. } => {
                if (shift || multi) && !self.can_select_all(total) {
                    return None;
                }
                (EntryTarget::Row(row?), shift, multi, false)
            }
            PlaylistSelectionRequest::Navigate { down, shift, multi } => (
                EntryTarget::Offset(self.navigation_offset(scope, total, down)?),
                shift,
                multi,
                false,
            ),
            PlaylistSelectionRequest::Edge { last } => {
                if !self.can_select_all(total) {
                    return None;
                }
                (
                    EntryTarget::Offset(if last { total - 1 } else { 0 }),
                    false,
                    false,
                    false,
                )
            }
            PlaylistSelectionRequest::All => {
                if !self.can_select_all(total) {
                    return None;
                }
                (EntryTarget::Offset(0), false, false, true)
            }
        };
        Some(PreparedEntrySelection {
            scope,
            target,
            shift,
            multi,
            all,
        })
    }

    fn navigation_offset(
        &self,
        scope: EntryNavigationScope,
        total: usize,
        down: bool,
    ) -> Option<usize> {
        if !self.can_select_all(total) {
            return None;
        }
        let current = self
            .navigation_target
            .filter(|(target_scope, _)| target_scope.same_occurrences(scope))
            .map(|(_, offset)| offset)
            .or(self.active.map(|row| row.offset));
        occurrence_selection::step_offset(current, total, down)
    }
    fn navigate_to(
        &mut self,
        scope: EntryNavigationScope,
        offset: usize,
        shift: bool,
        multi: bool,
        all: bool,
    ) {
        self.cancel();
        self.busy = true;
        self.navigation_target = Some((scope, offset));
        self.navigation = Some(EntryNavigationJob {
            scope,
            generation: self.generation,
            offset,
            shift,
            multi,
            all,
        });
    }
    fn take_navigation(&mut self) -> Option<EntryNavigationJob> {
        if self.navigation_in_flight.is_some() || self.range_in_flight.is_some() {
            return None;
        }
        let job = self.navigation?;
        self.navigation_in_flight = Some(job);
        Some(job)
    }
    fn take_range(&mut self) -> Option<EntryRangeRequest> {
        if self.range_in_flight.is_some() || self.navigation_in_flight.is_some() {
            return None;
        }
        let job = self.range_request.take()?;
        self.range_in_flight = Some(job.commit.generation);
        Some(job)
    }

    fn release_range_worker(&mut self, generation: u64) {
        if self.range_in_flight == Some(generation) {
            self.range_in_flight = None;
        }
    }

    fn finish_navigation(
        &mut self,
        filtered: bool,
        unexpected_response: &str,
        job: EntryNavigationJob,
        scope: Option<EntryNavigationScope>,
        response: rivu_protocol::response::QueryResponse,
    ) -> EntryNavigationEffect {
        if self.navigation_in_flight != Some(job) {
            return EntryNavigationEffect::None;
        }
        self.navigation_in_flight = None;
        if let Some(intent) = self.navigation
            && scope != Some(intent.scope)
        {
            if let Some(scope) = scope.filter(|scope| intent.scope.same_occurrences(*scope)) {
                // Occurrences remain valid; retry the latest intent with current metadata.
                self.navigation = Some(EntryNavigationJob { scope, ..intent });
            } else {
                self.invalidate();
            }
        }
        if scope != Some(job.scope) || !self.current(job.generation) || self.navigation != Some(job)
        {
            return EntryNavigationEffect::None;
        }
        self.navigation = None;
        let response = entry_query_result(response, job.scope, filtered);
        match response {
            Ok(Some(ViewResponse::PlaylistEntries(page))) => {
                let Some(row) = page.rows.first() else {
                    return EntryNavigationEffect::Reload;
                };
                if row.offset != job.offset {
                    self.fail(unexpected_response.into());
                    return EntryNavigationEffect::Failed(unexpected_response.into());
                }
                let target = entry_identity(row);
                let range = if job.all {
                    Some(EntryNavigationRange {
                        start: 0,
                        end: page.total,
                        anchor: target,
                        additive: false,
                    })
                } else if job.shift
                    && let Some(anchor) = self.anchor
                {
                    Some(EntryNavigationRange {
                        start: anchor.offset.min(target.offset),
                        end: anchor.offset.max(target.offset) + 1,
                        anchor,
                        additive: job.multi,
                    })
                } else {
                    None
                };
                self.busy = range.is_some();
                EntryNavigationEffect::Selected { target, range }
            }
            Ok(None) | Err(QueryError::RevisionChanged | QueryError::Cancelled) => {
                self.retire();
                EntryNavigationEffect::Retired
            }
            result => {
                let message = match result {
                    Err(error) => error.to_string(),
                    _ => unexpected_response.into(),
                };
                self.fail(message.clone());
                EntryNavigationEffect::Failed(message)
            }
        }
    }
}

/// Only compact identities accumulate; at most one metadata batch is live.
struct EntryRangePages {
    offset: usize,
    end: usize,
    identities: Vec<EntryIdentity>,
}
impl EntryRangePages {
    fn new(start: usize, end: usize) -> Self {
        Self {
            offset: start,
            end,
            identities: Vec::with_capacity(end - start),
        }
    }
    fn next(&self) -> Option<(usize, usize)> {
        (self.offset < self.end).then(|| {
            (
                self.offset,
                (self.end - self.offset).min(rivu_protocol::model::MAX_QUERY_ROWS),
            )
        })
    }
    fn accept(&mut self, page: Page<PlaylistEntryRow>) -> bool {
        let Some((offset, limit)) = self.next() else {
            return false;
        };
        if page.total < self.end
            || page.rows.is_empty()
            || page.rows.len() > limit
            || page
                .rows
                .iter()
                .enumerate()
                .any(|(index, row)| row.offset != offset + index)
        {
            return false;
        }
        self.identities.extend(page.rows.iter().map(entry_identity));
        self.offset += page.rows.len();
        true
    }
}

/// Publish matches only after every chunk succeeds, including chunks with no hits.
async fn collect_entry_locations(
    ids: &[i64],
    playlist_id: i64,
    i18n: &rivu_presentation::i18n::Localizer,
    mut fetch: impl AsyncFnMut(&[i64]) -> Result<ViewResponse, QueryError>,
) -> Result<Option<Page<EntryIdentity>>, QueryError> {
    let mut locations = None;
    for chunk in ids.chunks(rivu_protocol::model::MAX_QUERY_ROWS) {
        locations = merge_entry_locations(playlist_id, locations, fetch(chunk).await?, i18n)?;
    }
    Ok(locations)
}

fn merge_entry_locations(
    playlist_id: i64,
    previous: Option<Page<EntryIdentity>>,
    response: ViewResponse,
    i18n: &rivu_presentation::i18n::Localizer,
) -> Result<Option<Page<EntryIdentity>>, QueryError> {
    match response {
        ViewResponse::PlaylistEntryLocations(None) => Ok(previous),
        ViewResponse::PlaylistEntryLocations(Some(batch)) if batch.playlist_id == playlist_id => {
            Ok(Some(match previous {
                Some(mut page) => {
                    page.rows.extend(batch.rows);
                    page
                }
                None => Page {
                    total: batch.total,
                    rows: batch.rows,
                },
            }))
        }
        _ => Err(QueryError::Message(
            i18n.text("gl-playlist-selection-response").into(),
        )),
    }
}

/// Transport failures have no playlist scope; only successful payloads can be revision-checked.
fn entry_query_result(
    response: rivu_protocol::response::QueryResponse,
    scope: EntryNavigationScope,
    filtered: bool,
) -> Result<Option<ViewResponse>, rivu_protocol::response::QueryError> {
    let result = response.result?;
    let expected = scope.revisions();
    let current = if let ViewResponse::PlaylistEntryLocations(_) = &result {
        // Location stamps select metadata by filter presence, not search text.
        // Query identity and selection generation own the actual filter value.
        let stamp = |revisions| {
            Query::playlist_entry_locations_stamp(scope.playlist_id, filtered, revisions)
        };
        stamp(response.revisions) == stamp(expected)
    } else {
        let query = Query::PlaylistEntries {
            query: None,
            playlist_id: scope.playlist_id,
            offset: 0,
            limit: 1,
        };
        query.stamp(response.revisions) == query.stamp(expected)
    };
    Ok(current.then_some(result))
}

impl Playlists {
    pub(in crate::gui) fn prepare_selection_request(
        &mut self,
        request: PlaylistSelectionRequest,
        cx: &mut Context<Self>,
    ) -> Option<PreparedEntrySelection> {
        self.refresh(cx);
        let scope = self.playlist_navigation_scope()?;
        let entries = self.browser.playlists().entries();
        let row = match request {
            PlaylistSelectionRequest::Entry { id, index, .. } => entries
                .rows
                .get(index)
                .filter(|row| row.id == id)
                .map(entry_identity),
            _ => None,
        };
        self.browser.playlists().track_selection.prepare_request(
            scope,
            entries.rows.total()?,
            request,
            row,
        )
    }

    pub(in crate::gui) fn prepare_selection(
        &mut self,
        request: PreparedEntrySelection,
        intent: ManualIntentId,
        cx: &mut Context<Self>,
    ) {
        self.intent = Some(intent);
        match request.target {
            EntryTarget::Row(row) => {
                if let Some(commit) = self.browser.playlist_selection_mut().begin_selection(
                    intent,
                    request.scope,
                    row,
                    request.shift,
                    request.multi,
                ) {
                    self.ready_entry_selection(intent, commit, cx);
                } else {
                    self.dispatch_playlist_range(cx);
                }
            }
            EntryTarget::Offset(offset) => {
                self.browser.playlist_selection_mut().begin_navigation(
                    intent,
                    request.scope,
                    offset,
                    request.shift,
                    request.multi,
                    request.all,
                );
                self.dispatch_playlist_navigation(cx);
            }
        }
        cx.notify();
    }

    pub(in crate::gui) fn select_playlist_entry(
        &mut self,
        id: i64,
        index: usize,
        shift: bool,
        multi: bool,
        cx: &mut Context<Self>,
    ) {
        cx.emit(PlaylistEvent::Selection(PlaylistSelectionRequest::Entry {
            id,
            index,
            shift,
            multi,
        }));
    }

    pub(in crate::gui) fn select_all_playlist_entries(&mut self, cx: &mut Context<Self>) {
        cx.emit(PlaylistEvent::Selection(PlaylistSelectionRequest::All));
    }

    pub(in crate::gui) fn navigate_playlist(
        &mut self,
        down: bool,
        shift: bool,
        multi: bool,
        cx: &mut Context<Self>,
    ) {
        cx.emit(PlaylistEvent::Selection(
            PlaylistSelectionRequest::Navigate { down, shift, multi },
        ));
    }

    pub(in crate::gui) fn jump_playlist_edge(&mut self, last: bool, cx: &mut Context<Self>) {
        cx.emit(PlaylistEvent::Selection(PlaylistSelectionRequest::Edge {
            last,
        }));
    }
}

impl Playlists {
    pub(in crate::gui) fn playlist_occurrence_stamp(
        &self,
        playlist_id: i64,
    ) -> rivu_protocol::model::QueryStamp {
        Query::PlaylistEntryLocations {
            query: None,
            playlist_id,
            entry_ids: Vec::new(),
        }
        .stamp(self.state.query_revisions(Some(playlist_id)))
    }

    pub(in crate::gui) fn sync_entry_projection(&mut self, cx: &mut Context<Self>) {
        let revisions = self
            .state
            .query_revisions(self.browser.playlists().selected());
        if self.browser.sync_entry_projection(revisions) {
            self.dispatch_entry_reconcile(cx);
        }
    }

    pub(in crate::gui) fn playlist_revision(&self, id: i64) -> u64 {
        self.state
            .library
            .playlist_entry_revisions
            .get(&id)
            .copied()
            .unwrap_or(0)
    }
    fn entry_job_current(
        &self,
        playlist_id: i64,
        generation: u64,
        revision: u64,
        library: u64,
    ) -> bool {
        self.browser.playlists().selected() == Some(playlist_id)
            && self.browser.playlists().entries().playlist_id == Some(playlist_id)
            && self.browser.playlists().track_selection.current(generation)
            && {
                let query = Query::PlaylistEntryLocations {
                    query: self.browser.playlists().entries().query.clone(),
                    playlist_id,
                    entry_ids: Vec::new(),
                };
                let expected = QueryRevisions {
                    playlist_metadata: Some(PlaylistEntryRevision {
                        playlist_id,
                        revision: library,
                    }),
                    playlist_entries: Some(PlaylistEntryRevision {
                        playlist_id,
                        revision,
                    }),
                    ..Default::default()
                };
                query.stamp(self.state.query_revisions(Some(playlist_id))) == query.stamp(expected)
            }
    }
    fn entry_job_failed(
        &mut self,
        playlist_id: i64,
        generation: u64,
        message: String,
        cx: &mut Context<Self>,
    ) {
        self.refresh(cx);
        if self.browser.playlists().selected() == Some(playlist_id)
            && self.browser.playlists().track_selection.current(generation)
        {
            // Keep the pre-job selection intact; a failed partial range never becomes visible.
            self.browser.playlist_selection_mut().fail(message.clone());
            self.report_error(message, cx);
            cx.notify();
        }
    }

    fn entry_job_timeout(
        &mut self,
        playlist_id: i64,
        generation: u64,
        revision: u64,
        metadata: u64,
        response: rivu_protocol::response::QueryResponse,
        cx: &mut Context<Self>,
    ) -> bool {
        self.refresh(cx);
        if !self.entry_job_current(playlist_id, generation, revision, metadata) {
            return false;
        }
        let Err(error) = response.result else {
            return false;
        };
        let message = error.to_string();
        if self
            .browser
            .playlist_selection_mut()
            .timeout(generation, message.clone())
        {
            self.report_error(message, cx);
            cx.notify();
            return true;
        }
        false
    }
    pub(in crate::gui) fn refresh_entry_selection(&mut self, cx: &mut Context<Self>) {
        self.browser.playlist_selection_mut().request_refresh();
        self.dispatch_entry_reconcile(cx);
    }

    fn finish_entry_reconcile(
        &mut self,
        scope: EntryNavigationScope,
        generation: u64,
        result: Result<Option<Page<EntryIdentity>>, QueryError>,
        cx: &mut Context<Self>,
    ) {
        self.refresh(cx);
        if !self.entry_job_current(
            scope.playlist_id,
            generation,
            scope.revision,
            scope.metadata,
        ) {
            return;
        }
        match result {
            Ok(locations) => self.browser.accept_playlist_entry_locations(locations),
            Err(QueryError::RevisionChanged | QueryError::Cancelled) => {
                self.browser.playlist_selection_mut().retire();
            }
            Err(error) => {
                let message = error.to_string();
                self.browser.playlist_selection_mut().fail(message.clone());
                self.report_error(message, cx);
            }
        }
        cx.notify();
    }

    pub(in crate::gui) fn dispatch_entry_reconcile(&mut self, cx: &mut Context<Self>) {
        let Some(scope) = self.playlist_navigation_scope() else {
            return;
        };
        let Some((ids, generation, ticket)) =
            self.browser.playlist_selection_mut().prepare_refresh()
        else {
            return;
        };
        let EntryNavigationScope {
            playlist_id,
            revision,
            metadata: library,
            ..
        } = scope;
        let handle = self.context.handle().clone();
        let i18n = std::sync::Arc::clone(&self.i18n);
        let filter = self.browser.playlists().entries().query.clone();
        cx.spawn(async move |this, cx| {
            let result = collect_entry_locations(&ids, playlist_id, &i18n, async |chunk| {
                if !this
                    .update(cx, |this, cx| {
                        this.refresh(cx);
                        this.entry_job_current(playlist_id, generation, revision, library)
                    })
                    .unwrap_or(false)
                {
                    return Err(QueryError::Cancelled);
                }
                let handle = handle.clone();
                let entry_ids = chunk.to_vec();
                let ticket = ticket.clone();
                let query = filter.clone();
                let (response, _) = crate::gui::query::run(
                    handle,
                    cx,
                    move |handle| async move {
                        handle
                            .query_if_current(
                                Query::PlaylistEntryLocations {
                                    query,
                                    playlist_id,
                                    entry_ids,
                                },
                                ticket,
                            )
                            .await
                    },
                    |response, cx| {
                        let _ = this.update(cx, |this, cx| {
                            this.entry_job_timeout(
                                playlist_id,
                                generation,
                                revision,
                                library,
                                response,
                                cx,
                            );
                        });
                    },
                )
                .await;
                entry_query_result(response, scope, filter.is_some())?
                    .ok_or(QueryError::RevisionChanged)
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                this.finish_entry_reconcile(scope, generation, result, cx);
                if this.browser.playlist_selection_mut().retire_refresh() {
                    this.dispatch_entry_reconcile(cx);
                }
            });
        })
        .detach();
    }
    pub(in crate::gui) fn select_playlist_container(
        &mut self,
        id: i64,
        name: String,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        self.refresh(cx);
        if self.catalog_row(index).is_none_or(|row| row.id != id) {
            return;
        }
        self.cancel_selection(cx);
        cx.emit(PlaylistEvent::InvalidateManualIntent);
        if self
            .browser
            .select_playlist(id, name, index, cx.background_executor().now())
        {
            self.playlist_entries_search
                .update(cx, |search, cx| search.reset(cx));
            self.request_playlist_entries(id, 0, cx);
            self.sync_entry_projection(cx);
        }
        self.schedule_refresh_wake(cx);
    }

    pub(in crate::gui) fn entry_commit_valid(&self, commit: &EntryCommit) -> bool {
        self.entry_job_current(
            commit.scope.playlist_id,
            commit.generation,
            commit.scope.revision,
            commit.scope.metadata,
        )
    }

    pub(in crate::gui) fn commit_entry_selection(
        &mut self,
        commit: EntryCommit,
        cx: &mut Context<Self>,
    ) {
        if !self.entry_commit_valid(&commit) {
            return;
        }
        self.intent = None;
        let selection = self.browser.playlist_selection_mut();
        if let Some(rows) = commit.rows {
            selection.complete_range(
                commit.generation,
                commit.anchor,
                commit.target,
                rows,
                commit.multi,
            );
        } else {
            selection.select(commit.target, commit.multi);
        }
        self.browser.sync_active_playlist_entry();
        if self.panel_demand("playlists") {
            self.focus_list(cx);
        }
        cx.emit(PlaylistEvent::Metadata(commit.target.track_id));
        if commit.scroll {
            self.context
                .scroll
                .borrow_mut()
                .scroll_list_to("playlist-entries", commit.target.offset);
        }
        cx.notify();
    }

    fn queue_playlist_range(
        &mut self,
        intent: ManualIntentId,
        commit: EntryCommit,
        start: usize,
        end: usize,
        cx: &mut Context<Self>,
    ) {
        self.browser
            .playlist_selection_mut()
            .queue_range(intent, commit, start, end);
        self.dispatch_playlist_range(cx);
    }

    fn dispatch_playlist_range(&mut self, cx: &mut Context<Self>) {
        let Some(mut job) = self.browser.playlist_selection_mut().take_range() else {
            return;
        };
        let generation = job.commit.generation;
        let handle = self.context.handle().clone();
        let ticket = self
            .browser
            .playlist_selection_mut()
            .navigation_projection
            .ticket();
        let i18n = std::sync::Arc::clone(&self.i18n);
        let filter = self.browser.playlists().entries().query.clone();
        cx.spawn(async move |this, cx| {
            let result: Result<Option<Vec<EntryIdentity>>, String> = async {
                let mut pages = EntryRangePages::new(job.start, job.end);
                while let Some((offset, limit)) = pages.next() {
                    if !this
                        .update(cx, |this, cx| {
                            this.refresh(cx);
                            this.manual_intent_current(job.intent)
                                && this.entry_commit_valid(&job.commit)
                        })
                        .unwrap_or(false)
                    {
                        return Ok(None);
                    }
                    let handle = handle.clone();
                    let scope = job.commit.scope;
                    let ticket = ticket.clone();
                    let query = filter.clone();
                    let (response, _) = crate::gui::query::run(
                        handle,
                        cx,
                        move |handle| async move {
                            handle
                                .query_if_current(
                                    Query::PlaylistEntries {
                                        query,
                                        playlist_id: scope.playlist_id,
                                        offset,
                                        limit,
                                    },
                                    ticket,
                                )
                                .await
                        },
                        |response, cx| {
                            let _ = this.update(cx, |this, cx| {
                                this.refresh(cx);
                                if this.manual_intent_current(job.intent)
                                    && this.playlist_navigation_scope() == Some(scope)
                                    && this.entry_job_timeout(
                                        scope.playlist_id,
                                        generation,
                                        scope.revision,
                                        scope.metadata,
                                        response,
                                        cx,
                                    )
                                {
                                    this.fail_manual_intent(job.intent, cx);
                                }
                            });
                        },
                    )
                    .await;
                    let result = match entry_query_result(response, scope, filter.is_some()) {
                        Err(QueryError::RevisionChanged | QueryError::Cancelled) | Ok(None) => {
                            return Ok(None);
                        }
                        Err(error) => return Err(error.to_string()),
                        Ok(Some(result)) => result,
                    };
                    let ViewResponse::PlaylistEntries(page) = result else {
                        return Err(i18n.text("gl-playlist-range-changed").into());
                    };
                    if !pages.accept(page) {
                        return Err(i18n.text("gl-playlist-range-changed").into());
                    }
                }
                Ok(Some(pages.identities))
            }
            .await;
            let _ = this.update(cx, |this, cx| {
                this.browser
                    .playlist_selection_mut()
                    .release_range_worker(generation);
                this.refresh(cx);
                if this.manual_intent_current(job.intent)
                    && this.entry_commit_valid(&job.commit)
                    && this
                        .browser
                        .playlist_selection_mut()
                        .finish_read(job.intent, generation)
                {
                    let query = Query::PlaylistEntries {
                        playlist_id: job.commit.scope.playlist_id,
                        query: None,
                        offset: 0,
                        limit: 0,
                    };
                    let revisions = this
                        .state
                        .query_revisions(Some(job.commit.scope.playlist_id));
                    let impact = query
                        .stamp(job.commit.scope.revisions())
                        .impact(query.stamp(revisions));
                    if impact.payload_changed {
                        job.commit.scope.bitrate = this.state.library.bitrate_revision;
                        this.browser
                            .playlist_selection_mut()
                            .queue_range(job.intent, job.commit, job.start, job.end);
                        this.dispatch_playlist_range(cx);
                        this.dispatch_playlist_navigation(cx);
                        cx.notify();
                        return;
                    }
                    match result {
                        Ok(Some(rows)) => {
                            job.commit.rows = Some(rows);
                            this.ready_entry_selection(job.intent, job.commit, cx);
                        }
                        Err(message) => {
                            this.entry_job_failed(
                                job.commit.scope.playlist_id,
                                generation,
                                message,
                                cx,
                            );
                            this.fail_manual_intent(job.intent, cx);
                        }
                        Ok(None) => {
                            this.browser.playlist_selection_mut().retire();
                            this.fail_manual_intent(job.intent, cx);
                        }
                    }
                }
                this.dispatch_playlist_range(cx);
                this.dispatch_playlist_navigation(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn playlist_navigation_scope(&self) -> Option<EntryNavigationScope> {
        let playlist_id = self.browser.playlists().selected()?;
        (self.browser.playlists().entries().playlist_id == Some(playlist_id)).then(|| {
            EntryNavigationScope {
                playlist_id,
                revision: self.playlist_revision(playlist_id),
                metadata: self
                    .state
                    .library
                    .metadata_revisions
                    .playlist_revision(playlist_id, self.state.library.revision),
                bitrate: self.state.library.bitrate_revision,
            }
        })
    }

    fn dispatch_playlist_navigation(&mut self, cx: &mut Context<Self>) {
        let Some(intent) = self.browser.playlists().track_selection.intent else {
            return;
        };
        if !self.manual_intent_current(intent) {
            return;
        }
        let Some(job) = self.browser.playlist_selection_mut().take_navigation() else {
            return;
        };
        let handle = self.context.handle().clone();
        let ticket = self
            .browser
            .playlist_selection_mut()
            .navigation_projection
            .ticket();
        let query = self.browser.playlists().entries().query.clone();
        cx.spawn(async move |this, cx| {
            let (response, _) = crate::gui::query::run(
                handle,
                cx,
                move |handle| async move {
                    handle
                        .query_if_current(
                            Query::PlaylistEntries {
                                query,
                                playlist_id: job.scope.playlist_id,
                                offset: job.offset,
                                limit: 1,
                            },
                            ticket,
                        )
                        .await
                },
                |response, cx| {
                    let _ = this.update(cx, |this, cx| {
                        this.refresh(cx);
                        if this.manual_intent_current(intent)
                            && this.playlist_navigation_scope() == Some(job.scope)
                            && this.entry_job_timeout(
                                job.scope.playlist_id,
                                job.generation,
                                job.scope.revision,
                                job.scope.metadata,
                                response,
                                cx,
                            )
                        {
                            this.fail_manual_intent(intent, cx);
                        }
                    });
                },
            )
            .await;
            let _ = this.update(cx, |this, cx| {
                this.refresh(cx);
                let scope = this.playlist_navigation_scope();
                let filtered = this.browser.playlists().entries().query.is_some();
                let effect = this.browser.playlist_selection_mut().finish_navigation(
                    filtered,
                    this.i18n.text("gl-playlist-navigation-response"),
                    job,
                    scope,
                    response,
                );
                if this.manual_intent_current(intent) {
                    match effect {
                        EntryNavigationEffect::None => {}
                        EntryNavigationEffect::Retired => this.fail_manual_intent(intent, cx),
                        EntryNavigationEffect::Reload => {
                            this.browser
                                .playlist_selection_mut()
                                .finish_read(intent, job.generation);
                            this.fail_manual_intent(intent, cx);
                            this.report_error(
                                this.i18n.text("gl-playlist-changed-select").into(),
                                cx,
                            );
                        }
                        EntryNavigationEffect::Failed(message) => {
                            this.fail_manual_intent(intent, cx);
                            this.report_error(message, cx);
                        }
                        EntryNavigationEffect::Selected { target, range } => {
                            let commit = EntryCommit {
                                scope: job.scope,
                                generation: job.generation,
                                target,
                                anchor: range.as_ref().map(|range| range.anchor),
                                rows: None,
                                multi: range.as_ref().map_or(job.multi, |range| range.additive),
                                scroll: true,
                            };
                            if let Some(range) = range {
                                this.queue_playlist_range(
                                    intent,
                                    commit,
                                    range.start,
                                    range.end,
                                    cx,
                                );
                            } else {
                                this.ready_entry_selection(intent, commit, cx);
                            }
                        }
                    }
                }
                this.dispatch_playlist_range(cx);
                this.dispatch_playlist_navigation(cx);
                cx.notify();
            });
        })
        .detach();
    }
    pub(in crate::gui) fn remove_playlist_selection(&mut self, cx: &mut Context<Self>) {
        self.refresh(cx);
        let Some(playlist_id) = self.browser.playlists().selected() else {
            return;
        };
        let entry_ids = self.browser.playlists().track_selection.ordered_ids();
        if entry_ids.is_empty() {
            return;
        }
        self.send(
            Command::RemovePlaylistEntries {
                playlist_id,
                entry_ids,
                expected_revision: self.playlist_revision(playlist_id),
            },
            cx,
        );
        // Keep identities until the authoritative refresh confirms removal, including command failure.
    }
}

/// Playlist row constructors shared by the sibling playlist test modules.
#[cfg(test)]
pub(super) mod test_rows {
    use rivu_protocol::model::{PlaylistEntryRow, PlaylistSummary};

    pub(in crate::gui::playlists) fn summary(id: i64, entry_count: usize) -> PlaylistSummary {
        PlaylistSummary {
            id,
            name: format!("playlist {id}"),
            entry_count,
        }
    }

    /// An occurrence whose match offset equals its source position.
    pub(in crate::gui::playlists) fn entry(
        id: i64,
        track_id: i64,
        position: usize,
    ) -> PlaylistEntryRow {
        PlaylistEntryRow {
            id,
            track_id,
            position,
            offset: position,
            title: String::new(),
            path: Default::default(),
            channels: 0,
            sample_rate: 0,
            bits_per_sample: None,
            bitrate_bps: None,
            bitrate_exact: false,
            cue_number: None,
            artist: String::new(),
            album: String::new(),
            duration: None,
            codec: String::new(),
            missing: false,
            favorite: false,
        }
    }
}

#[cfg(test)]
mod tests;
