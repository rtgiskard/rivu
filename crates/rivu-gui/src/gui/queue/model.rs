use crate::gui::{coordination::manual_actions::ManualIntentId, occurrence_selection, paged};
pub(in crate::gui) use rivu_protocol::model::QueueIdentity;
use rivu_protocol::query_tracking::{QuerySubmission, QueryTracker};
use rivu_protocol::{
    model::{Query, QueryIdentity, QueryStamp, QueueRow},
    response::{QueryError, QueryRevisions, ViewResponse},
};
use std::{collections::HashMap, ops::Range, time::Instant};

pub(in crate::gui) struct QueueCommit {
    pub(super) stamp: QueryStamp,
    pub(super) generation: u64,
    pub(in crate::gui) target: QueueIdentity,
    pub(super) anchor: QueueIdentity,
    pub(super) rows: Option<Vec<QueueIdentity>>,
    pub(super) multi: bool,
    pub(super) scroll: bool,
}

#[derive(Clone, Copy)]
pub(super) enum QueueTarget {
    Row(QueueIdentity),
    Offset(usize),
}

pub(super) struct QueueJob {
    pub(super) intent: ManualIntentId,
    pub(super) generation: u64,
    pub(super) stamp: QueryStamp,
    pub(super) target: QueueTarget,
    pub(super) anchor: Option<QueueIdentity>,
    pub(super) shift: bool,
    pub(super) all: bool,
    pub(super) multi: bool,
    pub(super) scroll: bool,
    pub(super) total: usize,
    pub(super) query: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct QueueLocateRequest {
    submission: QuerySubmission,
    pub(super) id: u64,
}

pub(super) struct QueueLocateJob {
    pub(super) request: QueueLocateRequest,
    pub(super) query: Query,
}

#[derive(Clone, Copy)]
pub(super) struct QueueLocateReveal {
    pub(super) request: QueueLocateRequest,
    pub(super) position: usize,
    pub(super) scroll: bool,
}

#[derive(Default)]
pub(super) struct QueueLocate {
    pub(super) projection: QueryTracker,
    pending: Option<QueueLocateJob>,
    pub(super) worker: Option<QueueLocateRequest>,
    pub(super) reveal: Option<QueueLocateReveal>,
    pub(super) emphasized: Option<QueueLocateRequest>,
    pub(super) timer: Option<gpui::Task<()>>,
}

impl QueueLocate {
    pub(super) fn invalidate(&mut self) {
        self.projection.cancel();
        self.pending = None;
        self.reveal = None;
        self.emphasized = None;
        self.timer = None;
        // A cancelled lookup still owns the worker gate until its response arrives.
    }

    pub(super) fn begin(
        &mut self,
        id: u64,
        filter: Option<String>,
        revisions: QueryRevisions,
    ) -> QueueLocateRequest {
        self.invalidate();
        let query = Query::QueueEntryLocations {
            query: filter,
            queue_ids: vec![id],
        };
        let request = QueueLocateRequest {
            submission: self.projection.submit(&query, revisions),
            id,
        };
        self.pending = Some(QueueLocateJob { request, query });
        request
    }

    pub(super) fn current(
        &self,
        request: QueueLocateRequest,
        revisions: QueryRevisions,
        current_id: Option<u64>,
    ) -> bool {
        current_id == Some(request.id)
            && self
                .projection
                .accepts_submission(request.submission, revisions)
    }

    pub(super) fn take_job(&mut self) -> Option<QueueLocateJob> {
        if self.worker.is_some() {
            return None;
        }
        let job = self.pending.take()?;
        self.worker = Some(job.request);
        Some(job)
    }

    pub(super) fn release_worker(&mut self, request: QueueLocateRequest) {
        if self.worker == Some(request) {
            self.worker = None;
        }
    }

