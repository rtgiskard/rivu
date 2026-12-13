//! Terminal snapshot reconciliation, active UI state and transient notices.
mod input;
mod navigation;
mod pages;
mod queries;
mod reorder;
mod view;

pub(super) use input::{KeyAction, PlaylistName, PlaylistNamePhase, resolve_key};
pub(super) use navigation::SearchState;
use pages::QueueLocator;
pub(super) use pages::{LibraryPage, LibraryTree, PlaylistDetail, QueuePage, RecentTracks};
use queries::ReadCoordinator;
pub(super) use view::{DetailState, Details, TopTab, View};

use super::{
    paged::{ContainerIdentity, PagedList},
    worker::{QueryRequest, QueryResult, ReadDemand, ReadKind, ReadSpec},
};
use crate::projection::TuiSnapshot;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::ListState;
use reorder::Reorder;
use rivu_presentation::{
    i18n::Localizer,
    keyboard::{self, Action, Context as KeyboardContext, Modifiers},
    navigation::confirm_queue_replace,
};

use rivu_protocol::{
    model::{
        Command, DirectoryRow, HistoryEntry, LibraryRow, PlaylistEntryRow, PlaylistSummary, Query,
        QueueIdentity, QueueRow,
    },
    response::{QueryError, ViewResponse},
};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

pub(super) struct TuiState {
    pub(super) snapshot: TuiSnapshot,
    pub(super) ui: UiState,
}

impl TuiState {
    pub(super) fn new(snapshot: TuiSnapshot, i18n: Arc<Localizer>) -> Self {
        let mut ui = UiState::new(i18n);
        ui.queue.total = snapshot.queue.total;
        ui.queue.loaded = true;
        ui.queue
            .selection
            .select((snapshot.queue.total != 0).then_some(0));
        Self { snapshot, ui }
    }

    pub(super) fn apply_snapshot(&mut self, next: TuiSnapshot) {
        self.ui.sync_reorder(&next);
        let page_size_changed =
            self.snapshot.configuration.query_batch_size != next.configuration.query_batch_size;
        let list_visible = !self.ui.details_active && !self.ui.show_help;
        let queue_active = matches!(self.ui.view, View::Queue);
        let queue_filter = if queue_active {
            self.ui.search.applied_query.as_str()
        } else {
            ""
        };
        self.ui.queue.sync_snapshot(
            &self.snapshot,
            &next,
            queue_filter,
            page_size_changed,
            list_visible && queue_active,
        );
        let was_playlist_detail = matches!(self.ui.view, View::PlaylistDetail { .. });
        self.ui.view.sync_snapshot(
            &self.snapshot,
            &next,
            page_size_changed,
            &self.ui.search.applied_query,
            list_visible,
        );
        if was_playlist_detail && matches!(self.ui.view, View::Playlists(_)) {
            self.ui.clear_search(&next);
        }
        for view in [
            &mut self.ui.cached_library,
            &mut self.ui.cached_playlists,
            &mut self.ui.cached_recent,
        ]
        .into_iter()
        .flatten()
        {
            view.sync_snapshot(&self.snapshot, &next, page_size_changed, "", false);
        }
        self.ui.sync_details(&next);
        if let Some(message) = snapshot_message(&self.snapshot, &next, &self.ui.i18n) {
            self.ui.set_notice(message, NoticeKind::Success);
        }
        self.snapshot = next;
        if self
            .ui
            .queue_replace
            .as_ref()
            .is_some_and(|pending| !pending.valid(&self.ui, &self.snapshot))
        {
            self.ui.queue_replace = None;
            self.ui.mark_local_change();
        }
        self.ui.reconcile_read(&self.snapshot);
    }
}

