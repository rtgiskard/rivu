//! Duplicates owns review state, query gates, commands and dialog rendering.
//! Core retains relocation workers and task IDs; dismissal never joins a worker.

use super::feature::FeatureContext;
use crate::projection::GuiSnapshot;
use gpui::{prelude::*, *};
use rivu_format::decoder_hint::DecoderHint;
use rivu_presentation::refresh::RefreshDeadline;
use rivu_presentation::time::format_time;
use rivu_protocol::query_tracking::QueryTracker;
use rivu_protocol::{
    model::{
        Command, DuplicateGroup, DuplicateMember, Page, Query, RelocationPhase,
        RelocationTaskStatus, TaskTarget,
    },
    response::{QueryError, QueryResponse, QueryRevisions, TaskLookup, TaskOutcome, ViewResponse},
};
use rivu_ui::{
    IconButton, IconButtonDensity, IconButtonStyle, StatusKind, active_control, button, caption,
    column, panel_toolbar, refresh::RefreshWake, row, status_message,
};
use std::{
    rc::Rc,
    time::{Duration, Instant},
};

const GROUP_PAGE: usize = 12;
const MEMBER_PAGE: usize = 8;

#[derive(PartialEq)]
struct Member {
    value: DuplicateMember,
    // Only NotFound is absence. Permission and other probe errors remain unknown.
    exists: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Busy {
    Starting,
    Relocating(u64),
    Cancelling(u64),
    Keeping,
}

enum ReviewFeedback {
    Text(String, StatusKind),
    Localized(&'static str, StatusKind),
    ReadFailed(String),
}

impl ReviewFeedback {
    fn query_error(message: Option<String>, fallback: &'static str) -> Self {
        match message {
            Some(message) => Self::Text(message, StatusKind::Error),
            None => Self::Localized(fallback, StatusKind::Error),
        }
    }
}

enum TaskReadOutcome {
    Ignored,
    Finished,
    Failed,
}

struct ReviewRead {
    epoch: u64,
    query: Query,
    generation: u64,
    ticket: rivu_protocol::query_tracking::QueryTicket,
}

pub(super) enum DuplicatesEvent {
    RestoreFocus,
}

/// Window-local operation owner. Async continuations hold only a weak feature
/// entity, while their Core handle survives long enough to cancel late starts.
pub(super) struct Duplicates {
    context: FeatureContext,
    state: Rc<GuiSnapshot>,
    duplicate_review: DuplicateReview,
    refresh_wake: RefreshWake,
}

impl EventEmitter<DuplicatesEvent> for Duplicates {}

impl Drop for Duplicates {
    fn drop(&mut self) {
        self.cancel_duplicate_task();
    }
}

#[derive(Default)]
struct DuplicateReview {
    open: bool,
    epoch: u64,
    groups_projection: QueryTracker,
    members_projection: QueryTracker,
    groups_dirty: bool,
    members_dirty: bool,
    members_current: bool,
    groups_failed: bool,
    members_failed: bool,
    groups: Option<Page<DuplicateGroup>>,
    groups_retention: RefreshDeadline,
    members_retention: RefreshDeadline,
    members: Vec<Member>,
    members_total: usize,
    groups_offset: usize,
    members_offset: usize,
    fingerprint: Option<String>,
    groups_loading: bool,
    members_loading: bool,
    groups_pending: bool,
    members_pending: bool,
    source: Option<DuplicateMember>,
    target: Option<DuplicateMember>,
    retired_selection: Option<(Option<i64>, Option<i64>)>,
    confirming: bool,
    busy: Option<Busy>,
    task_query_pending: bool,
    task_read_failed: Option<(u64, u64)>,
    feedback: Option<ReviewFeedback>,
    cancel_error: Option<ReviewFeedback>,
    groups_error: Option<ReviewFeedback>,
    members_error: Option<ReviewFeedback>,
}

impl DuplicateReview {
    fn open(&mut self, revisions: QueryRevisions, now: Instant) -> Option<u64> {
        let cancel = self.task_id();
        self.busy = None;
        self.epoch = self.epoch.wrapping_add(1);
        self.open = true;
        self.reset(revisions, now);
        cancel
    }

    fn close(&mut self) -> Option<u64> {
        let cancel = self.task_id();
        self.open = false;
        self.epoch = self.epoch.wrapping_add(1);
        self.invalidate();
        self.busy = None;
        cancel
    }

    fn reset(&mut self, revisions: QueryRevisions, now: Instant) -> bool {
        if self.busy.is_some() {
            return false;
        }
        self.invalidate();
        self.fingerprint = None;
        self.members_dirty = false;
        self.feedback = None;
        self.request_groups(0, revisions, now);
        true
    }

    fn task_id(&self) -> Option<u64> {
        match self.busy {
            Some(Busy::Relocating(id) | Busy::Cancelling(id)) => Some(id),
            _ => None,
        }
    }

    fn submit(&mut self, independent: bool) -> Option<(u64, Command)> {
        if !self.open || self.busy.is_some() || !self.members_current {
            return None;
        }
        let target = self.target.as_ref()?;
        let command = if independent {
            Command::KeepTrackIndependent {
                track_id: target.track.id,
            }
        } else {
            if !self.confirming || !self.can_relocate() {
                return None;
            }
            Command::RelocateTrack {
                source_id: self.source.as_ref()?.track.id,
                target_id: target.track.id,
            }
        };
        self.busy = Some(if independent {
            Busy::Keeping
        } else {
            Busy::Starting
        });
        self.confirming = false;
        self.feedback = None;
        Some((self.epoch, command))
    }

    // False leaves the caller responsible for cancelling a late relocation ack,
    // including when the window entity itself no longer exists.
    fn accept_ack(
        &mut self,
        epoch: u64,
        independent: bool,
        delivery: &crate::frontend::CommandDelivery,
    ) -> bool {
        if !self.open || self.epoch != epoch {
            return false;
        }
        if !delivery.is_success() {
            self.busy = None;
            self.feedback = Some(match delivery.error() {
                Some(error) => ReviewFeedback::Text(error.to_owned(), StatusKind::Error),
                None => ReviewFeedback::Localized("gl-review-action-failed", StatusKind::Error),
            });
        } else if independent {
            // Keep the gate until the host refreshes the post-command snapshot.
            self.feedback = Some(ReviewFeedback::Localized(
                "gl-kept-independent",
                StatusKind::Success,
            ));
        } else if let Some(id) = delivery.reply().and_then(|reply| reply.relocation_id()) {
            self.busy = Some(Busy::Relocating(id));
        } else {
            self.busy = None;
            self.feedback = Some(ReviewFeedback::Localized(
                "gl-relocation-no-task",
                StatusKind::Error,
            ));
        }
        true
    }

    fn finish_ack_refresh(&mut self) {
        if self.busy == Some(Busy::Keeping) {
            self.busy = None;
        }
    }

    fn accept_task(&mut self, task: &RelocationTaskStatus) -> bool {
        self.open && self.task_id() == Some(task.id) && self.finish_task(task)
    }