    pub(super) fn resolve(
        &mut self,
        request: QueueLocateRequest,
        revisions: QueryRevisions,
        position: usize,
    ) {
        if !self.current(request, revisions, Some(request.id)) {
            return;
        }
        self.pending = None;
        self.reveal = Some(QueueLocateReveal {
            request,
            position,
            scroll: true,
        });
    }
}

pub(super) struct QueueReconcileJob {
    pub(super) ids: Vec<u64>,
    pub(super) generation: u64,
    pub(super) stamp: QueryStamp,
    pub(super) query: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum QueueWorker {
    Selection(u64),
    Reconcile(u64),
}

#[derive(Default)]
pub(super) struct QueueBrowser {
    pub(super) rows: paged::PagedRows<QueueRow>,
    pub(super) query: Option<String>,
    pub(super) locate_filtered: Option<u64>,
    pub(super) selected: HashMap<u64, QueueIdentity>,
    pub(super) anchor: Option<QueueIdentity>,
    pub(super) page_projection: QueryTracker,
    pub(super) page_worker: bool,
    pub(super) page_size: usize,
    pub(super) projection: QueryTracker,
    pub(super) reconcile_projection: QueryTracker,
    pub(super) reconcile_pending: Option<QueueReconcileJob>,
    pub(super) busy: bool,
    // Retained identities need relocation before their positions can authorize actions.
    positions_stale: bool,
    // Retained display rows still hold current occurrence positions: only
    // payload-only refreshes retired them since the last structural change.
    retained_positions: bool,
    pub(super) selection_error: Option<String>,
    pub(super) selection_retired: bool,
    pub(super) navigation: Option<usize>,
    pub(super) active: Option<QueueIdentity>,
    pub(super) pending: Option<QueueJob>,
    pub(super) worker: Option<QueueWorker>,
    pub(super) manual: Option<ManualIntentId>,
    pub(super) locate: QueueLocate,
}
impl QueueBrowser {
    fn reclaim_selection_capacity(&mut self, len: usize) {
        occurrence_selection::reclaim_capacity(&mut self.selected, len);
    }
    pub(super) fn len(&self) -> usize {
        self.selected.len()
    }
    pub(super) fn contains(&self, id: &u64) -> bool {
        self.selected.contains_key(id)
    }
    pub(super) fn ready(&self) -> bool {
        !self.busy && !self.positions_stale
    }
    pub(super) fn identity(&self, id: u64) -> Option<QueueIdentity> {
        self.ready()
            .then(|| self.selected.get(&id).copied())
            .flatten()
    }
    pub(super) fn ordered(&self) -> Vec<QueueIdentity> {
        if !self.ready() {
            return Vec::new();
        }
        occurrence_selection::ordered_by_position(self.selected.values().copied(), |row| {
            row.position
        })
    }
    /// A row whose occurrence position is authoritative for the current page
    /// projection: loaded, or retained across payload-only refreshes.
    pub(super) fn positioned(&self, index: usize, now: Instant) -> Option<&QueueRow> {
        self.rows.get(index).or_else(|| {
            self.retained_positions
                .then(|| self.rows.display(index, now))
                .flatten()
        })
    }
    /// Retained rows the viewport still shows; bounded by retention trimming.
    fn shows_retained(&self, now: Instant) -> bool {
        let page_size = self.page_size.max(1);
        let visible = self.rows.visible();
        let end = visible.end.saturating_add(page_size).min(self.rows.len());
        (visible.start / page_size * page_size..end)
            .any(|index| self.rows.get(index).is_none() && self.rows.display(index, now).is_some())
    }
    pub(super) fn operation_rows(&self, source: QueueIdentity, now: Instant) -> Vec<QueueIdentity> {
        // Callers gate on the structure revision; row-value refreshes keep positions.
        if self.positioned(source.offset, now).map(QueueIdentity::from) != Some(source) {
            return Vec::new();
        }
        if self.contains(&source.id) {
            self.ordered()
        } else {
            vec![source]
        }
    }
    pub(super) fn ordered_ids(&self) -> Vec<u64> {
        if !self.ready() {
            return Vec::new();
        }
        occurrence_selection::ordered_by_position(self.selected.values(), |row| row.position)
            .into_iter()
            .map(|row| row.id)
            .collect()
    }
    pub(super) fn active(&self) -> Option<QueueIdentity> {
        self.active
            .or(self.anchor)
            .and_then(|row| self.identity(row.id))
            .or_else(|| {
                self.ready()
                    .then(|| {
                        self.selected
                            .values()
                            .min_by_key(|row| row.position)
                            .copied()
                    })
                    .flatten()
            })
    }
    pub(in crate::gui) fn cancel(&mut self) {
        self.projection.cancel();
        self.reconcile_projection.cancel();
        self.reconcile_pending = None;
        self.busy = false;
        self.navigation = None;
        self.pending = None;
        self.manual = None;
        self.selection_error = None;
        self.selection_retired = false;
    }
    pub(in crate::gui) fn cancel_manual(&mut self) {
        if self.manual.is_some() {
            self.projection.cancel();
            self.navigation = None;
            self.pending = None;
            self.manual = None;
            // A manual action never owns reconciliation or its failure.
            self.busy =
                self.positions_stale && self.selection_error.is_none() && !self.selection_retired;
            if !self.positions_stale {
                self.selection_error = None;
            }
        }
    }
    pub(super) fn clear(&mut self) {
        self.cancel();
        self.selected.clear();
        self.reclaim_selection_capacity(0);
        self.anchor = None;
        self.active = None;
        self.positions_stale = false;
        self.rows.pin(None);
    }
    pub(super) fn change_search(&mut self, query: Option<String>) {
        self.clear();
        self.locate.invalidate();
        self.query = query;
        self.locate_filtered = None;
        self.rows.clear();
    }
    pub(super) fn select(&mut self, row: QueueIdentity, multi: bool) {
        self.cancel();
        self.positions_stale = false;
        if !multi {
            self.selected.clear();
            self.reclaim_selection_capacity(1);
        }
        if multi && self.selected.remove(&row.id).is_some() {
        } else {
            self.selected.insert(row.id, row);
        }
        self.reclaim_selection_capacity(self.selected.len());
        self.anchor = Some(row);
        self.active = Some(row);
        self.rows.pin(Some(row.offset));
    }
    pub(super) fn begin_selection(
        &mut self,
        intent: ManualIntentId,
        revisions: QueryRevisions,
        row: QueueIdentity,
        shift: bool,
        multi: bool,
    ) -> Option<QueueCommit> {
        if !self.ready() && (shift || multi) {
            return None;
        }
        self.manual = Some(intent);
        self.navigation = Some(row.offset);
        let stamp = Query::queue_identity_stamp(self.query.is_some(), revisions);
        let generation = self.projection.generation();
        if shift && self.anchor.is_some() {
            self.busy = true;
            self.pending = Some(QueueJob {
                intent,
                generation,
                stamp,
                target: QueueTarget::Row(row),
                anchor: self.anchor,
                shift,
                all: false,
                multi,
                scroll: false,
                total: self.rows.len(),
                query: self.query.clone(),
            });
            None
        } else {
            Some(QueueCommit {
                stamp,
                generation,
                target: row,
                anchor: row,
                rows: None,
                multi,
                scroll: false,
            })
        }
    }

