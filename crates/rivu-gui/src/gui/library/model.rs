//! Library projection and selection identities, independent of the window shell.
use super::{DirectoryTree, LibraryNode, TreeBranch, selection::LibrarySelection};
use crate::gui::coordination::manual_actions::ManualIntentId;
use gpui::ScrollStrategy;
use rivu_presentation::refresh::RefreshDeadline;
use rivu_protocol::model::{DirectoryRow, LibrarySort, Page, Query, QueryStamp};
use rivu_protocol::query_tracking::{QueryEpoch, QueryTracker};
use rivu_protocol::response::{QueryError, QueryResponse, QueryRevisions, ViewResponse};
use std::{collections::HashSet, ops::Range, rc::Rc, time::Instant};

pub(in crate::gui) fn merge_selection(
    tracks: &mut HashSet<i64>,
    nodes: &mut HashSet<LibraryNode>,
    range: impl IntoIterator<Item = LibraryNode>,
    additive: bool,
) {
    if !additive {
        tracks.clear();
        nodes.clear();
    }
    for node in range {
        match node {
            LibraryNode::Track(id) => {
                tracks.insert(id);
            }
            LibraryNode::Directory(_) | LibraryNode::OtherTracks => {
                nodes.insert(node);
            }
        }
    }
}
#[derive(Default)]
struct RootCounts {
    owner: QueryTracker,
    roots: Vec<std::path::PathBuf>,
    totals: std::collections::HashMap<std::path::PathBuf, usize>,
    aggregate: Option<usize>,
    retained: std::collections::HashMap<std::path::PathBuf, usize>,
    retention: RefreshDeadline,
    pending: Option<usize>,
    failed: HashSet<usize>,
    settled: bool,
    retired: bool,
}

impl RootCounts {
    fn invalidate(&mut self) {
        self.owner.cancel();
        self.totals.clear();
        self.aggregate = None;
        self.retained.clear();
        self.retention.clear();
        self.pending = None;
        self.failed.clear();
        self.settled = false;
        self.retired = false;
    }
}

#[derive(Default)]
struct SearchCounts {
    epoch: QueryEpoch,
    // Logical cancellation retires the epoch, not the physical worker slot.
    worker: Option<u64>,
    blocked: Option<CountBlock>,
    scope: Option<Rc<SearchCountScope>>,
    stamp: QueryStamp,
    result: Option<(QueryStamp, SearchCountResult)>,
    retention: RefreshDeadline,
}

#[derive(Default)]
struct OtherCount {
    owner: QueryTracker,
    worker: Option<u64>,
    total: Option<usize>,
    blocked: Option<CountBlock>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CountBlock {
    Failed,
    Retired,
}

pub(super) struct OtherCountRequest {
    pub(super) ticket: rivu_protocol::query_tracking::QueryTicket,
    generation: u64,
}

pub(super) struct SearchCountScope {
    pub(super) roots: Vec<std::path::PathBuf>,
    pub(super) query: Option<String>,
    pub(super) favorite: Option<bool>,
    pub(super) missing: Option<bool>,
}

impl SearchCountScope {
    fn matches(&self, roots: &[std::path::PathBuf], buffer: &LibraryViewBuffer) -> bool {
        self.roots == roots
            && self.query == buffer.query
            && self.favorite == buffer.favorite
            && self.missing == buffer.missing
    }
}

pub(super) const SEARCH_COUNT_QUERY: Query = Query::LibraryMatchCounts {
    roots: Vec::new(),
    query: None,
    favorite: None,
    missing: None,
    include_other: false,
};

#[derive(Clone)]
pub(super) struct SearchCountRequest {
    pub(super) scope: Rc<SearchCountScope>,
    pub(super) stamp: QueryStamp,
    pub(super) other_empty: bool,
    pub(super) ticket: rivu_protocol::query_tracking::QueryTicket,
    generation: u64,
}

pub(super) struct SearchCountResult {
    pub(super) matched: usize,
    pub(super) roots: std::collections::HashMap<std::path::PathBuf, usize>,
    pub(super) other_matched: usize,
}

#[derive(Default)]
pub(super) struct LibraryViewBuffer {
    pub(super) query: Option<String>,
    pub(super) favorite: Option<bool>,
    pub(super) missing: Option<bool>,
    pub(super) sort: LibrarySort,
}

pub(super) struct LibraryBrowser {
    pub(super) projection: QueryTracker,
    search_counts: SearchCounts,
    other_count: OtherCount,
    pub(super) buffer: LibraryViewBuffer,
    pub(super) tree: DirectoryTree,
    pub(super) range_selection: LibrarySelection,
    pub(super) navigation_intent: Option<ManualIntentId>,
    pub(super) selected: HashSet<i64>,
    pub(super) selected_nodes: HashSet<LibraryNode>,
    tree_active: bool,
    favorites_only: bool,
    missing_only: bool,
    force_scan: bool,
    counts: RootCounts,
    pub(super) locate: super::LibraryLocateState,
}

impl Default for LibraryBrowser {
    fn default() -> Self {
        Self {
            projection: Default::default(),
            search_counts: SearchCounts::default(),
            other_count: OtherCount::default(),
            buffer: LibraryViewBuffer {
                sort: LibrarySort::Album,
                ..Default::default()
            },
            tree: DirectoryTree::default(),
            range_selection: LibrarySelection::default(),
            navigation_intent: None,
            selected: HashSet::new(),
            selected_nodes: HashSet::new(),
            tree_active: true,
            favorites_only: false,
            missing_only: false,
            force_scan: false,
            counts: RootCounts::default(),
            locate: Default::default(),
        }
    }
}

impl LibraryBrowser {
    fn reset_search_counts(&mut self) {
        let counts = &mut self.search_counts;
        counts.epoch.cancel();
        counts.result = None;
        counts.blocked = None;
        counts.retention.clear();
    }