    fn finish_task(&mut self, task: &RelocationTaskStatus) -> bool {
        self.feedback = Some(match task.phase {
            RelocationPhase::Completed => match &task.error {
                Some(error) => ReviewFeedback::Text(format!("Warning: {error}"), StatusKind::Info),
                None => ReviewFeedback::Localized("gl-relocation-completed", StatusKind::Success),
            },
            RelocationPhase::Cancelled => {
                ReviewFeedback::Localized("gl-verification-cancelled", StatusKind::Info)
            }
            RelocationPhase::Failed => match &task.error {
                Some(error) => ReviewFeedback::Text(error.clone(), StatusKind::Error),
                None => ReviewFeedback::Localized("gl-relocation-failed", StatusKind::Error),
            },
            RelocationPhase::Verifying => return false,
        });
        self.cancel_error = None;
        self.busy = None;
        true
    }

    fn begin_task_read(&mut self, id: u64) -> Option<u64> {
        if !self.open
            || self.task_id() != Some(id)
            || self.task_query_pending
            || self.task_read_failed == Some((self.epoch, id))
        {
            return None;
        }
        self.task_query_pending = true;
        Some(self.epoch)
    }

    fn accept_task_read(
        &mut self,
        epoch: u64,
        id: u64,
        response: anyhow::Result<TaskLookup>,
        timed_out: bool,
    ) -> TaskReadOutcome {
        self.task_query_pending = false;
        if timed_out {
            return TaskReadOutcome::Ignored;
        }
        if !self.open || self.epoch != epoch || self.task_id() != Some(id) {
            return TaskReadOutcome::Ignored;
        }
        match response {
            Ok(TaskLookup::Found(TaskOutcome::Relocation(task))) => {
                if self.finish_task(&task) {
                    TaskReadOutcome::Finished
                } else {
                    TaskReadOutcome::Ignored
                }
            }
            Ok(TaskLookup::UnknownOrExpired) => {
                self.busy = None;
                self.invalidate();
                self.feedback = Some(ReviewFeedback::Localized(
                    "gl-verification-unknown-or-expired",
                    StatusKind::Info,
                ));
                TaskReadOutcome::Finished
            }
            result => {
                self.task_read_failed = Some((epoch, id));
                self.feedback = Some(match result {
                    Err(error) => ReviewFeedback::ReadFailed(error.to_string()),
                    _ => ReviewFeedback::Localized("gl-verification-response", StatusKind::Error),
                });
                TaskReadOutcome::Failed
            }
        }
    }

    fn timeout_task_read(&mut self, epoch: u64, id: u64, message: &str) -> bool {
        if !self.open || self.epoch != epoch || self.task_id() != Some(id) {
            return false;
        }
        self.task_read_failed = Some((epoch, id));
        self.feedback = Some(ReviewFeedback::ReadFailed(message.into()));
        true
    }

    fn cancellable_task(&self) -> Option<u64> {
        match self.busy {
            Some(Busy::Relocating(id)) => Some(id),
            _ => None,
        }
    }

    fn accept_cancel(&mut self, id: u64, result: anyhow::Result<()>) {
        if self.cancellable_task() != Some(id) {
            return;
        }
        match result {
            Ok(()) => {
                self.cancel_error = None;
                self.busy = Some(Busy::Cancelling(id));
            }
            Err(error) => {
                self.cancel_error = Some(ReviewFeedback::Text(
                    format!("{error:#}"),
                    StatusKind::Error,
                ));
            }
        }
    }

    fn select_member(&mut self, id: i64, source: bool) -> bool {
        if self.busy.is_some() || !self.members_current || self.confirming {
            return false;
        }
        let value = self
            .members
            .iter()
            .find(|row| row.value.track.id == id)
            .map(|row| row.value.clone());
        if source {
            self.source = value;
        } else {
            self.target = value;
        }
        true
    }

    fn confirm(&mut self, confirming: bool) -> bool {
        if confirming && !self.can_relocate() {
            return false;
        }
        self.confirming = confirming;
        true
    }

    fn select_group(&mut self, fingerprint: &str, revisions: QueryRevisions, now: Instant) -> bool {
        if self.busy.is_some()
            || self.confirming
            || self.groups_dirty
            || self.groups_loading
            || self.groups_failed
        {
            return false;
        }
        self.feedback = None;
        self.request_members(fingerprint.into(), 0, revisions, now);
        true
    }

    fn change_page(
        &mut self,
        groups: bool,
        epoch: u64,
        generation: u64,
        offset: usize,
        revisions: QueryRevisions,
        now: Instant,
    ) -> bool {
        let projection = if groups {
            &self.groups_projection
        } else {
            &self.members_projection
        };
        if !self.open
            || self.epoch != epoch
            || projection.generation() != generation
            || self.busy.is_some()
            || self.confirming
            || if groups {
                self.groups_dirty || self.groups_loading || self.groups_failed
            } else {
                !self.members_current
            }
        {
            return false;
        }
        if groups {
            self.request_groups(offset, revisions, now);
        } else if let Some(fingerprint) = self.fingerprint.clone() {
            self.request_members(fingerprint, offset, revisions, now);
        } else {
            return false;
        }
        true
    }

    fn request_groups(&mut self, offset: usize, revisions: QueryRevisions, now: Instant) {
        if self.groups_offset != offset {
            self.groups = None;
            self.groups_retention.clear();
        }
        self.groups_offset = offset;
        if self.groups.is_some() {
            self.groups_retention.begin(now);
        }
        self.sync_queries(revisions, now);
        self.groups_projection.cancel();
        self.groups_dirty = true;
        self.groups_failed = false;
        self.groups_error = None;
    }

    fn visible_feedback(&self) -> Option<&ReviewFeedback> {
        // Query retries are unavailable until the active task finishes.
        if self.busy.is_some()
            && let Some(error) = self.cancel_error.as_ref().or(self.feedback.as_ref())
        {
            return Some(error);
        }
        let query_error = self.members_error.as_ref().or(self.groups_error.as_ref());
        let action_error = self.feedback.as_ref().filter(|feedback| {
            matches!(
                feedback,
                ReviewFeedback::Text(_, StatusKind::Error)
                    | ReviewFeedback::Localized(_, StatusKind::Error)
                    | ReviewFeedback::ReadFailed(_)
            )
        });
        action_error.or(query_error).or(self.feedback.as_ref())
    }

    fn request_members(
        &mut self,
        fingerprint: String,
        offset: usize,
        revisions: QueryRevisions,
        now: Instant,
    ) {
        if self.fingerprint.as_ref() != Some(&fingerprint) || self.members_offset != offset {
            if self.fingerprint.as_ref() != Some(&fingerprint) {
                self.clear_selection();
            }
            self.members.clear();
            self.members_total = 0;
            self.members_retention.clear();
        }
        self.fingerprint = Some(fingerprint);
        self.members_offset = offset;
        self.sync_queries(revisions, now);
        self.members_projection.cancel();
        if !self.members.is_empty() {
            self.members_retention.begin(now);
        }
        self.members_current = false;
        self.members_dirty = true;
        self.members_failed = false;
        self.confirming = false;
        self.members_error = None;
    }

    fn begin_groups(&mut self) -> Option<ReviewRead> {
        if !self.open || self.busy.is_some() || self.groups_pending || !self.groups_dirty {
            return None;
        }
        self.groups_dirty = false;
        self.groups_loading = true;
        self.groups_pending = true;
        Some(ReviewRead {
            epoch: self.epoch,
            query: self.groups_query(),
            generation: self.groups_projection.generation(),
            ticket: self.groups_projection.ticket(),
        })
    }