    pub(super) fn begin_navigation(
        &mut self,
        intent: ManualIntentId,
        revisions: QueryRevisions,
        offset: usize,
        all: bool,
    ) {
        self.manual = Some(intent);
        self.navigation = Some(offset);
        self.busy = true;
        self.pending = Some(QueueJob {
            intent,
            generation: self.projection.generation(),
            stamp: Query::queue_identity_stamp(self.query.is_some(), revisions),
            target: QueueTarget::Offset(offset),
            anchor: self.anchor,
            shift: false,
            all,
            multi: false,
            scroll: true,
            total: self.rows.len(),
            query: self.query.clone(),
        });
    }

    pub(super) fn finish_selection(&mut self, job: &QueueJob, error: Option<&String>) -> bool {
        if self.manual != Some(job.intent) || !self.current(job.generation, job.stamp) {
            return false;
        }
        self.busy = false;
        if error.is_some() {
            self.navigation = None;
            self.manual = None;
        }
        self.selection_error = error.cloned();
        true
    }
    pub(super) fn query(&self) -> Query {
        Query::QueuePage {
            query: self.query.clone(),
            offset: 0,
            limit: 1,
        }
    }
    pub(super) fn selection_query(&self) -> Query {
        Query::QueueIdentityPage {
            query: self.query.clone(),
            offset: 0,
            limit: 1,
        }
    }
    pub(super) fn current(&self, generation: u64, stamp: QueryStamp) -> bool {
        self.projection.accepts_stamp(
            QueryIdentity::QueueIdentityPage(&self.query),
            generation,
            stamp,
        )
    }
    pub(super) fn sync(&mut self, revisions: QueryRevisions, total: usize, now: Instant) -> bool {
        let query = self.query();
        let impact = self.page_projection.impact(&query, revisions);
        let changed = self.page_projection.sync(&query, revisions);
        if changed {
            if impact.identity_changed {
                self.rows.clear();
                self.retained_positions = false;
            } else if impact.coordinates_changed {
                self.rows.refresh_at(now);
                self.retained_positions = false;
            } else {
                // Previously retained rows may already have lost their positions.
                self.retained_positions = self.retained_positions || !self.shows_retained(now);
                self.rows.invalidate_payload(now);
            }
            // Payload-only changes keep occurrence positions: selection, range
            // and locate jobs stay bound to their current identity stamps.
            if impact.coordinates_changed {
                self.locate.invalidate();
                self.locate_filtered = None;
                self.projection.sync(&self.selection_query(), revisions);
                self.cancel();
                self.schedule_reconcile(revisions);
            }
        }
        if self.query.is_none() {
            // The snapshot count is authoritative even when DATA invalidation retired the pages.
            self.rows.set_total(total);
        }
        changed
    }
    pub(super) fn retry_selection(
        &mut self,
        revisions: QueryRevisions,
        total: usize,
        now: Instant,
    ) -> bool {
        if self.sync(revisions, total, now) {
            return true;
        }
        if self.selection_error.is_none() && !self.selection_retired {
            return false;
        }
        self.cancel();
        self.schedule_reconcile(revisions);
        true
    }