    pub(super) fn filtered(&self) -> bool {
        self.buffer.query.is_some()
            || self.buffer.favorite.is_some()
            || self.buffer.missing.is_some()
    }

    /// Reconcile authority even while hidden, independently of the worker slot.
    pub(super) fn sync_search_counts(
        &mut self,
        roots: &[std::path::PathBuf],
        revisions: QueryRevisions,
        now: Instant,
    ) -> bool {
        self.sync_root_counts(roots, revisions.structure, now);
        let counts = &mut self.search_counts;
        let roots_changed = counts
            .scope
            .as_ref()
            .map_or(!roots.is_empty(), |scope| scope.roots != roots);
        let same_scope = counts
            .scope
            .as_ref()
            .is_some_and(|scope| scope.matches(roots, &self.buffer));
        let stamp = SEARCH_COUNT_QUERY.stamp(revisions);
        let changed = !same_scope || counts.stamp != stamp;
        let other = &mut self.other_count;
        let other_changed = other.owner.sync(&Query::OtherTracksCount, revisions) || roots_changed;
        if other_changed {
            if roots_changed {
                other.owner.cancel();
            }
            other.total = None;
            other.blocked = None;
        }
        if changed {
            counts.epoch.cancel();
            counts.stamp = stamp;
            if same_scope {
                if counts.result.is_some() {
                    counts.retention.begin(now);
                }
            } else {
                counts.scope = Some(Rc::new(SearchCountScope {
                    roots: roots.to_vec(),
                    query: self.buffer.query.clone(),
                    favorite: self.buffer.favorite,
                    missing: self.buffer.missing,
                }));
                counts.result = None;
                counts.retention.clear();
            }
            counts.blocked = None;
        }
        if changed || other_changed {
            self.reconcile_forest(roots, now);
        }
        changed
    }

    /// Reconcile complete demand before reserving the sole physical worker.
    /// The boolean reports changed authority, not a reason to erase retained text.
    pub(super) fn prepare_search_counts(
        &mut self,
        roots: &[std::path::PathBuf],
        revisions: QueryRevisions,
        now: Instant,
    ) -> (bool, Option<SearchCountRequest>) {
        let changed = self.sync_search_counts(roots, revisions, now);
        if !changed {
            self.reconcile_forest(roots, now);
        }
        let settled = !self.filtered() || self.total_count() == Some(0);
        let other_empty = self.other_tracks_empty();
        let counts = &mut self.search_counts;
        let request = if settled
            || counts
                .result
                .as_ref()
                .is_some_and(|(stamp, _)| *stamp == counts.stamp)
            || counts.blocked.is_some()
            || counts.worker.is_some()
        {
            None
        } else {
            let generation = counts.epoch.generation();
            counts.worker = Some(generation);
            Some(SearchCountRequest {
                scope: Rc::clone(counts.scope.as_ref().expect("count scope reconciled")),
                stamp: counts.stamp,
                other_empty,
                ticket: counts.epoch.ticket(),
                generation,
            })
        };
        (changed, request)
    }
    pub(super) fn retire_search_counts(&mut self, request: &SearchCountRequest) {
        if self.search_counts.worker == Some(request.generation) {
            self.search_counts.worker = None;
        }
    }