    fn begin_members(&mut self) -> Option<(ReviewRead, Vec<i64>)> {
        if !self.open || self.busy.is_some() || self.members_pending || !self.members_dirty {
            return None;
        }
        let query = self.members_query()?;
        self.members_dirty = false;
        self.members_loading = true;
        self.members_pending = true;
        let (source, target) = self.selection_ids();
        let selected = source.into_iter().chain(target).collect();
        Some((
            ReviewRead {
                epoch: self.epoch,
                query,
                generation: self.members_projection.generation(),
                ticket: self.members_projection.ticket(),
            },
            selected,
        ))
    }

    fn groups_worker_finished(&mut self) {
        self.groups_pending = false;
        self.groups_loading = false;
    }

    fn members_worker_finished(&mut self) {
        self.members_pending = false;
        self.members_loading = false;
    }

    fn timeout_groups(
        &mut self,
        epoch: u64,
        query: &Query,
        generation: u64,
        response: QueryResponse,
        revisions: QueryRevisions,
    ) -> bool {
        if !self.accepts_groups(epoch, query, generation, revisions) {
            return false;
        }
        self.groups_loading = false;
        self.fail_groups(Some(response.result.unwrap_err().to_string()));
        true
    }

    fn timeout_members(
        &mut self,
        epoch: u64,
        query: &Query,
        generation: u64,
        response: QueryResponse,
        revisions: QueryRevisions,
    ) -> bool {
        if !self.accepts_members(epoch, query, generation, revisions) {
            return false;
        }
        self.members_loading = false;
        self.fail_members(Some(response.result.unwrap_err().to_string()));
        true
    }

    fn accept_groups(
        &mut self,
        epoch: u64,
        query: &Query,
        generation: u64,
        response: QueryResponse,
        revisions: QueryRevisions,
        now: Instant,
    ) -> bool {
        if !self.accepts_groups(epoch, query, generation, revisions) {
            return false;
        }
        if matches!(
            &response.result,
            Err(QueryError::RevisionChanged | QueryError::Cancelled)
        ) || (matches!(&response.result, Ok(ViewResponse::DuplicateGroups(_)))
            && !self.accepts_groups(epoch, query, generation, response.revisions))
        {
            self.groups_projection.cancel();
            self.groups_dirty = false;
            self.groups_failed = true;
            return true;
        }
        match response.result {
            Ok(ViewResponse::DuplicateGroups(page)) => {
                if self.groups_offset > 0 && self.groups_offset >= page.total {
                    self.request_groups(0, revisions, now);
                    return false;
                }
                let unchanged = self.visible_groups(now) == Some(&page);
                if !unchanged {
                    self.groups = Some(page);
                }
                self.groups_retention.clear();
            }
            result => self.fail_groups(result.err().map(|error| error.to_string())),
        }
        true
    }

    fn accept_members(
        &mut self,
        epoch: u64,
        query: &Query,
        generation: u64,
        result: (QueryResponse, Vec<Option<bool>>, Vec<Option<bool>>),
        revisions: QueryRevisions,
        now: Instant,
    ) -> bool {
        let (response, existence, selected) = result;
        if !self.accepts_members(epoch, query, generation, revisions) {
            return false;
        }
        let obsolete = matches!(
            &response.result,
            Err(QueryError::RevisionChanged | QueryError::Cancelled)
        );
        if obsolete
            || (response.result.is_ok()
                && !self.accepts_members(epoch, query, generation, response.revisions))
        {
            self.members_projection.cancel();
            self.members_dirty = false;
            self.members_failed = true;
            self.members_current = false;
            return true;
        }
        match response.result {
            Ok(ViewResponse::DuplicateReviewMembers {
                page,
                selected: outside,
            }) => {
                if self.members_offset > 0 && self.members_offset >= page.total {
                    if let Some(hash) = self.fingerprint.clone() {
                        self.request_members(hash, 0, revisions, now);
                    }
                    return false;
                }
                let members = page
                    .rows
                    .into_iter()
                    .zip(existence)
                    .map(|(value, exists)| Member { value, exists })
                    .collect::<Vec<_>>();
                let unchanged =
                    self.visible_members(now) == members && self.members_total == page.total;
                self.members_total = page.total;
                if !unchanged {
                    self.members = members;
                }
                self.members_retention.clear();
                let selected = outside
                    .into_iter()
                    .zip(selected)
                    .map(|(value, exists)| Member { value, exists })
                    .collect::<Vec<_>>();
                self.reconcile_selection(&selected);
            }
            result => self.fail_members(result.err().map(|error| error.to_string())),
        }
        true
    }

    fn fail_groups(&mut self, message: Option<String>) {
        self.groups_failed = true;
        self.groups_error = Some(ReviewFeedback::query_error(
            message,
            "gl-duplicate-response",
        ));
    }

    fn fail_members(&mut self, message: Option<String>) {
        self.members_failed = true;
        self.members_current = false;
        self.members_error = Some(ReviewFeedback::query_error(message, "gl-member-response"));
    }

    fn groups_query(&self) -> Query {
        Query::DuplicateGroups {
            offset: self.groups_offset,
            limit: GROUP_PAGE,
        }
    }

    fn members_query(&self) -> Option<Query> {
        Some(Query::DuplicateReviewMembers {
            fingerprint: self.fingerprint.clone()?,
            offset: self.members_offset,
            limit: MEMBER_PAGE,
            selected_ids: Vec::new(),
        })
    }

    fn sync_queries(&mut self, revisions: QueryRevisions, now: Instant) -> bool {
        let groups_query = self.groups_query();
        let groups_changed = self.groups_projection.sync(&groups_query, revisions);
        if groups_changed {
            if self.groups.is_some() {
                self.groups_retention.begin(now);
            }
            self.groups_dirty = true;
            self.groups_failed = false;
            self.groups_error = None;
        }
        let members_query = self.members_query();
        let impact = members_query
            .as_ref()
            .map(|query| self.members_projection.impact(query, revisions))
            .unwrap_or_default();
        let members_changed = members_query
            .as_ref()
            .is_some_and(|query| self.members_projection.sync(query, revisions));
        if members_changed {
            if impact.payload_changed {
                self.retired_selection = Some(self.selection_ids());
                self.source = None;
                self.target = None;
            }
            if !self.members.is_empty() || self.source.is_some() || self.target.is_some() {
                self.members_retention.begin(now);
            }
            self.members_current = false;
            self.members_dirty = true;
            self.members_failed = false;
            self.confirming = false;
            self.members_error = None;
        }
        groups_changed || members_changed
    }

    fn accepts_groups(
        &self,
        epoch: u64,
        query: &Query,
        generation: u64,
        revisions: QueryRevisions,
    ) -> bool {
        self.open
            && self.epoch == epoch
            && self.groups_projection.accepts(query, generation, revisions)
            && matches!(query, Query::DuplicateGroups { offset, .. } if *offset == self.groups_offset)
    }

    fn accepts_members(
        &self,
        epoch: u64,
        query: &Query,
        generation: u64,
        revisions: QueryRevisions,
    ) -> bool {
        self.open
            && self.epoch == epoch
            && self
                .members_projection
                .accepts(query, generation, revisions)
            && matches!(query, Query::DuplicateReviewMembers { offset, .. } if *offset == self.members_offset)
    }