    pub(super) fn retry_page(
        &mut self,
        revisions: QueryRevisions,
        total: usize,
        now: Instant,
    ) -> Range<usize> {
        self.rows.retry();
        if !self.ready() {
            self.retry_selection(revisions, total, now);
        }
        self.rows.visible()
    }

    // Must precede host refresh, which can submit replacement demand.
    pub(super) fn retire_page_worker(&mut self) {
        self.page_worker = false;
    }

    pub(super) fn accept_page(
        &mut self,
        query: &Query,
        generation: u64,
        response: rivu_protocol::response::QueryResponse,
        unexpected: impl FnOnce() -> String,
    ) {
        if self.page_projection.generation() != generation
            || !self.page_projection.matches_identity(query)
        {
            return;
        }
        if matches!(
            &response.result,
            Err(QueryError::RevisionChanged | QueryError::Cancelled)
        ) || (matches!(&response.result, Ok(ViewResponse::QueuePage(_)))
            && !self
                .page_projection
                .accepts(query, generation, response.revisions))
        {
            self.page_projection.cancel();
            self.rows.retire_pending();
            return;
        }
        match response.result {
            Ok(ViewResponse::QueuePage(page)) => self.rows.accept(page),
            Err(error) => self.rows.fail(error.to_string()),
            _ => self.rows.fail(unexpected()),
        }
    }
    pub(super) fn reconcile_query(&self) -> Query {
        Query::QueueEntryLocations {
            query: self.query.clone(),
            queue_ids: Vec::new(),
        }
    }
    fn schedule_reconcile(&mut self, revisions: QueryRevisions) {
        let mut ids: Vec<_> = self.selected.keys().copied().collect();
        if let Some(anchor) = self.anchor
            && !self.selected.contains_key(&anchor.id)
        {
            ids.push(anchor.id);
        }
        if ids.is_empty() {
            return;
        }
        let query = self.reconcile_query();
        self.reconcile_projection.sync(&query, revisions);
        self.positions_stale = true;
        self.busy = true;
        self.selection_retired = false;
        self.reconcile_pending = Some(QueueReconcileJob {
            ids,
            generation: self.reconcile_projection.generation(),
            stamp: query.stamp(revisions),
            query: self.query.clone(),
        });
    }
    pub(super) fn reconcile_current(
        &self,
        job: &QueueReconcileJob,
        revisions: QueryRevisions,
    ) -> bool {
        self.reconcile_projection.accepts_stamp(
            QueryIdentity::QueueEntryLocations(&[], &self.query),
            job.generation,
            job.stamp,
        ) && Query::queue_identity_stamp(self.query.is_some(), revisions) == job.stamp
    }
    pub(super) fn finish_reconcile(
        &mut self,
        job: &QueueReconcileJob,
        revisions: QueryRevisions,
        result: Result<Vec<QueueIdentity>, String>,
    ) -> bool {
        if !self.reconcile_current(job, revisions) {
            return false;
        }
        match result {
            Ok(rows) => self.reconcile(rows),
            Err(error) => {
                // Identity survives, but its old positions cannot authorize selection or ranges.
                self.busy = false;
                self.selection_error = Some(error);
                self.reconcile_projection.cancel();
                self.reconcile_pending = None;
                // Only physical completion releases the worker gate.
            }
        }
        true
    }
    pub(super) fn retire_reconcile(&mut self, job: &QueueReconcileJob, revisions: QueryRevisions) {
        if self.reconcile_current(job, revisions) {
            self.busy = false;
            self.selection_retired = true;
            self.reconcile_projection.cancel();
            self.reconcile_pending = None;
        }
    }