fn snapshot_message(
    previous: &TuiSnapshot,
    next: &TuiSnapshot,
    i18n: &Localizer,
) -> Option<String> {
    match next.queue.total.cmp(&previous.queue.total) {
        std::cmp::Ordering::Greater => Some(i18n.text("terminal-queue-added").into()),
        std::cmp::Ordering::Less => Some(i18n.text("terminal-queue-removed").into()),
        std::cmp::Ordering::Equal => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NoticeKind {
    Success,
    Warning,
    Error,
}

pub(super) struct Notice {
    pub(super) text: String,
    pub(super) kind: NoticeKind,
    pub(super) expires_at: Instant,
}

pub(super) struct QueueReplaceConfirmation {
    playlist_id: i64,
    queue_structure_revision: u64,
    playlist_revision: Option<u64>,
    pub(super) prompt: String,
}

impl QueueReplaceConfirmation {
    fn valid(&self, ui: &UiState, state: &TuiSnapshot) -> bool {
        confirm_queue_replace(&state.configuration, &state.queue)
            && state.queue.structure_revision == self.queue_structure_revision
            && state
                .library
                .playlist_entry_revisions
                .get(&self.playlist_id)
                .copied()
                == self.playlist_revision
            && matches!(&ui.view, View::Playlists(rows)
                if rows.selected().is_some_and(|row| row.id == self.playlist_id))
            && !ui.search.editing
            && !ui.show_help
            && !ui.details_active
            && ui.command_input.is_none()
    }
}

pub(super) struct UiState {
    pub(super) i18n: Arc<Localizer>,
    pub(super) view: View,
    pub(super) search: SearchState,
    pub(super) command_input: Option<String>,
    pub(super) playlist_name: Option<PlaylistName>,
    // Each slot owns only its tab's view; switching moves bounded page caches.
    pub(super) cached_library: Option<View>,
    pub(super) cached_playlists: Option<View>,
    pub(super) cached_recent: Option<View>,
    pub(super) queue: QueuePage,
    pub(super) show_help: bool,
    pub(super) help_max_scroll: usize,
    pub(super) help_scroll: usize,
    pub(super) help_layout: Option<super::render::HelpLayout>,
    pub(super) message: Option<Notice>,
    pub(super) queue_replace: Option<QueueReplaceConfirmation>,
    reorder: Option<Reorder>,
    // Started only after the initial IPC snapshot; None is permanently dismissed.
    pub(super) startup_hint_deadline: Option<Instant>,
    pub(super) details: Details,
    pub(super) details_active: bool,
    pub(super) reads: ReadCoordinator,
    pub(super) local_revision: u64,
    // Keyboard PageUp/PageDown distance follows the terminal viewport, not query limits.
    pub(super) page_size: usize,
    pub(super) page_layout: super::render::PageLayout,
}
impl UiState {
    pub(super) fn new(i18n: Arc<Localizer>) -> Self {
        Self {
            i18n,
            view: View::default(),
            search: SearchState::default(),
            command_input: None,
            playlist_name: None,
            cached_library: None,
            cached_playlists: None,
            cached_recent: None,
            queue: QueuePage::default(),
            show_help: false,
            help_max_scroll: 0,
            help_scroll: 0,
            help_layout: None,
            message: None,
            queue_replace: None,
            reorder: None,
            startup_hint_deadline: Some(Instant::now() + Duration::from_secs(4)),
            details: Details::default(),
            details_active: false,
            reads: ReadCoordinator::default(),
            local_revision: 0,
            page_size: 0,
            page_layout: Default::default(),
        }
    }

    fn mark_local_change(&mut self) {
        self.local_revision = self.local_revision.wrapping_add(1);
    }

    pub(super) fn set_notice(&mut self, text: String, kind: NoticeKind) {
        self.startup_hint_deadline = None;
        // Keep actionable failures visible when an unrelated playback update arrives.
        if kind == NoticeKind::Success
            && self.message.as_ref().is_some_and(|notice| {
                notice.kind != NoticeKind::Success && Instant::now() < notice.expires_at
            })
        {
            return;
        }
        self.message = Some(Notice {
            text,
            kind,
            expires_at: Instant::now() + Duration::from_secs(6),
        });
        self.mark_local_change();
    }

    pub(super) fn refresh_deadline(&self) -> Option<Instant> {
        if self.details_active {
            self.details.refresh_deadline()
        } else if self.show_help {
            None
        } else if matches!(self.view, View::Queue) {
            self.queue.refresh_deadline()
        } else {
            self.view.refresh_deadline()
        }
    }

    pub(super) fn expire_refresh(&mut self, now: Instant) -> bool {
        for view in [
            &mut self.cached_library,
            &mut self.cached_playlists,
            &mut self.cached_recent,
        ]
        .into_iter()
        .flatten()
        {
            view.discard_refresh();
        }
        if !self.details_active {
            self.details.retained = None;
            self.details.retention.clear();
        }
        let changed = if self.details_active || self.show_help {
            self.view.discard_refresh();
            self.queue.discard_refresh();
            self.details.expire_refresh(now)
        } else if matches!(self.view, View::Queue) {
            self.queue.expire_refresh(now)
        } else {
            self.queue.discard_refresh();
            self.view.expire_refresh(now)
        };
        if changed {
            self.mark_local_change();
        }
        changed
    }

    pub(super) fn expire_message(&mut self) -> bool {
        if self
            .message
            .as_ref()
            .is_some_and(|notice| Instant::now() >= notice.expires_at)
        {
            self.message = None;
            return true;
        }
        false
    }

    pub(super) fn expire_startup_hint(&mut self, now: Instant) -> bool {
        if self
            .startup_hint_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.startup_hint_deadline = None;
            return true;
        }
        false
    }
}

#[cfg(test)]
impl Default for UiState {
    fn default() -> Self {
        Self::new(Arc::new(Localizer::for_terminal("en")))
    }
}

#[cfg(test)]
mod search_tests;

#[cfg(test)]
pub(super) mod tests;