    /// Completion releases its physical slot even when its payload is obsolete.
    /// Failure or lost authority parks the demand until explicit retry or a new stamp.
    pub(super) fn accept_search_counts(
        &mut self,
        request: SearchCountRequest,
        roots: &[std::path::PathBuf],
        revisions: QueryRevisions,
        result: Result<SearchCountResult, CountBlock>,
    ) -> bool {
        let published = self.publish_search_counts(&request, roots, revisions, result);
        self.retire_search_counts(&request);
        published
    }

    pub(super) fn publish_search_counts(
        &mut self,
        request: &SearchCountRequest,
        roots: &[std::path::PathBuf],
        revisions: QueryRevisions,
        result: Result<SearchCountResult, CountBlock>,
    ) -> bool {
        let counts = &mut self.search_counts;
        if counts.worker != Some(request.generation)
            || request.generation != counts.epoch.generation()
            || !request.scope.matches(roots, &self.buffer)
            || request.stamp != SEARCH_COUNT_QUERY.stamp(revisions)
        {
            return false;
        }
        match result {
            Ok(result) => {
                counts.blocked = None;
                counts.retention.clear();
                counts.result = Some((request.stamp, result));
            }
            Err(CountBlock::Retired) => {
                counts.epoch.cancel();
                counts.blocked = Some(CountBlock::Retired);
            }
            Err(CountBlock::Failed) => {
                counts.blocked = Some(CountBlock::Failed);
                counts.retention.clear();
                counts.result = None;
            }
        }
        true
    }

    pub(super) fn search_counts_pending(&self) -> bool {
        self.search_counts.worker.is_some()
    }

    pub(super) fn count_reads_pending(&self) -> bool {
        self.search_counts_pending() || self.other_count.worker.is_some()
    }

    #[cfg(test)]
    pub(super) fn search_counts(&self, now: Instant) -> Option<(usize, usize)> {
        let (matched, total) = self.search_count_parts(now);
        Some((matched?, total?))
    }

    fn total_count(&self) -> Option<usize> {
        let root_total = if self.counts.roots.is_empty() {
            Some(0)
        } else {
            self.counts.aggregate
        };
        root_total
            .zip(self.other_count.total)
            .map(|(roots, other)| roots + other)
    }

    pub(super) fn search_count_parts(&self, now: Instant) -> (Option<usize>, Option<usize>) {
        let total = self.total_count();
        let matched = if !self.filtered() || total == Some(0) {
            total
        } else {
            self.visible_matches_at(total, now)
                .map(|result| result.matched)
        };
        (matched, total)
    }

    fn visible_matches_at(&self, total: Option<usize>, now: Instant) -> Option<&SearchCountResult> {
        let counts = &self.search_counts;
        let (stamp, result) = counts.result.as_ref()?;
        let current = *stamp == counts.stamp;
        // A retained numerator can stand on its own, but not next to a
        // denominator from a different structure revision.
        (current
            || (counts.retention.visible(now)
                && (total.is_none()
                    || stamp.revisions().structure == counts.stamp.revisions().structure)))
            .then_some(result)
    }

    pub(super) fn prepare_other_count(&mut self) -> Option<OtherCountRequest> {
        let other = &mut self.other_count;
        if other.total.is_some() || other.blocked.is_some() || other.worker.is_some() {
            return None;
        }
        let generation = other.owner.generation();
        other.worker = Some(generation);
        Some(OtherCountRequest {
            generation,
            ticket: other.owner.ticket(),
        })
    }

    pub(super) fn retire_other_count(&mut self, request: &OtherCountRequest) {
        if self.other_count.worker == Some(request.generation) {
            self.other_count.worker = None;
        }
    }