    fn selection_ids(&self) -> (Option<i64>, Option<i64>) {
        self.retired_selection.unwrap_or_else(|| {
            (
                self.source.as_ref().map(|member| member.track.id),
                self.target.as_ref().map(|member| member.track.id),
            )
        })
    }

    fn clear_selection(&mut self) {
        self.source = None;
        self.target = None;
        self.retired_selection = None;
        self.confirming = false;
    }

    fn invalidate(&mut self) {
        self.groups_projection.cancel();
        self.members_projection.cancel();
        self.groups_dirty = true;
        self.members_dirty = self.fingerprint.is_some();
        self.members_current = false;
        self.groups_failed = false;
        self.members_failed = false;
        self.cancel_error = None;
        self.groups_error = None;
        self.members_error = None;
        self.groups = None;
        self.members.clear();
        self.groups_retention.clear();
        self.members_retention.clear();
        self.members_total = 0;
        self.clear_selection();
        // Logical cancellation must not release either physical worker gate.
    }

    fn visible_groups(&self, now: Instant) -> Option<&Page<DuplicateGroup>> {
        self.groups
            .as_ref()
            .filter(|_| !self.groups_retention.expired(now))
    }

    fn visible_members(&self, now: Instant) -> &[Member] {
        if self.members_retention.expired(now) {
            &[]
        } else {
            &self.members
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.groups_retention
            .deadline()
            .into_iter()
            .chain(self.members_retention.deadline())
            .min()
    }

    fn expire(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if self.groups_retention.expire(now) {
            changed |= self.groups.take().is_some();
        }
        if self.members_retention.expire(now) {
            changed |= !self.members.is_empty() || self.source.is_some() || self.target.is_some();
            self.members.clear();
            self.members_total = 0;
            self.retired_selection = Some(self.selection_ids());
            self.source = None;
            self.target = None;
        }
        changed
    }

    fn reconcile_selection(&mut self, selected: &[Member]) {
        let (source_id, target_id) = self.selection_ids();
        let source = source_id.and_then(|source_id| {
            self.members
                .iter()
                .chain(selected)
                .find(|member| member.value.track.id == source_id)
                .filter(|member| selectable_source(member))
                .map(|member| member.value.clone())
        });
        let target = target_id.and_then(|target_id| {
            self.members
                .iter()
                .chain(selected)
                .find(|member| member.value.track.id == target_id)
                .filter(|member| selectable_target(member))
                .map(|member| member.value.clone())
        });
        self.source = source;
        self.target = target;
        self.retired_selection = None;
        if self.source.is_none() || self.target.as_ref().is_none_or(has_target_state) {
            self.confirming = false;
        }
        self.members_current = true;
    }

    fn can_relocate(&self) -> bool {
        self.members_current
            && self.source.is_some()
            && self
                .target
                .as_ref()
                .is_some_and(|target| !has_target_state(target))
    }
}

impl Duplicates {
    pub(super) fn new(context: FeatureContext, _cx: &mut Context<Self>) -> Self {
        Self {
            state: context.snapshot(),
            context,
            duplicate_review: DuplicateReview::default(),
            refresh_wake: RefreshWake::default(),
        }
    }

    fn tr(&self, key: &str) -> SharedString {
        self.context.tr(key)
    }

    pub(super) fn reconcile(&mut self, state: Rc<GuiSnapshot>, cx: &mut Context<Self>) {
        self.state = state;
        self.sync_duplicate_review(cx);
    }

