use super::{Library, LibraryBrowser, LibraryEvent};
use crate::gui::library::{
    LibraryNode,
    tree::{TreeBranch, TreeRangeSpan},
};
use gpui::Context;
use rivu_protocol::query_tracking::QueryTracker;
use rivu_protocol::{
    model::{DirectoryRow, LibrarySort, Query, QueryStamp},
    response::{QueryError, QueryResponse, QueryRevisions, ViewResponse},
};
use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
    sync::Arc,
};

use crate::gui::coordination::manual_actions::ManualIntentId;

#[derive(Debug)]
enum SelectionError {
    Message(&'static str),
    Detail(String),
    Obsolete,
}

impl From<String> for SelectionError {
    fn from(detail: String) -> Self {
        Self::Detail(detail)
    }
}

impl SelectionError {
    fn localize(self, i18n: &rivu_presentation::i18n::Localizer) -> String {
        match self {
            Self::Message(id) => i18n.text(id).to_owned(),
            Self::Detail(detail) => detail,
            Self::Obsolete => unreachable!("obsolete selections have no user-facing error"),
        }
    }
}

#[derive(Clone)]
pub(in crate::gui) struct LibraryRowRequest {
    pub(in crate::gui) node: LibraryNode,
    pub(in crate::gui) index: usize,
    pub(in crate::gui) shift: bool,
    pub(in crate::gui) multi: bool,
    pub(in crate::gui) scroll: bool,
    pub(in crate::gui) scope: Scope,
}

pub(in crate::gui) struct LibraryCommit {
    scope: Scope,
    endpoint: LibraryNode,
    index: usize,
    selected: Option<HashMap<LibraryNode, (TreeBranch, usize)>>,
    multi: bool,
    scroll: bool,
}

// Query payloads never enter the viewport LRU or survive the current batch.
const MAX_RANGE_BATCH: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Projection {
    Flat {
        query: Option<String>,
        favorite: Option<bool>,
        missing: Option<bool>,
        sort: LibrarySort,
        revision: u64,
        total: usize,
    },
    Tree {
        query: Option<String>,
        favorite: Option<bool>,
        missing: Option<bool>,
        sort: LibrarySort,
        revision: u64,
        total: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::gui) struct Scope {
    stamp: QueryStamp,
    projection: Projection,
}

impl Scope {
    fn capture(browser: &LibraryBrowser, revisions: QueryRevisions) -> Self {
        let view = browser.buffer();
        Self {
            stamp: browser.projection_query().stamp(revisions),
            projection: if browser.tree_active() {
                Projection::Tree {
                    query: view.query.clone(),
                    favorite: browser.favorites_only().then_some(true),
                    missing: view.missing,
                    sort: view.sort,
                    revision: browser.tree().projection_revision(),
                    total: browser.tree().row_count(),
                }
            } else {
                Projection::Flat {
                    query: view.query.clone(),
                    favorite: view.favorite,
                    missing: view.missing,
                    sort: view.sort,
                    revision: browser.tree().projection_revision(),
                    total: browser.tree().row_count(),
                }
            },
        }
    }

    fn matches(&self, browser: &LibraryBrowser, revisions: QueryRevisions) -> bool {
        *self == Self::capture(browser, revisions)
    }

    fn same_coordinates(&self, other: &Self) -> bool {
        // Range jobs still require the full stamp; anchors only require the
        // shared coordinate contract plus this owner's tree projection.
        !self.stamp.impact(other.stamp).coordinates_changed && self.projection == other.projection
    }

    fn total(&self) -> usize {
        match self.projection {
            Projection::Flat { total, .. } | Projection::Tree { total, .. } => total,
        }
    }
}

#[derive(Clone)]
struct Anchor {
    index: usize,
    scope: Scope,
}

#[derive(Clone, Debug)]
enum Source {
    Flat(TreeBranch),
    Tree(TreeBranch),
}

#[derive(Clone, Debug)]
struct Slice {
    source: Source,
    offset: usize,
    len: usize,
    total: usize,
    // A retained expanded ancestor must still occupy its frozen parent position.
    check: Option<TreeBranch>,
}

impl Slice {
    fn tree(span: TreeRangeSpan, check: Option<TreeBranch>) -> Self {
        Self {
            source: Source::Tree(span.branch),
            offset: span.offset,
            len: span.len,
            total: span.total,
            check,
        }
    }
}

struct RangeJob {
    token: u64,
    scope: Scope,
    slices: VecDeque<Slice>,
    selected: HashMap<LibraryNode, (TreeBranch, usize)>,
    endpoint: LibraryNode,
    endpoint_index: usize,
    additive: bool,
    batch_size: usize,
}

impl RangeJob {
    fn next(&self) -> Option<Slice> {
        let mut slice = self.slices.front()?.clone();
        slice.len = slice
            .len
            .min(self.batch_size - slice.offset % self.batch_size);
        Some(slice)
    }

    fn advance(&mut self, count: usize) {
        let slice = self
            .slices
            .front_mut()
            .expect("a consumed range slice exists");
        slice.offset += count;
        slice.len -= count;
        if slice.len == 0 {
            self.slices.pop_front();
        }
    }

    fn add_row(
        &mut self,
        slice: &Slice,
        index: usize,
        row: &DirectoryRow,
    ) -> Result<(), SelectionError> {
        if let Some(expected) = &slice.check {
            if !matches!(row, DirectoryRow::Directory { path } if !expected.is_other_tracks() && path == expected.path())
                && !(matches!(row, DirectoryRow::OtherTracks) && expected.is_other_tracks())
            {
                return Err(SelectionError::Message("gl-library-tree-changed"));
            }
        } else {
            self.add_node(
                slice,
                index,
                match row {
                    DirectoryRow::OtherTracks => LibraryNode::OtherTracks,
                    DirectoryRow::Directory { path } => {
                        LibraryNode::Directory(Arc::from(path.as_path()))
                    }
                    DirectoryRow::Track(track) => LibraryNode::Track(track.id),
                },
            );
        }
        Ok(())
    }

    fn add_node(&mut self, slice: &Slice, index: usize, node: LibraryNode) {
        let (Source::Flat(branch) | Source::Tree(branch)) = &slice.source;
        self.selected
            .entry(node)
            .or_insert_with(|| (branch.clone(), slice.offset + index));
    }

    fn accept(&mut self, slice: &Slice, response: QueryResponse) -> Result<(), SelectionError> {
        let result = match response.result {
            Err(QueryError::RevisionChanged | QueryError::Cancelled) => {
                return Err(SelectionError::Obsolete);
            }
            Err(error) => return Err(SelectionError::Detail(error.to_string())),
            Ok(result) => result,
        };
        let stamp = match &slice.source {
            Source::Tree(branch) | Source::Flat(branch) if branch.is_forest() => {
                let expected = self.scope.stamp.revisions();
                if expected.library != response.revisions.library
                    || expected.structure != response.revisions.structure
                    || expected.bitrate != response.revisions.bitrate
                {
                    return Err(SelectionError::Obsolete);
                }
                self.scope.stamp
            }
            _ => self.query(slice).stamp(response.revisions),
        };
        if stamp != self.scope.stamp {
            return Err(SelectionError::Obsolete);
        }
        match (&slice.source, result) {
            (Source::Flat(_), ViewResponse::LibraryPage(page))
            | (Source::Tree(_), ViewResponse::LibraryPage(page)) => {
                Self::validate_page(slice, page.total, page.rows.len())?;
                for (index, row) in page.rows.into_iter().enumerate() {
                    self.add_node(slice, index, LibraryNode::Track(row.id));
                }
            }
            (Source::Tree(_), ViewResponse::DirectoryPage(page)) => {
                Self::validate_page(slice, page.total, page.rows.len())?;
                for (index, row) in page.rows.iter().enumerate() {
                    self.add_row(slice, index, row)?;
                }
            }
            _ => return Err(SelectionError::Message("gl-library-range-response")),
        }
        self.advance(slice.len);
        Ok(())
    }

    fn validate_page(slice: &Slice, total: usize, count: usize) -> Result<(), SelectionError> {
        if total != slice.total || count != slice.len {
            Err(SelectionError::Message("gl-library-rows-changed"))
        } else {
            Ok(())
        }
    }

    fn query(&self, slice: &Slice) -> Query {
        match &slice.source {
            Source::Tree(branch) | Source::Flat(branch) if branch.is_other_tracks() => {
                let (query, favorite, missing, sort) = match &self.scope.projection {
                    Projection::Flat {
                        query,
                        favorite,
                        missing,
                        sort,
                        ..
                    } => (query, favorite, missing, *sort),
                    Projection::Tree {
                        query,
                        favorite,
                        missing,
                        sort,
                        ..
                    } => (query, favorite, missing, *sort),
                };
                Query::OtherTracksPage {
                    query: query.clone(),
                    favorite: *favorite,
                    missing: *missing,
                    sort,
                    offset: slice.offset,
                    limit: slice.len,
                }
            }
            Source::Tree(branch) => {
                let Projection::Tree {
                    query,
                    favorite,
                    missing,
                    ..
                } = &self.scope.projection
                else {
                    unreachable!("tree ranges have a tree projection")
                };
                Query::DirectoryPage {
                    path: branch.path().to_path_buf(),
                    query: query.clone(),
                    favorite: *favorite,
                    missing: *missing,
                    offset: slice.offset,
                    limit: slice.len,
                }
            }
            Source::Flat(branch) => {
                let Projection::Flat {
                    query,
                    favorite,
                    missing,
                    sort,
                    ..
                } = &self.scope.projection
                else {
                    unreachable!("flat ranges have a flat projection")
                };
                Query::LibraryRootPage {
                    path: branch.path().to_path_buf(),
                    query: query.clone(),
                    favorite: *favorite,
                    missing: *missing,
                    sort: *sort,
                    offset: slice.offset,
                    limit: slice.len,
                }
            }
        }
    }
}

#[derive(Default)]
pub(super) struct LibrarySelection {
    anchor: Option<Anchor>,
    projection: QueryTracker,
    pending: Option<RangeJob>,
    // Cancellation keeps this slot occupied until the outstanding query returns.
    active: Option<u64>,
    intent: Option<ManualIntentId>,
    pub(super) target: Option<usize>,
}

impl LibrarySelection {
    pub(super) fn cancel(&mut self, clear_anchor: bool) {
        self.projection.cancel();
        self.intent = None;
        self.pending = None;
        self.target = None;
        if clear_anchor {
            self.anchor = None;
        }
    }

    fn interval(&self, scope: &Scope, endpoint: usize) -> Range<usize> {
        let anchor = self
            .anchor
            .as_ref()
            .filter(|anchor| anchor.scope.same_coordinates(scope))
            .map(|anchor| anchor.index)
            .unwrap_or(endpoint);
        anchor.min(endpoint)..anchor.max(endpoint) + 1
    }

    fn accepts_completion(&self, token: u64) -> bool {
        self.projection.generation() == token
            && self.pending.as_ref().is_some_and(|job| job.token == token)
    }
}

/// Range state stays behind the browser owner; the window only dispatches work.
enum RangeStep {
    Idle,
    Selected(LibraryCommit),
    Query { token: u64, slice: Slice },
}

impl LibraryBrowser {
    fn admits_row(&self, scope: &Scope, index: usize, revisions: QueryRevisions) -> bool {
        scope.matches(self, revisions) && index < scope.total()
    }

    fn publish_selection(&mut self, commit: LibraryCommit) -> LibraryNode {
        self.range_selection.target = None;
        self.range_selection.intent = None;
        if let Some(selected) = commit.selected {
            super::model::merge_selection(
                &mut self.selected,
                &mut self.selected_nodes,
                selected.keys().cloned(),
                commit.multi,
            );
            self.tree.remember_range(selected);
            self.remember_selection();
            if !self
                .range_selection
                .anchor
                .as_ref()
                .is_some_and(|anchor| anchor.scope.same_coordinates(&commit.scope))
            {
                self.range_selection.anchor = Some(Anchor {
                    index: commit.index,
                    scope: commit.scope,
                });
            }
        } else {
            self.select_node(&commit.endpoint, commit.multi);
            self.range_selection.anchor = Some(Anchor {
                index: commit.index,
                scope: commit.scope,
            });
        }
        self.pin_selection(&commit.endpoint, commit.index);
        if commit.scroll {
            self.tree
                .scroll
                .scroll_to_item(commit.index, gpui::ScrollStrategy::Nearest);
        }
        commit.endpoint
    }

    pub(in crate::gui) fn cancel_manual_selection(&mut self) {
        self.range_selection.cancel(false);
        self.cancel_navigation();
    }

    pub(in crate::gui) fn defer_manual_navigation(&mut self, id: ManualIntentId) {
        self.navigation_intent = Some(id);
    }

    pub(in crate::gui) fn range_pending(&self) -> bool {
        self.range_selection.pending.is_some()
    }

    fn start_range_selection(
        &mut self,
        node: &LibraryNode,
        index: usize,
        multi: bool,
        revisions: QueryRevisions,
        page_size: usize,
    ) -> Result<bool, SelectionError> {
        let scope = Scope::capture(self, revisions);
        if index >= scope.total() {
            return Ok(false);
        }
        self.cancel_navigation();
        let range = self.range_selection.interval(&scope, index);
        self.range_selection.cancel(false);
        let query = self.projection_query();
        self.range_selection.target = Some(index);
        self.range_selection.projection.sync(&query, revisions);
        let spans = self
            .tree
            .range_spans(range.clone())
            .ok_or(SelectionError::Message("gl-library-folders-loading"))?;
        let mut slices: VecDeque<_> = self
            .tree
            .range_checks(range)
            .ok_or(SelectionError::Message("gl-library-folders-loading"))?
            .into_iter()
            .map(|(span, child)| Slice::tree(span, Some(child)))
            .chain(spans.into_iter().map(|span| Slice::tree(span, None)))
            .collect();
        if !self.tree_active() {
            for slice in &mut slices {
                if let Source::Tree(branch) = &slice.source
                    && !branch.is_forest()
                {
                    slice.source = Source::Flat(branch.clone());
                }
            }
        }
        self.range_selection.pending = Some(RangeJob {
            token: self.range_selection.projection.generation(),
            scope,
            slices,
            selected: HashMap::new(),
            endpoint: node.clone(),
            endpoint_index: index,
            additive: multi,
            batch_size: page_size.clamp(1, MAX_RANGE_BATCH),
        });
        Ok(true)
    }

    fn pin_selection(&mut self, endpoint: &LibraryNode, index: usize) {
        if self.selected_nodes.contains(endpoint)
            || matches!(endpoint, LibraryNode::Track(id) if self.selected.contains(id))
        {
            self.tree.focus_selection(endpoint, index);
        }
    }

    fn advance_range(
        &mut self,
        revisions: QueryRevisions,
        roots: &[std::path::PathBuf],
    ) -> Result<RangeStep, SelectionError> {
        if self.range_selection.active.is_some() {
            return Ok(RangeStep::Idle);
        }
        while let Some(mut job) = self.range_selection.pending.take() {
            if !job.scope.matches(self, revisions) {
                self.range_selection.cancel(true);
                return Ok(RangeStep::Idle);
            }
            let Some(slice) = job.next() else {
                return Ok(RangeStep::Selected(LibraryCommit {
                    scope: job.scope,
                    endpoint: job.endpoint,
                    index: job.endpoint_index,
                    selected: Some(job.selected),
                    multi: job.additive,
                    scroll: true,
                }));
            };
            let cached = match &slice.source {
                Source::Tree(branch) | Source::Flat(branch) => {
                    branch.is_forest()
                        || self
                            .tree
                            .cached_rows(branch, slice.offset..slice.offset + slice.len)
                            .is_some()
                }
            };
            if cached {
                let result = match &slice.source {
                    Source::Tree(branch) if branch.is_forest() => {
                        if self.tree.root_total() != Some(slice.total)
                            || (slice.total != roots.len() && slice.total != roots.len() + 1)
                            || slice.offset + slice.len > slice.total
                        {
                            Err(SelectionError::Message("gl-library-roots-changed"))
                        } else if let Some(rows) = self
                            .tree
                            .cached_rows(branch, slice.offset..slice.offset + slice.len)
                        {
                            rows.iter()
                                .enumerate()
                                .try_for_each(|(index, row)| job.add_row(&slice, index, row))
                        } else {
                            super::tree::forest_page(
                                roots,
                                slice.total > roots.len(),
                                slice.offset,
                                slice.len,
                            )
                            .rows
                            .iter()
                            .enumerate()
                            .try_for_each(|(index, row)| job.add_row(&slice, index, row))
                        }
                    }
                    Source::Tree(branch) | Source::Flat(branch) => self
                        .tree
                        .cached_rows(branch, slice.offset..slice.offset + slice.len)
                        .expect("cached range rows")
                        .iter()
                        .enumerate()
                        .try_for_each(|(index, row)| job.add_row(&slice, index, row)),
                };
                if let Err(error) = result {
                    self.range_selection.cancel(true);
                    return Err(error);
                }
                job.advance(slice.len);
                self.range_selection.pending = Some(job);
                continue;
            }
            let token = job.token;
            self.range_selection.active = Some(token);
            self.range_selection.pending = Some(job);
            return Ok(RangeStep::Query { token, slice });
        }
        Ok(RangeStep::Idle)
    }

    fn range_query(&self, token: u64, slice: &Slice) -> Query {
        // Dispatch follows advance_range synchronously; the owner retains the
        // frozen scope rather than carrying the full Query in RangeStep.
        self.range_selection
            .pending
            .as_ref()
            .filter(|job| job.token == token)
            .expect("dispatching the current pending range")
            .query(slice)
    }

    fn complete_range(
        &mut self,
        token: u64,
        slice: &Slice,
        response: QueryResponse,
        revisions: QueryRevisions,
    ) -> Result<(), SelectionError> {
        if self.range_selection.active == Some(token) {
            self.range_selection.active = None;
        }
        self.publish_range(token, slice, response, revisions)
    }

    fn publish_range(
        &mut self,
        token: u64,
        slice: &Slice,
        response: QueryResponse,
        revisions: QueryRevisions,
    ) -> Result<(), SelectionError> {
        if !self.range_selection.accepts_completion(token) {
            return Ok(());
        }
        let mut job = self
            .range_selection
            .pending
            .take()
            .expect("current pending range");
        if !self
            .range_selection
            .projection
            .accepts(&self.projection_query(), token, revisions)
            || !job.scope.matches(self, revisions)
        {
            self.range_selection.cancel(true);
            return Ok(());
        }
        if let Err(error) = job.accept(slice, response) {
            self.range_selection.cancel(true);
            return Err(error);
        }
        self.range_selection.pending = Some(job);
        Ok(())
    }
}

impl Library {
    pub(in crate::gui) fn library_range_pending(&self) -> bool {
        self.library.range_pending()
    }

    pub(super) fn library_row_scope(&self) -> Scope {
        Scope::capture(&self.library, self.state.query_revisions(None))
    }

    pub(super) fn library_row_current(
        &self,
        scope: &Scope,
        index: usize,
        node: &LibraryNode,
    ) -> bool {
        scope.matches(&self.library, self.state.query_revisions(None))
            && self.library.tree().row_matches(index, node)
    }

    pub(in crate::gui) fn select_library_row(
        &mut self,
        node: LibraryNode,
        index: usize,
        shift: bool,
        multi: bool,
        scope: Scope,
        cx: &mut Context<Self>,
    ) {
        cx.emit(LibraryEvent::Select(LibraryRowRequest {
            node,
            index,
            shift,
            multi,
            scroll: false,
            scope,
        }));
    }

    pub(in crate::gui) fn prepare_library_row(
        &mut self,
        id: ManualIntentId,
        request: LibraryRowRequest,
        cx: &mut Context<Self>,
    ) {
        self.selection_intent = Some(id);
        let LibraryRowRequest {
            node,
            index,
            shift,
            multi,
            scroll,
            scope,
        } = request;
        let revisions = self.state.query_revisions(None);
        if !self.library.admits_row(&scope, index, revisions) {
            self.fail_selection(id, cx);
            return;
        }
        if !shift {
            self.library.range_selection.target = Some(index);
            let commit = LibraryCommit {
                scope,
                endpoint: node,
                index,
                selected: None,
                multi,
                scroll,
            };
            self.ready_selection(id, commit, cx);
            return;
        }
        let page_size = self.view_page_size();
        match self
            .library
            .start_range_selection(&node, index, multi, revisions, page_size)
        {
            Ok(true) => {
                self.library.range_selection.intent = Some(id);
                self.pump_library_range(cx);
            }
            Ok(false) => self.fail_selection(id, cx),
            Err(error) => {
                self.fail_selection(id, cx);
                if !matches!(error, SelectionError::Obsolete) {
                    self.report_error(error.localize(&self.i18n), cx);
                }
            }
        }
        cx.notify();
    }

    pub(in crate::gui) fn library_commit_valid(&self, commit: &LibraryCommit) -> bool {
        self.library.admits_row(
            &commit.scope,
            commit.index,
            self.state.query_revisions(None),
        )
    }

    pub(in crate::gui) fn commit_library_selection(
        &mut self,
        commit: LibraryCommit,
        cx: &mut Context<Self>,
    ) {
        self.selection_intent = None;
        let endpoint = self.library.publish_selection(commit);
        if self.demanded() {
            cx.emit(LibraryEvent::Focus);
        }
        self.finish_library_selection(&endpoint, cx);
    }

    fn finish_library_selection(&mut self, endpoint: &LibraryNode, cx: &mut Context<Self>) {
        let focus = match endpoint {
            LibraryNode::Track(id) if self.library.selected().contains(id) => Some(*id),
            _ => self.library.selected().iter().copied().min(),
        };
        cx.emit(LibraryEvent::SelectionChanged(focus));
        self.library.remember_selection();
        cx.notify();
    }

    fn pump_library_range(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.library.range_selection.intent else {
            return;
        };
        if !self.manual_intent_current(id) {
            return;
        }
        self.pump_library_range_unchecked(id, cx);
    }

    fn pump_library_range_unchecked(&mut self, id: ManualIntentId, cx: &mut Context<Self>) {
        let revisions = self.state.query_revisions(None);
        match self
            .library
            .advance_range(revisions, &self.state.system.config.library_roots)
        {
            Err(error) => {
                self.fail_selection(id, cx);
                if !matches!(error, SelectionError::Obsolete) {
                    self.report_error(error.localize(&self.i18n), cx);
                }
                cx.notify();
            }
            Ok(RangeStep::Idle) => {}
            Ok(RangeStep::Selected(commit)) => self.ready_selection(id, commit, cx),
            Ok(RangeStep::Query { token, slice }) => {
                let query = self.library.range_query(token, &slice);
                let ticket = self.library.range_selection.projection.ticket();
                let handle = self.context.handle().clone();
                cx.spawn(async move |this, cx| {
                    let (response, timed_out) = crate::gui::query::run(
                        handle,
                        cx,
                        move |handle| async move { handle.query_if_current(query, ticket).await },
                        |response, cx| {
                            let _ = this.update(cx, |this, cx| {
                                this.refresh(cx);
                                let revisions = this.state.query_revisions(None);
                                if let Err(error) = this
                                    .library
                                    .publish_range(token, &slice, response, revisions)
                                {
                                    this.fail_selection(id, cx);
                                    if !matches!(error, SelectionError::Obsolete) {
                                        this.report_error(error.localize(&this.i18n), cx);
                                    }
                                }
                                cx.notify();
                            });
                        },
                    )
                    .await;
                    let _ = this.update(cx, |this, cx| {
                        this.refresh(cx);
                        let revisions = this.state.query_revisions(None);
                        if timed_out {
                            if this.library.range_selection.active == Some(token) {
                                this.library.range_selection.active = None;
                            }
                        } else if let Err(error) = this
                            .library
                            .complete_range(token, &slice, response, revisions)
                        {
                            this.fail_selection(id, cx);
                            if !matches!(error, SelectionError::Obsolete) {
                                this.report_error(error.localize(&this.i18n), cx);
                            }
                        }
                        // A cancelled batch cannot apply or overlap its successor.
                        this.pump_library_range(cx);
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }
}

#[cfg(test)]
mod tests;