    pub(super) fn publish_other_count(
        &mut self,
        request: &OtherCountRequest,
        roots: &[std::path::PathBuf],
        revisions: QueryRevisions,
        response: &QueryResponse,
        now: Instant,
    ) -> bool {
        let other = &mut self.other_count;
        let query = Query::OtherTracksCount;
        if other.worker != Some(request.generation)
            || self
                .search_counts
                .scope
                .as_ref()
                .is_none_or(|scope| scope.roots != roots)
            || !other.owner.accepts(&query, request.generation, revisions)
        {
            return false;
        }
        match &response.result {
            Ok(ViewResponse::OtherTracksCount(total))
                if query.stamp(response.revisions) == query.stamp(revisions) =>
            {
                other.total = Some(*total);
                self.reconcile_forest(roots, now);
            }
            Ok(ViewResponse::OtherTracksCount(_))
            | Err(QueryError::RevisionChanged | QueryError::Cancelled) => {
                // Park this logical demand without releasing the physical worker.
                other.owner.cancel();
                other.blocked = Some(CountBlock::Retired);
                return false;
            }
            _ => other.blocked = Some(CountBlock::Failed),
        }
        true
    }

    pub(super) fn other_tracks_empty(&self) -> bool {
        self.other_count.total == Some(0)
    }

    pub(super) fn forest_page(
        &self,
        roots: &[std::path::PathBuf],
        offset: usize,
        limit: usize,
    ) -> Page<DirectoryRow> {
        rivu_presentation::collections::forest_page(
            roots,
            !self.other_tracks_empty(),
            offset,
            limit,
        )
    }

    fn reconcile_forest(&mut self, roots: &[std::path::PathBuf], now: Instant) {
        let show_other = !self.other_tracks_empty();
        if self.tree.sync_forest(roots, show_other, now) {
            self.invalidate_selection();
            if !show_other {
                self.selected_nodes.remove(&LibraryNode::OtherTracks);
            }
            self.remember_selection();
        }
    }

    #[cfg(test)]
    pub(super) fn other_count_failed(&self) -> bool {
        self.other_count.blocked == Some(CountBlock::Failed)
            || (self.filtered() && self.search_counts.blocked == Some(CountBlock::Failed))
    }

    #[cfg(test)]
    pub(super) fn other_count_retired(&self) -> bool {
        self.other_count.blocked == Some(CountBlock::Retired)
    }

    pub(super) fn other_count_label(&self, now: Instant) -> String {
        let total = self.other_count.total;
        if self.filtered() {
            let matched = if total == Some(0) {
                total
            } else {
                self.visible_matches_at(total, now)
                    .map(|result| result.other_matched)
            };
            super::super::components::search::filtered_count_label(matched, total)
        } else {
            total.map_or_else(|| "—".to_owned(), |total| total.to_string())
        }
    }

    pub(super) fn projection_query(&self) -> Query {
        if self.tree_active {
            Query::DirectoryPage {
                path: Default::default(),
                query: self.buffer.query.clone(),
                favorite: self.buffer.favorite,
                missing: self.buffer.missing,
                offset: 0,
                limit: 1,
            }
        } else {
            Query::LibraryRootPage {
                path: Default::default(),
                query: self.buffer.query.clone(),
                favorite: self.buffer.favorite,
                missing: self.buffer.missing,
                sort: self.buffer.sort,
                offset: 0,
                limit: 1,
            }
        }
    }

    pub(super) fn sync_projection(&mut self, revisions: QueryRevisions, now: Instant) -> bool {
        let query = self.projection_query();
        let impact = self.projection.impact(&query, revisions);
        if !self.projection.sync(&query, revisions) {
            return false;
        }
        if !impact.coordinates_changed {
            self.tree.invalidate_payloads_at(now);
        } else {
            self.invalidate_projection();
            if !impact.identity_changed {
                self.tree.refresh(now);
            } else {
                self.tree.invalidate();
            }
        }
        true
    }