    fn refresh_snapshot(&mut self, cx: &mut Context<Self>) {
        let state = self.context.snapshot();
        if !Rc::ptr_eq(&self.state, &state) {
            self.reconcile(state, cx);
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.duplicate_review.open
    }

    pub(super) fn open(&mut self, cx: &mut Context<Self>) {
        self.state = self.context.snapshot();
        if let Some(id) = self.duplicate_review.open(
            self.state.query_revisions(None),
            cx.background_executor().now(),
        ) {
            let _ = self.context.handle().send(Command::CancelRelocation { id });
        }
        self.start_duplicate_groups(cx);
        cx.notify();
    }

    pub(super) fn dismiss(&mut self, cx: &mut Context<Self>) {
        if !self.is_open() {
            return;
        }
        if let Some(id) = self.duplicate_review.close() {
            let _ = self.context.handle().send(Command::CancelRelocation { id });
        }
        cx.emit(DuplicatesEvent::RestoreFocus);
        self.schedule_duplicate_expiry(cx);
        cx.notify();
    }

    /// The modal consumes routed keys; Escape dismisses rather than cancelling
    /// just the current verification, matching the dialog close control.
    pub(super) fn handle_cancel(&mut self, cx: &mut Context<Self>) {
        self.dismiss(cx);
    }

    fn cancel_duplicate_task(&self) {
        if let Some(id) = self.duplicate_review.task_id() {
            let _ = self.context.handle().send(Command::CancelRelocation { id });
        }
    }

    fn request_duplicate_groups(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.duplicate_review.request_groups(
            offset,
            self.state.query_revisions(None),
            cx.background_executor().now(),
        );
        self.start_duplicate_groups(cx);
    }

    fn schedule_duplicate_expiry(&mut self, cx: &mut Context<Self>) {
        RefreshWake::sync_expiring(
            self,
            cx,
            |this| &mut this.refresh_wake,
            |this| this.duplicate_review.deadline(),
            |this, now, _| this.duplicate_review.expire(now),
        );
    }
    fn start_duplicate_groups(&mut self, cx: &mut Context<Self>) {
        self.schedule_duplicate_expiry(cx);
        if !self.context.handle().is_connected() {
            return;
        }
        let Some(ReviewRead {
            epoch,
            query,
            generation,
            ticket,
        }) = self.duplicate_review.begin_groups()
        else {
            return;
        };
        let handle = self.context.handle().clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(80))
                .await;
            if !this
                .update(cx, |this, cx| {
                    let current = this.duplicate_review.accepts_groups(
                        epoch,
                        &query,
                        generation,
                        this.state.query_revisions(None),
                    );
                    if !current {
                        this.duplicate_review.groups_worker_finished();
                        this.start_duplicate_groups(cx);
                    }
                    current
                })
                .unwrap_or(false)
            {
                return;
            }
            let worker_query = query.clone();
            let (response, timed_out) = crate::gui::query::run(
                handle,
                cx,
                move |handle| async move { handle.query_if_current(worker_query, ticket).await },
                |response, cx| {
                    let _ = this.update(cx, |this, cx| {
                        if this.duplicate_review.timeout_groups(
                            epoch,
                            &query,
                            generation,
                            response,
                            this.state.query_revisions(None),
                        ) {
                            cx.notify();
                        }
                    });
                },
            )
            .await;
            let _ = this.update(cx, |this, cx| {
                this.duplicate_review.groups_worker_finished();
                if timed_out {
                    this.start_duplicate_groups(cx);
                    return;
                }
                this.refresh_snapshot(cx);
                if !this.duplicate_review.accept_groups(
                    epoch,
                    &query,
                    generation,
                    response,
                    this.state.query_revisions(None),
                    cx.background_executor().now(),
                ) {
                    this.start_duplicate_groups(cx);
                    return;
                }
                this.schedule_duplicate_expiry(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn request_duplicate_members(
        &mut self,
        fingerprint: String,
        offset: usize,
        cx: &mut Context<Self>,
    ) {
        self.duplicate_review.request_members(
            fingerprint,
            offset,
            self.state.query_revisions(None),
            cx.background_executor().now(),
        );
        self.start_duplicate_members(cx);
    }

    fn start_duplicate_members(&mut self, cx: &mut Context<Self>) {
        self.schedule_duplicate_expiry(cx);
        if !self.context.handle().is_connected() {
            return;
        }
        let Some((
            ReviewRead {
                epoch,
                query,
                generation,
                ticket,
            },
            selected_ids,
        )) = self.duplicate_review.begin_members()
        else {
            return;
        };
        let handle = self.context.handle().clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(80))
                .await;
            if !this
                .update(cx, |this, cx| {
                    let current = this.duplicate_review.accepts_members(
                        epoch,
                        &query,
                        generation,
                        this.state.query_revisions(None),
                    );
                    if !current {
                        this.duplicate_review.members_worker_finished();
                        this.start_duplicate_members(cx);
                    }
                    current
                })
                .unwrap_or(false)
            {
                return;
            }
            let mut worker_query = query.clone();
            if let Query::DuplicateReviewMembers {
                selected_ids: ids, ..
            } = &mut worker_query
            {
                *ids = selected_ids;
            }
            let executor = cx.background_executor().clone();
            let ((response, existence, selected), timed_out) = crate::gui::query::run(
                handle,
                cx,
                move |handle| async move {
                    let response = handle.query_if_current(worker_query, ticket).await;
                    executor
                        .spawn(async move {
                            let (existence, selected) = match &response.result {
                                Ok(ViewResponse::DuplicateReviewMembers { page, selected }) => {
                                    (member_existence(&page.rows), member_existence(selected))
                                }
                                _ => (Vec::new(), Vec::new()),
                            };
                            (response, existence, selected)
                        })
                        .await
                },
                |response, cx| {
                    let _ = this.update(cx, |this, cx| {
                        if this.duplicate_review.timeout_members(
                            epoch,
                            &query,
                            generation,
                            response,
                            this.state.query_revisions(None),
                        ) {
                            cx.notify();
                        }
                    });
                },
            )
            .await;
            let _ = this.update(cx, |this, cx| {
                this.duplicate_review.members_worker_finished();
                if timed_out {
                    this.start_duplicate_members(cx);
                    return;
                }
                this.refresh_snapshot(cx);
                if !this.duplicate_review.accept_members(
                    epoch,
                    &query,
                    generation,
                    (response, existence, selected),
                    this.state.query_revisions(None),
                    cx.background_executor().now(),
                ) {
                    this.start_duplicate_members(cx);
                    return;
                }
                this.schedule_duplicate_expiry(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn sync_duplicate_review(&mut self, cx: &mut Context<Self>) {
        if !self.context.handle().is_connected() {
            return;
        }
        let data_changed = self.duplicate_review.sync_queries(
            self.state.query_revisions(None),
            cx.background_executor().now(),
        );
        if !self.duplicate_review.open {
            return;
        }
        let task_id = self.duplicate_review.task_id();
        let task = task_id.and_then(|id| {
            self.state
                .system
                .relocation_task
                .as_ref()
                .filter(|task| task.id == id)
        });
        let finished = task.is_some_and(|task| self.duplicate_review.accept_task(task));
        if task.is_none()
            && let Some(id) = task_id
        {
            self.request_retained_relocation(id, cx);
        }
        self.start_duplicate_groups(cx);
        self.start_duplicate_members(cx);
        if data_changed || finished {
            cx.notify();
        }
    }

    fn request_retained_relocation(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(epoch) = self.duplicate_review.begin_task_read(id) else {
            return;
        };
        let handle = self.context.handle().clone();
        cx.spawn(async move |this, cx| {
            let mut timed_out = false;
            let response = handle
                .lookup_task(TaskTarget::Relocation { id }, |message| {
                    timed_out = true;
                    let _ = this.update(cx, |this, cx| {
                        if this.duplicate_review.timeout_task_read(epoch, id, message) {
                            this.sync_duplicate_review(cx);
                            cx.notify();
                        }
                    });
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.finish_retained_relocation(epoch, id, response, timed_out, cx);
            });
        })
        .detach();
    }

    fn finish_retained_relocation(
        &mut self,
        epoch: u64,
        id: u64,
        response: anyhow::Result<TaskLookup>,
        timed_out: bool,
        cx: &mut Context<Self>,
    ) {
        let superseded =
            self.duplicate_review.epoch != epoch || self.duplicate_review.task_id() != Some(id);
        match self
            .duplicate_review
            .accept_task_read(epoch, id, response, timed_out)
        {
            TaskReadOutcome::Finished => {
                self.refresh_snapshot(cx);
                self.sync_duplicate_review(cx);
            }
            TaskReadOutcome::Failed => self.sync_duplicate_review(cx),
            TaskReadOutcome::Ignored if superseded && self.duplicate_review.open => {
                // The old physical read may have blocked a reopened review's demand.
                // Reconcile that newest task once; a current Verifying response must
                // not turn completion into polling or an automatic retry.
                self.refresh_snapshot(cx);
                self.sync_duplicate_review(cx);
            }
            TaskReadOutcome::Ignored => return,
        }
        cx.notify();
    }

    fn submit_duplicate_action(&mut self, independent: bool, cx: &mut Context<Self>) {
        if !self.context.handle().is_connected() {
            return;
        }
        self.refresh_snapshot(cx);
        let Some((epoch, command)) = self.duplicate_review.submit(independent) else {
            return;
        };
        let handle = self.context.handle().clone();
        cx.spawn(async move |this, cx| {
            let ack_handle = handle.clone();
            let delivery = ack_handle.request_command(command).await;
            let relocation_id = delivery.reply().and_then(|reply| reply.relocation_id());
            let accepted = this
                .update(cx, |this, cx| {
                    this.finish_duplicate_action(epoch, independent, delivery, cx)
                })
                .unwrap_or(false);
            // Closing/replacing the owner can precede the start acknowledgement.
            if !accepted && let Some(id) = relocation_id {
                let _ = handle.send(Command::CancelRelocation { id });
            }
        })
        .detach();
        cx.notify();
    }

    fn finish_duplicate_action(
        &mut self,
        epoch: u64,
        independent: bool,
        delivery: crate::frontend::CommandDelivery,
        cx: &mut Context<Self>,
    ) -> bool {
        let terminal = !self.context.handle().is_connected()
            || matches!(
                delivery.observation,
                crate::frontend::CommandObservation::Unavailable(_)
            );
        if terminal {
            if self.duplicate_review.open && self.duplicate_review.epoch == epoch {
                // Preserve the write's ACK, but never revive actions from the last
                // cached members or adopt an unobservable relocation task.
                if independent || !delivery.is_success() {
                    self.duplicate_review
                        .accept_ack(epoch, independent, &delivery);
                }
                self.duplicate_review.busy = None;
                self.duplicate_review.invalidate();
                cx.notify();
            }
            // The continuation still owns cancellation of a late relocation ID.
            return false;
        }
        if !self
            .duplicate_review
            .accept_ack(epoch, independent, &delivery)
        {
            return false;
        }
        if matches!(
            delivery.observation,
            crate::frontend::CommandObservation::Refreshed
        ) {
            self.refresh_snapshot(cx);
            self.duplicate_review.finish_ack_refresh();
        }
        self.sync_duplicate_review(cx);
        cx.notify();
        true
    }

    fn cancel_review_verification(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.duplicate_review.cancellable_task() else {
            return;
        };
        let result = self.context.handle().send(Command::CancelRelocation { id });
        self.duplicate_review.accept_cancel(id, result);
        cx.notify();
    }

    pub(super) fn render_modal(
        &self,
        surface: gpui::Stateful<Div>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = rivu_ui::theme::palette(cx);
        let review = &self.duplicate_review;
        let busy = review.busy.is_some();
        let mut groups = column().flex_shrink_0().gap_2();
        let now = cx.background_executor().now();
        let members_visible = !review.members_retention.expired(now);
        if let Some(page) = review.visible_groups(now) {
            if page.total == 0 {
                groups = groups.child(caption(theme, self.tr("gl-groups-empty")));
            }
            for group in &page.rows {
                let hash = group.fingerprint.clone();
                let selected = review.fingerprint.as_ref() == Some(&hash);
                let group_label = self.context.i18n.format(
                    "gl-duplicate-group-count",
                    &[
                        (
                            "hash",
                            (&group.fingerprint[..group.fingerprint.len().min(12)]).into(),
                        ),
                        ("count", group.total_members.into()),
                    ],
                );
                groups = groups.child(rivu_ui::disabled_control(
                    theme,
                    active_control(
                        theme,
                        button(
                            (gpui::SharedString::from(group.fingerprint.clone()), 0usize),
                            "",
                            cx,
                            move |this, _, cx| {
                                if this.duplicate_review.select_group(
                                    &hash,
                                    this.state.query_revisions(None),
                                    cx.background_executor().now(),
                                ) {
                                    this.start_duplicate_members(cx);
                                    cx.notify();
                                }
                            },
                        )
                        .role(gpui::Role::RadioButton)
                        .aria_label(group_label.clone())
                        .aria_toggled(if selected {
                            gpui::Toggled::True
                        } else {
                            gpui::Toggled::False
                        })
                        .w_full()
                        .flex_shrink_0()
                        .justify_start()
                        .child(
                            column()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(div().text_sm().truncate().child(rivu_ui::truncated_label(
                                    "duplicate-group-title",
                                    group_label,
                                )))
                                .child(
                                    caption(
                                        theme,
                                        self.context.i18n.format(
                                            "gl-duplicate-presence-count",
                                            &[
                                                ("missing", (group.missing_members).into()),
                                                ("present", (group.present_members).into()),
                                            ],
                                        ),
                                    )
                                    .whitespace_normal(),
                                ),
                        ),
                        selected,
                        rivu_ui::SurfaceStyle::Opaque,
                    ),
                    busy || review.confirming || review.groups_retention.deadline().is_some(),
                ));
            }
        }
        if review.groups_loading && review.visible_groups(now).is_none() {
            groups = groups.child(caption(theme, self.tr("gl-groups-loading")));
        }
        if review.groups_failed && !review.groups_loading {
            groups = groups.child(
                IconButton::new("review-groups-retry", "󰑐", self.tr("gl-retry-loading"))
                    .build(
                        IconButtonStyle::Surface,
                        IconButtonDensity::Regular,
                        cx,
                        |this, _, cx| {
                            if this.duplicate_review.busy.is_none() {
                                let offset = this.duplicate_review.groups_offset;
                                this.request_duplicate_groups(offset, cx);
                                cx.notify();
                            }
                        },
                    )
                    .self_start(),
            );
        }
        let group_total = review.visible_groups(now).map_or(0, |page| page.total);
        let group_offset = review.groups_offset;
        let group_pager = self.review_pager(
            true,
            group_offset,
            group_total,
            GROUP_PAGE,
            busy || review.groups_loading || review.confirming,
            cx,
        );

        let mut members = column().flex_shrink_0().gap_2();
        if let Some(fingerprint) = &review.fingerprint {
            let fingerprint = fingerprint.clone();
            members = members.child(
                caption(
                    theme,
                    self.context.i18n.format(
                        "gl-cached-fingerprint",
                        &[("fingerprint", (fingerprint.as_str()).into())],
                    ),
                )
                .id("review-fingerprint")
                .truncate()
                .tooltip({
                    let text: gpui::SharedString = self
                        .context
                        .i18n
                        .format(
                            "gl-cached-fingerprint-note",
                            &[("fingerprint", (fingerprint.as_str()).into())],
                        )
                        .into();
                    rivu_ui::text_tooltip(text)
                }),
            );
        }
        if review.members_loading && review.visible_members(now).is_empty() {
            members = members.child(caption(theme, self.tr("gl-members-loading")));
        } else if review.fingerprint.is_none() {
            members = members.child(caption(theme, self.tr("gl-select-relocation")));
        } else if !review.members_failed && review.members.is_empty() {
            members = members.child(caption(theme, self.tr("gl-members-empty")));
        }
        if review.members_failed && !review.members_loading {
            members = members.child(
                IconButton::new("review-members-retry", "󰑐", self.tr("gl-retry-loading"))
                    .build(
                        IconButtonStyle::Surface,
                        IconButtonDensity::Regular,
                        cx,
                        |this, _, cx| {
                            if this.duplicate_review.busy.is_none()
                                && let Some(hash) = this.duplicate_review.fingerprint.clone()
                            {
                                let offset = this.duplicate_review.members_offset;
                                this.request_duplicate_members(hash, offset, cx);
                                cx.notify();
                            }
                        },
                    )
                    .self_start(),
            );
        }
        for member in review.visible_members(now) {
            let value = &member.value;
            let track = &value.track;
            let source_selected = review
                .source
                .as_ref()
                .is_some_and(|row| row.track.id == track.id);
            let target_selected = review
                .target
                .as_ref()
                .is_some_and(|row| row.track.id == track.id);
            let selectable_source = selectable_source(member);
            let selectable_target = selectable_target(member);
            let id = track.id;
            let existence = match member.exists {
                Some(true) => self.context.i18n.text("gl-exists-now"),
                Some(false) => self.context.i18n.text("gl-absent-now"),
                None => self.context.i18n.text("gl-existence-unknown"),
            };
            let last_played = track
                .last_played
                .and_then(rivu_presentation::time::format_played_at)
                .unwrap_or_else(|| self.context.i18n.text("gl-played-none").into());
            let mut card = column()
                .flex_shrink_0()
                .min_w_0()
                .gap_1()
                .p_2()
                .border_1()
                .rounded_md()
                .border_color(rgb(if source_selected || target_selected {
                    theme.accent
                } else {
                    theme.border
                }))
                .child(
                    div()
                        .id(("review-path", id as u64))
                        .text_sm()
                        .truncate()
                        .child(rivu_ui::truncated_label(
                            "review-path-text",
                            track.path.display().to_string(),
                        )),
                )
                .child(caption(
                    theme,
                    self.context.i18n.format(
                        "gl-member-presence",
                        &[
                            ("id", (id.to_string()).into()),
                            ("existence", (existence).into()),
                            (
                                "scan",
                                (self.context.i18n.text(if track.missing {
                                    "gl-scan-missing"
                                } else {
                                    "gl-scan-present"
                                }))
                                .into(),
                            ),
                        ],
                    ),
                ))
                .child(caption(
                    theme,
                    self.context.i18n.format(
                        "gl-member-file-data",
                        &[
                            ("size", (value.file_size.to_string()).into()),
                            ("mtime", (value.modified_ns.to_string()).into()),
                        ],
                    ),
                ))
                .child(caption(
                    theme,
                    self.context.i18n.format(
                        "gl-member-title",
                        &[("title", (track.title.as_str()).into())],
                    ),
                ))
                .child(caption(
                    theme,
                    self.context.i18n.format(
                        "gl-member-metadata",
                        &[
                            (
                                "artist",
                                (if track.artist.is_empty() {
                                    "-"
                                } else {
                                    &track.artist
                                })
                                .into(),
                            ),
                            (
                                "album",
                                (if track.album.is_empty() {
                                    "-"
                                } else {
                                    &track.album
                                })
                                .into(),
                            ),
                            (
                                "duration",
                                (track
                                    .duration
                                    .map(format_time)
                                    .unwrap_or_else(|| "-".into()))
                                .into(),
                            ),
                        ],
                    ),
                ))
                .child(caption(
                    theme,
                    self.context.i18n.format(
                        "gl-member-user-state",
                        &[
                            (
                                "favorite",
                                (self.context.i18n.text(if track.favorite {
                                    "gl-yes"
                                } else {
                                    "gl-no"
                                }))
                                .into(),
                            ),
                            (
                                "decoder_hint",
                                (self.context.i18n.text(
                                    if track.decoder_hint != DecoderHint::Auto {
                                        "gl-yes"
                                    } else {
                                        "gl-no"
                                    },
                                ))
                                .into(),
                            ),
                            ("plays", (track.play_count).into()),
                            ("last_played", (last_played.as_str()).into()),
                        ],
                    ),
                ))
                .child(caption(
                    theme,
                    self.context.i18n.format(
                        "gl-member-references",
                        &[
                            ("playlists", (value.playlist_references).into()),
                            ("queue", (value.queue_references).into()),
                            (
                                "role",
                                (self.context.i18n.text(if value.independent {
                                    "gl-independent-role"
                                } else {
                                    "gl-eligible-role"
                                }))
                                .into(),
                            ),
                        ],
                    ),
                ));
            let mut actions = panel_toolbar().flex_wrap();
            if selectable_source {
                actions = actions.child(rivu_ui::disabled_control(
                    theme,
                    active_control(
                        theme,
                        button(
                            ("review-source", id as u64),
                            self.tr("gl-use-source"),
                            cx,
                            move |this, _, cx| {
                                if this.duplicate_review.select_member(id, true) {
                                    cx.notify();
                                }
                            },
                        )
                        .role(gpui::Role::RadioButton)
                        .aria_toggled(if source_selected {
                            gpui::Toggled::True
                        } else {
                            gpui::Toggled::False
                        }),
                        source_selected,
                        rivu_ui::SurfaceStyle::Opaque,
                    ),
                    busy || review.confirming || !review.members_current,
                ));
            }
            if selectable_target {
                actions = actions.child(rivu_ui::disabled_control(
                    theme,
                    active_control(
                        theme,
                        button(
                            ("review-target", id as u64),
                            self.tr("gl-use-target"),
                            cx,
                            move |this, _, cx| {
                                if this.duplicate_review.select_member(id, false) {
                                    cx.notify();
                                }
                            },
                        )
                        .role(gpui::Role::RadioButton)
                        .aria_toggled(if target_selected {
                            gpui::Toggled::True
                        } else {
                            gpui::Toggled::False
                        }),
                        target_selected,
                        rivu_ui::SurfaceStyle::Opaque,
                    ),
                    busy || review.confirming || !review.members_current,
                ));
            }
            if selectable_target && has_target_state(value) {
                card = card.child(status_message(
                    ("duplicate-target-warning", id as u64),
                    theme,
                    self.tr("gl-target-state-warning"),
                    StatusKind::Error,
                ));
            }
            if selectable_source || selectable_target {
                card = card.child(actions);
            }
            members = members.child(card);
        }
        let mut decisions = column().gap_2();
        if let Some(source) = review.source.as_ref().filter(|_| members_visible) {
            decisions = decisions.child(caption(
                theme,
                self.context.i18n.format(
                    "gl-source-identity",
                    &[
                        ("id", (source.track.id.to_string()).into()),
                        ("path", (source.track.path.display().to_string()).into()),
                    ],
                ),
            ));
        }
        if let Some(target) = review.target.as_ref().filter(|_| members_visible) {
            decisions = decisions.child(caption(
                theme,
                self.context.i18n.format(
                    "gl-target-identity",
                    &[
                        ("id", (target.track.id.to_string()).into()),
                        ("path", (target.track.path.display().to_string()).into()),
                    ],
                ),
            ));
        }
        if review.confirming {
            decisions = decisions
                .child(status_message(
                    "duplicate-confirmation-note",
                    theme,
                    self.tr("gl-confirm-relocation-note"),
                    StatusKind::Info,
                ))
                .child(
                    panel_toolbar()
                        .flex_wrap()
                        .child(rivu_ui::danger_control(
                            theme,
                            button(
                                "review-confirm",
                                self.tr("gl-confirm-relocation"),
                                cx,
                                |this, _, cx| this.submit_duplicate_action(false, cx),
                            ),
                        ))
                        .child(
                            IconButton::new("review-back", "", self.tr("gl-back-selection"))
                                .build(
                                    IconButtonStyle::Surface,
                                    IconButtonDensity::Regular,
                                    cx,
                                    |this, _, cx| {
                                        this.duplicate_review.confirm(false);
                                        cx.notify();
                                    },
                                ),
                        ),
                );
        } else if !busy {
            let can_relocate = review.can_relocate();
            decisions = decisions.child(
                panel_toolbar()
                    .flex_wrap()
                    .when(can_relocate, |view| {
                        view.child(
                            IconButton::new(
                                "review-relocate",
                                "󰁔",
                                self.tr("gl-review-relocation"),
                            )
                            .build(
                                IconButtonStyle::Surface,
                                IconButtonDensity::Regular,
                                cx,
                                |this, _, cx| {
                                    if this.duplicate_review.confirm(true) {
                                        cx.notify();
                                    }
                                },
                            ),
                        )
                    })
                    .when(review.members_current && review.target.is_some(), |view| {
                        view.child(button(
                            "review-independent",
                            self.tr("gl-keep-independent"),
                            cx,
                            |this, _, cx| this.submit_duplicate_action(true, cx),
                        ))
                    }),
            );
        }
        if let Some(task) = review.busy {
            decisions = decisions.child(status_message(
                "duplicate-review-progress",
                theme,
                match task {
                    Busy::Starting => self.tr("gl-verification-starting"),
                    Busy::Relocating(_) => self.tr("gl-verification-running"),
                    Busy::Cancelling(_) => self.tr("gl-verification-cancelling"),
                    Busy::Keeping => self.tr("gl-independent-saving"),
                },
                StatusKind::Info,
            ));
            if matches!(task, Busy::Relocating(_)) {
                decisions = decisions.child(
                    IconButton::new(
                        "review-cancel-verification",
                        "",
                        self.tr("gl-cancel-verification"),
                    )
                    .build(
                        IconButtonStyle::Surface,
                        IconButtonDensity::Regular,
                        cx,
                        |this, _, cx| this.cancel_review_verification(cx),
                    )
                    .self_start(),
                );
            }
        }
        if let Some(feedback) = review.visible_feedback() {
            let (message, kind) = match feedback {
                ReviewFeedback::Text(message, kind) => (message.clone(), *kind),
                ReviewFeedback::Localized(key, kind) => (self.context.i18n.text(key).into(), *kind),
                ReviewFeedback::ReadFailed(error) => (
                    self.context.i18n.format(
                        "gl-verification-read-failed",
                        &[("error", error.as_str().into())],
                    ),
                    StatusKind::Error,
                ),
            };
            decisions = decisions.child(status_message(
                "duplicate-review-feedback",
                theme,
                message,
                kind,
            ));
        }
        surface.child(
            rivu_ui::Dialog::card(theme)
                .id("duplicate-review-card")
                .w(relative(0.94))
                .h(rems(40.))
                .max_h((window.viewport_size().height - px(32.)).max(px(0.)))
                .min_w_0()
                .min_h_0()
                .p_3()
                .gap_2()
                .overflow_hidden()
                .child(
                    rivu_ui::panel_heading_row(
                        rivu_ui::list_panel_header(
                            theme,
                            self.tr("gl-same-files-title"),
                            self.tr("gl-same-files-note"),
                        ),
                        rivu_ui::panel_header_actions()
                            .child(
                                IconButton::new(
                                    "review-refresh",
                                    "󰑐",
                                    self.tr("gl-refresh-groups"),
                                )
                                .enabled(!busy)
                                .build(
                                    IconButtonStyle::Quiet,
                                    IconButtonDensity::Regular,
                                    cx,
                                    |this, _, cx| {
                                        if this.duplicate_review.reset(
                                            this.state.query_revisions(None),
                                            cx.background_executor().now(),
                                        ) {
                                            this.start_duplicate_groups(cx);
                                            cx.notify();
                                        }
                                    },
                                ),
                            )
                            .child(
                                IconButton::new("review-close", "", self.tr("gl-close-review"))
                                    .build(
                                        IconButtonStyle::Quiet,
                                        IconButtonDensity::Regular,
                                        cx,
                                        |this, _, cx| this.dismiss(cx),
                                    ),
                            ),
                    )
                    .items_start()
                    .flex_shrink_0(),
                )
                .child(
                    row()
                        .flex_1()
                        .min_h_0()
                        .items_stretch()
                        .child(
                            column()
                                .w(relative(0.30))
                                .min_w_0()
                                .min_h_0()
                                .gap_2()
                                .child(
                                    caption(theme, self.tr("gl-same-content-groups"))
                                        .flex_shrink_0(),
                                )
                                .child(
                                    column()
                                        .id("duplicate-groups-scroll")
                                        .flex_1()
                                        .min_h_0()
                                        .overflow_y_scroll()
                                        .child(groups),
                                )
                                .child(group_pager),
                        )
                        .child(
                            column()
                                .flex_1()
                                .min_w_0()
                                .min_h_0()
                                .gap_2()
                                .child(caption(theme, self.tr("gl-file-roles")).flex_shrink_0())
                                .child(
                                    column()
                                        .id("duplicate-members-scroll")
                                        .flex_1()
                                        .min_w_0()
                                        .min_h_0()
                                        .overflow_y_scroll()
                                        .child(members),
                                )
                                .when(review.fingerprint.is_some(), |pane| {
                                    pane.child(self.review_pager(
                                        false,
                                        review.members_offset,
                                        if members_visible {
                                            review.members_total
                                        } else {
                                            0
                                        },
                                        MEMBER_PAGE,
                                        busy || review.members_loading || review.confirming,
                                        cx,
                                    ))
                                }),
                        ),
                )
                .child(
                    column()
                        .id("review-decisions")
                        .flex_shrink_0()
                        .max_h((window.rem_size() * 14.).min(window.viewport_size().height * 0.35))
                        .overflow_y_scroll()
                        .child(decisions.flex_shrink_0()),
                )
                .child(caption(theme, self.tr("gl-cached-hash-note")).flex_shrink_0()),
        )
    }

    fn review_pager(
        &self,
        groups: bool,
        offset: usize,
        total: usize,
        size: usize,
        disabled: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = rivu_ui::theme::palette(cx);
        let epoch = self.duplicate_review.epoch;
        let generation = if groups {
            self.duplicate_review.groups_projection.generation()
        } else {
            self.duplicate_review.members_projection.generation()
        };
        let heading = caption(
            theme,
            self.context.i18n.format(
                "gl-page-range",
                &[
                    ("start", (if total == 0 { 0 } else { offset + 1 }).into()),
                    ("end", ((offset + size).min(total)).into()),
                    ("total", (total).into()),
                ],
            ),
        )
        .min_w_0()
        .truncate();
        let mut pager = rivu_ui::panel_header_actions();
        for (next, icon, hint, previous) in [
            (
                offset.saturating_sub(size),
                "󰁍",
                self.tr("gl-previous-page"),
                true,
            ),
            (offset + size, "󰁔", self.tr("gl-next-page"), false),
        ] {
            let enabled = !disabled && (if previous { offset > 0 } else { next < total });
            pager = pager.child(
                IconButton::new(
                    (
                        if groups {
                            "review-group-page"
                        } else {
                            "review-member-page"
                        },
                        next,
                    ),
                    icon,
                    hint,
                )
                .enabled(enabled)
                .build(
                    IconButtonStyle::Surface,
                    IconButtonDensity::Regular,
                    cx,
                    move |this, _, cx| {
                        this.refresh_snapshot(cx);
                        if !enabled
                            || !this.duplicate_review.change_page(
                                groups,
                                epoch,
                                generation,
                                next,
                                this.state.query_revisions(None),
                                cx.background_executor().now(),
                            )
                        {
                            return;
                        }
                        if groups {
                            this.start_duplicate_groups(cx);
                        } else {
                            this.start_duplicate_members(cx);
                        }
                        cx.notify();
                    },
                ),
            );
        }
        rivu_ui::panel_heading_row(heading, pager)
    }
}

fn selectable_source(member: &Member) -> bool {
    member.value.track.missing && member.exists == Some(false) && !member.value.independent
}

fn selectable_target(member: &Member) -> bool {
    !member.value.track.missing && member.exists == Some(true) && !member.value.independent
}

fn member_existence(members: &[DuplicateMember]) -> Vec<Option<bool>> {
    members
        .iter()
        .map(|member| match std::fs::metadata(&member.track.path) {
            Ok(metadata) if metadata.is_file() => Some(true),
            Ok(_) => None,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
            Err(_) => None,
        })
        .collect()
}

fn has_target_state(member: &DuplicateMember) -> bool {
    member.track.decoder_hint != DecoderHint::Auto
        || member.track.favorite
        || member.track.play_count != 0
        || member.track.last_played.is_some()
        || member.playlist_references != 0
        || member.queue_references != 0
}

#[cfg(test)]
mod tests;