    pub(super) fn take_reconcile_job(&mut self) -> Option<QueueReconcileJob> {
        if self.worker.is_some() {
            return None;
        }
        let job = self.reconcile_pending.take()?;
        self.worker = Some(QueueWorker::Reconcile(job.generation));
        Some(job)
    }
    pub(super) fn release_reconcile_worker(&mut self, generation: u64) {
        if self.worker == Some(QueueWorker::Reconcile(generation)) {
            self.worker = None;
        }
    }
    pub(super) fn page_loading(&self, generation: u64) -> bool {
        self.page_worker && self.page_projection.generation() == generation
    }

    /// Revoke page publication without releasing the physical worker gate.
    pub(super) fn cancel_page_read(&mut self) {
        if self.page_worker {
            self.page_projection.cancel();
            self.rows.cancel_pending();
        }
    }

    pub(super) fn cancel_page_demand(&mut self) {
        self.cancel_page_read();
        if self.locate.worker.is_some() {
            self.locate.invalidate();
        }
    }

    pub(super) fn demand_page(
        &mut self,
        range: Range<usize>,
        limit: usize,
    ) -> Option<(Query, u64)> {
        if self.page_size != limit {
            self.page_size = limit;
            self.page_projection.cancel();
            self.rows.configure_page_size(limit);
        }
        let offset = self.rows.demand(range, limit)?;
        if self.page_worker {
            return None;
        }
        self.rows.begin(offset, limit);
        self.page_worker = true;
        Some((
            Query::QueuePage {
                query: self.query.clone(),
                offset,
                limit,
            },
            self.page_projection.generation(),
        ))
    }
    pub(super) fn reconcile(&mut self, rows: Vec<QueueIdentity>) {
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
        self.positions_stale = false;
        self.selection_error = None;
        self.selection_retired = false;
        self.rows.pin(self.active().map(|row| row.offset));
    }
    pub(super) fn take_job(&mut self) -> Option<QueueJob> {
        if self.worker.is_some() {
            return None;
        }
        let job = self.pending.take()?;
        self.worker = Some(QueueWorker::Selection(job.generation));
        Some(job)
    }

    pub(super) fn release_worker(&mut self, generation: u64) {
        if self.worker == Some(QueueWorker::Selection(generation)) {
            self.worker = None;
        }
    }

    pub(super) fn complete_range(
        &mut self,
        generation: u64,
        stamp: QueryStamp,
        anchor: QueueIdentity,
        target: QueueIdentity,
        rows: Vec<QueueIdentity>,
        additive: bool,
    ) -> bool {
        if !self.current(generation, stamp) {
            return false;
        }
        if !additive {
            self.selected.clear();
            self.reclaim_selection_capacity(rows.len());
        }
        self.selected
            .extend(rows.into_iter().map(|row| (row.id, row)));
        self.anchor = Some(anchor);
        self.active = Some(target);
        self.busy = false;
        self.positions_stale = false;
        self.navigation = None;
        self.manual = None;
        self.rows.pin(Some(target.offset));
        true
    }
}

#[cfg(test)]
mod tests;