    pub(super) fn refresh_deadline(&self) -> Option<Instant> {
        [
            self.tree.refresh_deadline(),
            self.counts.retention.deadline(),
            self.search_counts.retention.deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(super) fn expire_refresh(&mut self, now: Instant) -> bool {
        let mut changed = self.tree.expire_refresh(now);
        if self.counts.retention.expire(now) {
            changed |= !self.counts.retained.is_empty();
            self.counts.retained.clear();
        }
        if self.search_counts.retention.expire(now) {
            changed |= self.search_counts.result.take().is_some();
        }
        changed
    }

    pub(super) fn sync_root_counts(
        &mut self,
        roots: &[std::path::PathBuf],
        structure_revision: u64,
        now: Instant,
    ) {
        let revisions = QueryRevisions {
            structure: structure_revision,
            ..Default::default()
        };
        let stamp = Query::LibraryRootCounts { roots: Vec::new() }.stamp(revisions);
        if self.counts.roots == roots && self.counts.owner.stamp() == Some(stamp) {
            return;
        }
        let query = Query::LibraryRootCounts {
            roots: roots.to_vec(),
        };
        if self.counts.owner.sync(&query, revisions) {
            self.counts.aggregate = None;
            if self.counts.roots == roots {
                self.counts.retention.expire(now);
                if !self.counts.totals.is_empty() {
                    self.counts.retention.begin(now);
                    if self.counts.retention.visible(now) {
                        self.counts.retained = std::mem::take(&mut self.counts.totals);
                    } else {
                        self.counts.totals.clear();
                    }
                }
                if self.counts.retention.expired(now) {
                    self.counts.retained.clear();
                }
            } else {
                self.counts.totals.clear();
                self.counts.retained.clear();
                self.counts.retention.clear();
            }
            self.counts.pending = None;
            self.counts.failed.clear();
            self.counts.settled = false;
            self.counts.retired = false;
            self.counts.roots = roots.to_vec();
        }
    }

    pub(super) fn root_count_ticket(&mut self) -> rivu_protocol::query_tracking::QueryTicket {
        self.counts.owner.ticket()
    }

    pub(super) fn cancel_pending_reads(&mut self) {
        self.projection.cancel();
        self.tree.cancel_pending();
        if self.search_counts_pending() {
            self.search_counts.epoch.cancel();
        }
        if self.other_count.worker.is_some() {
            self.other_count.owner.cancel();
        }
        if self.counts.pending.is_some() {
            self.counts.owner.cancel();
            self.counts.pending = None;
            self.counts.settled = false;
        }
    }

    pub(super) fn retry_root_counts(&mut self) -> bool {
        let search_blocked = self.search_counts.blocked.take().is_some();
        let other_blocked = self.other_count.blocked.take().is_some();
        let roots_blocked = self.counts.retired || !self.counts.failed.is_empty();
        if roots_blocked {
            self.counts.failed.clear();
            self.counts.settled = false;
            self.counts.retired = false;
        }
        search_blocked || other_blocked || roots_blocked
    }

    pub(super) fn root_counts_settled(&self) -> bool {
        self.counts.settled
    }
    pub(super) fn begin_root_counts(
        &mut self,
        roots: &[std::path::PathBuf],
        structure_revision: u64,
        now: Instant,
    ) -> (u64, Option<usize>) {
        self.sync_root_counts(roots, structure_revision, now);
        let generation = self.counts.owner.generation();
        if self.counts.retired || self.counts.pending.is_some() {
            return (generation, None);
        }
        let offset = (0..roots.len())
            .step_by(rivu_protocol::model::MAX_QUERY_ROWS)
            .find(|offset| {
                !self.counts.failed.contains(offset)
                    && roots
                        [*offset..(*offset + rivu_protocol::model::MAX_QUERY_ROWS).min(roots.len())]
                        .iter()
                        .any(|root| !self.counts.totals.contains_key(root))
            });
        self.counts.pending = offset;
        self.counts.settled = offset.is_none();
        (generation, offset)
    }

    pub(super) fn counts_current(
        &self,
        generation: u64,
        roots: &[std::path::PathBuf],
        structure_revision: u64,
    ) -> bool {
        let query = Query::LibraryRootCounts { roots: Vec::new() };
        self.counts.roots == roots
            && self.counts.owner.generation() == generation
            && self.counts.owner.stamp()
                == Some(query.stamp(QueryRevisions {
                    structure: structure_revision,
                    ..Default::default()
                }))
    }

    pub(super) fn accept_root_counts(
        &mut self,
        generation: u64,
        offset: usize,
        counts: Vec<rivu_protocol::model::LibraryRootCount>,
    ) {
        if self.counts.owner.generation() == generation && self.counts.pending == Some(offset) {
            self.counts.pending = None;
            let totals = &mut self.counts.totals;
            totals.extend(counts.into_iter().map(|count| (count.path, count.total)));
            if self.counts.aggregate.is_none() {
                // Validated roots are disjoint. Publish a total only when every root is known.
                self.counts.aggregate = self
                    .counts
                    .roots
                    .iter()
                    .try_fold(0, |total, root| totals.get(root).map(|count| total + count));
            }
            if self.counts.aggregate.is_some() {
                self.counts.retained.clear();
                self.counts.retention.clear();
            }
        }
    }

    pub(super) fn fail_root_counts(&mut self, generation: u64, offset: usize) {
        if self.counts.owner.generation() == generation && self.counts.pending == Some(offset) {
            self.counts.pending = None;
            self.counts.failed.insert(offset);
        }
    }

    pub(super) fn retire_root_counts(&mut self, generation: u64) {
        if self.counts.owner.generation() == generation {
            self.counts.owner.cancel();
            self.counts.pending = None;
            self.counts.retired = true;
        }
    }

    #[cfg(test)]
    pub(super) fn root_counts_retired(&self) -> bool {
        self.counts.retired
            || (self.filtered() && self.search_counts.blocked == Some(CountBlock::Retired))
    }

    pub(super) fn root_count(&self, path: &std::path::Path) -> Option<usize> {
        self.counts.totals.get(path).copied()
    }

    fn root_count_display_at(&self, path: &std::path::Path, now: Instant) -> Option<usize> {
        self.root_count(path).or_else(|| {
            self.counts
                .retention
                .visible(now)
                .then(|| self.counts.retained.get(path).copied())
                .flatten()
        })
    }

    pub(super) fn root_count_label(&self, path: &std::path::Path, now: Instant) -> String {
        if self.filtered() {
            let total = self.root_count(path);
            super::super::components::search::filtered_count_label(
                if total == Some(0) {
                    total
                } else {
                    self.visible_matches_at(total, now)
                        .and_then(|result| result.roots.get(path).copied())
                },
                total,
            )
        } else {
            self.root_count_display_at(path, now)
                .map_or_else(|| "—".to_owned(), |total| total.to_string())
        }
    }

    #[cfg(test)]
    pub(super) fn root_count_failed(&self, path: &std::path::Path) -> bool {
        (self.filtered() && self.search_counts.blocked == Some(CountBlock::Failed))
            || self.counts.failed.iter().any(|&offset| {
                self.counts.roots[offset
                    ..(offset + rivu_protocol::model::MAX_QUERY_ROWS).min(self.counts.roots.len())]
                    .iter()
                    .any(|root| root == path)
            })
    }

    pub(super) fn buffer(&self) -> &LibraryViewBuffer {
        &self.buffer
    }

    pub(super) fn tree(&self) -> &DirectoryTree {
        &self.tree
    }

    pub(super) fn manual_navigation_index(&self) -> Option<usize> {
        self.range_selection
            .target
            .or_else(|| self.tree.selected_index())
    }

    pub(in crate::gui) fn take_ready_manual_navigation(
        &mut self,
    ) -> Option<(ManualIntentId, usize)> {
        let id = self.navigation_intent?;
        let index = self.tree.ready_selection()?;
        self.navigation_intent = None;
        Some((id, index))
    }

    pub(super) fn refresh_tree(&mut self, page_size: usize) {
        if self.tree.configure_page_size(page_size) {
            self.projection.cancel();
            self.invalidate_projection();
        }
    }

    pub(super) fn prepare_directory(
        &mut self,
        branch: TreeBranch,
        offset: usize,
        page_size: usize,
        generation: u64,
    ) -> usize {
        if self.tree.configure_page_size(page_size) {
            self.projection.cancel();
            self.invalidate_projection();
        }
        let offset = offset / page_size * page_size;
        self.tree.begin(branch, offset, generation);
        offset
    }

    #[cfg(test)]
    fn directory_request_pending(
        &self,
        branch: &TreeBranch,
        generation: u64,
        query: Option<&str>,
        favorite: Option<bool>,
        tree_active: bool,
        missing: Option<bool>,
    ) -> bool {
        query == self.buffer.query.as_deref()
            && favorite == self.favorites_only.then_some(true)
            && tree_active == self.tree_active
            && missing == self.buffer.missing
            && self.tree.request_pending(branch, generation)
    }

    pub(super) fn accept_directory(
        &mut self,
        branch: &TreeBranch,
        generation: u64,
        page: Page<DirectoryRow>,
        now: Instant,
    ) {
        let projection = self.tree.projection_revision();
        self.tree.accept(branch, generation, page, now);
        if self.tree.projection_revision() != projection {
            self.invalidate_selection();
        }
        self.remember_selection();
    }

    pub(super) fn fail_directory(&mut self, branch: &TreeBranch, generation: u64) {
        self.tree.fail(branch, generation);
    }

    pub(super) fn retire_directory(&mut self, branch: &TreeBranch, generation: u64) {
        self.tree.retire_request(branch, generation);
    }

    pub(super) fn cancel_directory(&mut self, branch: &TreeBranch, generation: u64) {
        self.tree.cancel_request(branch, generation);
    }

    pub(super) fn retry_directory(&mut self, branch: &TreeBranch) {
        self.tree.retry(branch);
    }

    pub(super) fn expand_directory(&mut self, branch: &TreeBranch, expanded: bool) -> bool {
        self.invalidate_selection();
        self.cancel_navigation();
        if expanded {
            self.tree.expand(branch);
            matches!(
                self.tree.status(branch),
                super::BranchStatus::Unloaded | super::BranchStatus::Error
            )
        } else {
            self.tree.collapse(branch);
            false
        }
    }

    pub(super) fn reveal_playing(
        &mut self,
        root_index: Option<usize>,
        roots: &[std::path::PathBuf],
        locations: &[rivu_protocol::model::LibraryLocation],
    ) -> Option<(TreeBranch, usize)> {
        self.invalidate_selection();
        let other_tracks = !self.other_tracks_empty();
        self.tree
            .reveal_playing(root_index, roots, other_tracks, locations)
    }

    pub(super) fn clear_locate_filters(&mut self) {
        if self.buffer.query.is_some()
            || self.buffer.favorite.is_some()
            || self.buffer.missing.is_some()
        {
            self.projection.cancel();
            self.reset_search_counts();
        }
        self.favorites_only = false;
        self.missing_only = false;
        self.buffer.query = None;
        self.buffer.favorite = None;
        self.buffer.missing = None;
        self.invalidate_projection();
        self.tree.invalidate();
    }

    pub(super) fn demand_directories(&mut self, range: Range<usize>) -> Vec<(TreeBranch, usize)> {
        self.tree.requests_for_range(range)
    }

    pub(super) fn navigate_tree_row(&mut self, index: usize) -> Option<LibraryNode> {
        let Some(super::tree::TreeItem::Entry(visible)) = self.tree.item(index) else {
            self.range_selection.target = Some(index);
            self.tree.defer_selection(index);
            return None;
        };
        self.cancel_navigation();
        self.range_selection.target = Some(index);
        Some(match visible.row {
            DirectoryRow::OtherTracks => LibraryNode::OtherTracks,
            DirectoryRow::Directory { path } => LibraryNode::Directory(std::sync::Arc::from(path)),
            DirectoryRow::Track(track) => LibraryNode::Track(track.id),
        })
    }

    pub(super) fn selected(&self) -> &HashSet<i64> {
        &self.selected
    }
    pub(super) fn selected_nodes(&self) -> &HashSet<LibraryNode> {
        &self.selected_nodes
    }
    pub(super) fn drag_nodes(&self, source: &LibraryNode) -> Vec<LibraryNode> {
        let selected = match source {
            LibraryNode::Track(id) => self.selected.contains(id),
            LibraryNode::Directory(_) | LibraryNode::OtherTracks => {
                self.selected_nodes.contains(source)
            }
        };
        if !selected {
            return vec![source.clone()];
        }
        self.selected_nodes
            .iter()
            .cloned()
            .chain(self.selected.iter().copied().map(LibraryNode::Track))
            .collect()
    }

    pub(super) fn drag_track_ids(&self, nodes: &[LibraryNode]) -> Vec<i64> {
        let mut ids = nodes
            .iter()
            .filter_map(|node| match node {
                LibraryNode::Track(id) => Some(*id),
                LibraryNode::Directory(_) | LibraryNode::OtherTracks => None,
            })
            .collect::<Vec<_>>();
        if ids.len() > 1 {
            let indices = self.tree.first_indices();
            ids.sort_by_cached_key(|id| {
                (
                    indices
                        .get(&LibraryNode::Track(*id))
                        .copied()
                        .unwrap_or(usize::MAX),
                    *id,
                )
            });
        }
        ids.dedup();
        ids
    }

    pub(super) fn tree_active(&self) -> bool {
        self.tree_active
    }
    pub(super) fn favorites_only(&self) -> bool {
        self.favorites_only
    }
    pub(super) fn missing_only(&self) -> bool {
        self.missing_only
    }
    pub(super) fn force_scan(&self) -> bool {
        self.force_scan
    }
    pub(super) fn cancel_navigation(&mut self) {
        self.locate.invalidate();
        self.tree.cancel_navigation();
        self.navigation_intent = None;
        self.range_selection.target = None;
    }

    pub(super) fn invalidate_selection(&mut self) {
        self.range_selection.cancel(true);
    }

    pub(super) fn invalidate_projection(&mut self) {
        self.invalidate_selection();
        self.cancel_navigation();
    }

    pub(super) fn clear_selection(&mut self) {
        self.invalidate_projection();
        self.selected.clear();
        self.selected_nodes.clear();
        self.remember_selection();
    }

    pub(super) fn select_node(&mut self, node: &LibraryNode, multi: bool) {
        self.cancel_navigation();
        if !multi {
            self.selected.clear();
            self.selected_nodes.clear();
        }
        match node {
            LibraryNode::Track(id) => {
                if multi && !self.selected.insert(*id) {
                    self.selected.remove(id);
                } else if !multi {
                    self.selected.insert(*id);
                }
            }
            LibraryNode::Directory(_) | LibraryNode::OtherTracks => {
                if multi && !self.selected_nodes.insert(node.clone()) {
                    self.selected_nodes.remove(node);
                } else if !multi {
                    self.selected_nodes.insert(node.clone());
                }
            }
        }
        self.remember_selection();
    }

    pub(super) fn remember_selection(&mut self) {
        self.tree
            .remember_selection(&self.selected_nodes, &self.selected);
        if self.selected.capacity() > 64.max(self.selected.len().saturating_mul(4)) {
            self.selected
                .shrink_to(self.selected.len().saturating_mul(2));
        }
        if self.selected_nodes.capacity() > 64.max(self.selected_nodes.len().saturating_mul(4)) {
            self.selected_nodes
                .shrink_to(self.selected_nodes.len().saturating_mul(2));
        }
    }

    pub(super) fn roots_changed(&mut self) {
        self.invalidate_projection();
        self.projection.cancel();
        self.reset_search_counts();
        self.tree.clear();
        self.counts.invalidate();
        self.other_count.owner.cancel();
        self.other_count.total = None;
        self.other_count.blocked = None;
        self.selected_nodes = HashSet::new();
    }

    pub(super) fn toggle_view(&mut self) {
        self.projection.cancel();
        self.invalidate_projection();
        self.tree_active = !self.tree_active;
        self.tree.set_grouped(!self.tree_active);
    }

    pub(super) fn toggle_favorites(&mut self) {
        self.projection.cancel();
        self.reset_search_counts();
        self.favorites_only = !self.favorites_only;
        self.invalidate_projection();
        self.tree.invalidate();
        self.buffer.favorite = self.favorites_only.then_some(true);
    }

    pub(super) fn toggle_missing(&mut self) {
        self.missing_only = !self.missing_only;
    }

    pub(super) fn toggle_force_scan(&mut self) {
        self.force_scan = !self.force_scan;
    }

    pub(super) fn refresh_filter(&mut self, now: Instant) {
        let changed = self.buffer.missing != self.missing_only.then_some(true);
        self.projection.cancel();
        self.invalidate_projection();
        self.buffer.missing = self.missing_only.then_some(true);
        if changed {
            self.reset_search_counts();
            self.tree.invalidate();
        } else {
            self.tree.refresh(now);
        }
        self.scroll_filter_to_top();
    }

    pub(super) fn refresh_search(&mut self, query: String) {
        self.clear_selection();
        self.prepare_query(query);
        self.scroll_filter_to_top();
    }

    pub(super) fn scroll_filter_to_top(&self) {
        self.tree.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    pub(super) fn prepare_query(&mut self, query: String) {
        self.invalidate_projection();
        let query = (!query.is_empty()).then_some(query);
        if self.buffer.query != query
            || self.buffer.favorite != self.favorites_only.then_some(true)
            || self.buffer.missing != self.missing_only.then_some(true)
        {
            self.projection.cancel();
            self.reset_search_counts();
            self.tree.invalidate();
        }
        self.buffer.query = query;
        self.buffer.favorite = self.favorites_only.then_some(true);
        self.buffer.missing = self.missing_only.then_some(true);
    }
}

#[cfg(test)]
mod tests;
