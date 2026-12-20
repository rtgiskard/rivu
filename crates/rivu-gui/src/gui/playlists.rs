//! Playlist feature state, subscriptions and shell integration.
mod actions;
mod catalog;
mod editor;
mod entries;
mod model;
mod panel;
mod queries;
mod selection;
mod transfer;
use model::requests::{self, ViewRequestKind};
pub(super) use rivu_presentation::collections::PlaylistNameAction;
pub(super) use selection::EntryCommit;

use super::{
    ListFocus,
    components::track::{TrackMarker, TrackText, favorite_button, row_text, track_list_row},
    list_interaction::{LibraryDrag, ListDrag},
};
use gpui::{AnyElement, Context, Div, SharedString, Window, div, prelude::*, rgb};
use rivu_protocol::model::Command;

use crate::gui::list_interaction::TrackSource;
use crate::gui::{
    BrowserFocus,
    components::search::{SearchScope, new_search, set_search_counts},
    coordination::manual_actions::ManualIntentId,
    feature::FeatureContext,
};
use crate::projection::GuiSnapshot;
use gpui::{App, Entity, EventEmitter, FocusHandle, Focusable, Subscription};
use rivu_ui::loading::LoadingText;
use rivu_ui::refresh::RefreshWake;
use rivu_ui::{
    FocusScope, IconButton, IconButtonDensity, IconButtonGroup, IconButtonStyle, StatusKind,
    VirtualList, caption, column, danger_control, hover_actions,
    input::{Input, InputEvent},
    list_panel_header, list_row, list_row_height, list_viewport, panel_header,
    panel_header_actions, panel_heading_row, panel_surface, row,
    search::{SearchEvent, SearchField},
    status_message,
};
use std::{cell::RefCell, rc::Rc, sync::Arc};

#[derive(Clone, Copy)]
pub(in crate::gui) enum PlaylistSelectionRequest {
    Entry {
        id: i64,
        index: usize,
        shift: bool,
        multi: bool,
    },
    Navigate {
        down: bool,
        shift: bool,
        multi: bool,
    },
    Edge {
        last: bool,
    },
    All,
}

pub(in crate::gui) enum PlaylistEvent {
    Selection(PlaylistSelectionRequest),
    Ready(ManualIntentId, RefCell<Option<selection::EntryCommit>>),
    Failed(ManualIntentId),
    InvalidateManualIntent,
    SearchChanged,
    Metadata(i64),
    Focus(Option<BrowserFocus>),
    FocusName,
    ClearMenus,
    CancelInteraction,
    QueueReplace(RefCell<Option<crate::gui::coordination::queue_replace::QueueReplacement>>),
    AppendPlaylist {
        id: i64,
        revision: u64,
    },
    ResolveLibrary(
        RefCell<Option<Vec<crate::gui::library::LibraryNode>>>,
        crate::gui::DragDestination,
    ),
    Transfer(
        RefCell<Option<crate::gui::list_interaction::TrackSource>>,
        crate::gui::DragDestination,
    ),
    ContentMenu(RefCell<Option<Box<PlaylistContentMenu>>>),
    Error(String),
}

pub(in crate::gui) struct PlaylistContentMenu {
    pub(in crate::gui) request: crate::gui::ContentMenuRequest,
    pub(in crate::gui) guard: crate::gui::list_interaction::ContentGuard,
    pub(in crate::gui) remove: Option<Command>,
}

pub(in crate::gui) struct Playlists {
    context: FeatureContext,
    state: Rc<GuiSnapshot>,
    i18n: Arc<rivu_presentation::i18n::Localizer>,
    browser: model::PlaylistModel,
    playlist_search: Entity<SearchField>,
    playlist_entries_search: Entity<SearchField>,
    name_input: Entity<Input>,
    playlist_editor: Option<editor::PlaylistEditor>,
    playlist_action: Option<PlaylistAction>,
    loading_text: LoadingText<ViewRequestKind>,
    refresh_wake: RefreshWake,
    intent: Option<ManualIntentId>,
    window_visible: bool,
    panel_visible: bool,
    menu_catalog_demand: bool,
    library_selection_pending: bool,
    focused: bool,
    layout_focus: FocusHandle,
    menu_scope: Option<FocusScope>,
    dialog_scope: Option<FocusScope>,
    _subscriptions: Vec<Subscription>,
}
impl EventEmitter<PlaylistEvent> for Playlists {}

impl Playlists {
    pub(in crate::gui) fn new(context: FeatureContext, cx: &mut Context<Self>) -> Self {
        let i18n = context.i18n.clone();
        let state = context.snapshot();
        let playlist_search = cx.new(|cx| new_search(&i18n, SearchScope::PlaylistNames, cx));
        let playlist_entries_search = cx.new(|cx| new_search(&i18n, SearchScope::Tracks, cx));
        let name_input = cx.new(|cx| {
            Input::new(
                i18n.text("shell-playlist-name").to_owned(),
                "",
                i18n.text("shell-playlist-name").to_owned(),
                cx,
            )
        });
        let subscriptions = vec![
            cx.subscribe(&playlist_search, |this, _, event, cx| {
                let SearchEvent::Changed(query) = event;
                this.apply_playlist_search(query.clone(), cx);
            }),
            cx.subscribe(&playlist_entries_search, |this, _, event, cx| {
                let SearchEvent::Changed(query) = event;
                this.apply_playlist_entries_search(query.clone(), cx);
            }),
            cx.subscribe(&name_input, |this, _, event, cx| {
                if matches!(event, InputEvent::Submit) {
                    this.submit_playlist_name(cx);
                }
                if matches!(event, InputEvent::Changed { .. }) {
                    if let Some(editor) = this.playlist_editor.as_mut() {
                        editor.error = None;
                    }
                    cx.notify();
                }
            }),
        ];
        let mut browser = model::PlaylistModel::default();
        browser.configure_page_size(state.system.config.query_batch_size as usize);
        Self {
            context,
            state,
            i18n,
            browser,
            playlist_search,
            playlist_entries_search,
            name_input,
            playlist_editor: None,
            playlist_action: None,
            loading_text: LoadingText::new(std::time::Duration::from_millis(150)),
            refresh_wake: RefreshWake::default(),
            intent: None,
            window_visible: true,
            panel_visible: false,
            menu_catalog_demand: false,
            library_selection_pending: false,
            focused: false,
            layout_focus: cx.focus_handle(),
            menu_scope: None,
            dialog_scope: None,
            _subscriptions: subscriptions,
        }
    }

    pub(in crate::gui) fn reconcile(&mut self, state: Rc<GuiSnapshot>, cx: &mut Context<Self>) {
        self.schedule_refresh_wake(cx);
        if Rc::ptr_eq(&self.state, &state) {
            return;
        }
        let changes = self
            .browser
            .playlists()
            .refresh_changes(&self.state.library, &state.library);
        let selected = self.browser.playlists().selected();
        let changed = changes.summaries
            || changes.entries
            || self.state.system.config.query_batch_size != state.system.config.query_batch_size
            || self.state.library.playlist_total != state.library.playlist_total
            || self.state.current_track().is_some() != state.current_track().is_some()
            || self.state.system.scanning != state.system.scanning
            || self.state.system.scan_owner != state.system.scan_owner
            || self.state.system.scan_task_id != state.system.scan_task_id
            || self.state.system.scan_progress != state.system.scan_progress
            || self.state.system.scan_message != state.system.scan_message
            || self.state.system.shutting_down != state.system.shutting_down;
        self.browser
            .configure_page_size(state.system.config.query_batch_size as usize);
        self.browser.playlists.reconcile_selection();
        if self
            .browser
            .playlists()
            .selected()
            .is_some_and(|id| !state.library.playlist_entry_revisions.contains_key(&id))
        {
            self.browser.remove_playlist_selection();
        }
        self.state = state;
        let refresh_selection = self.browser.sync_entry_projection(
            self.state
                .query_revisions(self.browser.playlists().selected()),
        );
        self.browser
            .refresh_playlists(cx.background_executor().now(), changes);
        if changes.entries {
            let range = self.browser.playlists().entries().rows.visible();
            self.ensure_entry_range(range, cx);
        }
        if (refresh_selection || selected != self.browser.playlists().selected())
            && let Some(intent) = self.intent
        {
            self.fail_manual_intent(intent, cx);
        }
        if refresh_selection {
            self.dispatch_entry_reconcile(cx);
        }
        if changes.summaries && self.panel_demand("playlists") {
            self.request_playlist_selection(cx);
        }
        self.sync_loading(cx);
        self.schedule_refresh_wake(cx);
        if changed || refresh_selection || selected != self.browser.playlists().selected() {
            cx.notify();
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reconcile(self.context.snapshot(), cx);
    }
    fn schedule_refresh_wake(&mut self, cx: &mut Context<Self>) {
        RefreshWake::sync(
            self,
            cx,
            |this| &mut this.refresh_wake,
            |this| this.browser.playlists().refresh_deadline(),
            |this, now, _| this.browser.playlists.expire(now),
        );
    }
    fn tr(&self, id: &str) -> SharedString {
        self.context.tr(id)
    }
    fn report_error(&self, message: String, cx: &mut Context<Self>) {
        cx.emit(PlaylistEvent::Error(message));
    }
    fn send(&mut self, command: Command, cx: &mut Context<Self>) {
        if let Err(error) = self.context.handle().send(command) {
            self.report_error(format!("{error:#}"), cx);
        }
        self.refresh(cx);
        cx.notify();
    }
    pub(in crate::gui) fn set_visibility(
        &mut self,
        window_visible: bool,
        panel_visible: bool,
        menu_catalog_demand: bool,
        cx: &mut Context<Self>,
    ) {
        let changed = (
            self.window_visible,
            self.panel_visible,
            self.menu_catalog_demand,
        ) != (window_visible, panel_visible, menu_catalog_demand);
        self.window_visible = window_visible;
        self.panel_visible = panel_visible;
        self.menu_catalog_demand = menu_catalog_demand;
        if !self.playlist_view_demand(ViewRequestKind::Summaries) {
            self.browser
                .cancel_playlist_read(ViewRequestKind::Summaries);
        }
        if !self.panel_demand("playlists") {
            self.browser.cancel_playlist_read(ViewRequestKind::Entries);
            self.browser
                .cancel_playlist_read(ViewRequestKind::Selection);
        }
        self.sync_loading(cx);
        if changed && self.playlist_view_demand(ViewRequestKind::Summaries) {
            let visible = self.browser.playlists().summaries().rows.visible();
            self.ensure_playlist_range(visible, cx);
            if self.panel_demand("playlists") {
                self.request_playlist_selection(cx);
                let visible = self.browser.playlists().entries().rows.visible();
                self.ensure_entry_range(visible, cx);
            }
        }
    }
    fn panel_demand(&self, _: &str) -> bool {
        self.window_visible && self.panel_visible && !self.state.system.shutting_down
    }
    fn playlist_view_demand(&self, kind: ViewRequestKind) -> bool {
        self.panel_demand("playlists")
            || (kind == ViewRequestKind::Summaries
                && self.window_visible
                && self.menu_catalog_demand
                && !self.state.system.shutting_down)
    }
    fn sync_loading(&mut self, cx: &mut Context<Self>) {
        let visible = self.panel_demand("playlists");
        let browser = &self.browser;
        self.loading_text
            .retain(|kind, token| visible && browser.view_loading(*kind, token));
        self.loading_text
            .schedule(cx, |this| &mut this.loading_text);
    }
    pub(in crate::gui) fn set_shell_context(
        &mut self,
        focus: FocusHandle,
        menu_scope: Option<FocusScope>,
        dialog_scope: Option<FocusScope>,
        cx: &mut Context<Self>,
    ) {
        let changed = self.layout_focus != focus
            || self.menu_scope.as_ref().map(FocusScope::handle)
                != menu_scope.as_ref().map(FocusScope::handle)
            || self.dialog_scope.as_ref().map(FocusScope::handle)
                != dialog_scope.as_ref().map(FocusScope::handle);
        self.layout_focus = focus;
        self.menu_scope = menu_scope;
        self.dialog_scope = dialog_scope;
        if changed {
            cx.notify();
        }
    }
    pub(in crate::gui) fn set_transfer_state(
        &mut self,
        library_selection_pending: bool,
        cx: &mut Context<Self>,
    ) {
        if self.library_selection_pending != library_selection_pending {
            self.library_selection_pending = library_selection_pending;
            cx.notify();
        }
    }
    pub(in crate::gui) fn set_focused(&mut self, focused: bool, cx: &mut Context<Self>) {
        if self.focused != focused {
            self.focused = focused;
            cx.notify();
        }
    }
    pub(in crate::gui) fn cancel_window_reads(&mut self, cx: &mut Context<Self>) {
        self.browser.cancel_window_reads();
        self.loading_text.clear();
        cx.notify();
    }
    fn focus_layout(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.layout_focus.focus(window, cx);
        cx.emit(PlaylistEvent::Focus(None));
    }
    fn focus_list(&mut self, cx: &mut Context<Self>) {
        let changed = !self.focused
            || self.browser.focus() != Some(BrowserFocus::List(ListFocus::PlaylistTracks));
        self.focused = true;
        self.browser.focus_list(ListFocus::PlaylistTracks);
        if changed {
            cx.notify();
        }
        cx.emit(PlaylistEvent::Focus(Some(BrowserFocus::List(
            ListFocus::PlaylistTracks,
        ))));
    }
    fn focus_catalog(&mut self, cx: &mut Context<Self>) {
        let changed = !self.focused || self.browser.focus() != Some(BrowserFocus::Playlists);
        self.focused = true;
        self.browser.focus_playlists();
        if changed {
            cx.notify();
        }
        cx.emit(PlaylistEvent::Focus(Some(BrowserFocus::Playlists)));
    }
    fn menu_surface(&self, surface: gpui::Stateful<Div>) -> gpui::Stateful<Div> {
        if let Some(scope) = &self.menu_scope {
            scope.menu_surface(surface)
        } else {
            surface
        }
    }
    fn dialog_surface(&self, surface: gpui::Stateful<Div>) -> gpui::Stateful<Div> {
        if let Some(scope) = &self.dialog_scope {
            scope.surface(surface)
        } else {
            surface
        }
    }
    pub(in crate::gui) fn focus_name(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.name_input.read(cx).focus_handle(cx).focus(window, cx);
    }
    pub(in crate::gui) fn clear_action(&mut self, cx: &mut Context<Self>) {
        self.playlist_action = None;
        cx.notify();
    }
    pub(in crate::gui) fn input_focused(&self, window: &Window, cx: &App) -> bool {
        self.name_input.read(cx).is_focused(window)
            || self.playlist_search.read(cx).input_focused(window, cx)
            || self
                .playlist_entries_search
                .read(cx)
                .input_focused(window, cx)
    }
    pub(in crate::gui) fn focus_search(
        &mut self,
        entries: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let search = self.search_for_input(entries, window, cx);
        search.update(cx, |search, cx| search.focus(window, cx));
    }
    pub(in crate::gui) fn escape_search(
        &mut self,
        entries: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.search_for_input(entries, window, cx)
            .update(cx, |search, cx| search.escape(window, cx))
    }
    fn search_for_input(&self, entries: bool, window: &Window, cx: &App) -> &Entity<SearchField> {
        for search in [&self.playlist_search, &self.playlist_entries_search] {
            if search.read(cx).input_focused(window, cx) {
                return search;
            }
        }
        if entries && self.browser.playlists().selected().is_some() {
            &self.playlist_entries_search
        } else {
            &self.playlist_search
        }
    }
    pub(in crate::gui) fn cancel_selection(&mut self, cx: &mut Context<Self>) {
        let pending = self.intent.take().is_some();
        self.browser.playlist_selection_mut().cancel_manual();
        if pending {
            cx.notify();
        }
    }
    fn manual_intent_current(&self, intent: ManualIntentId) -> bool {
        self.intent == Some(intent)
    }
    fn fail_manual_intent(&mut self, intent: ManualIntentId, cx: &mut Context<Self>) {
        if self.intent == Some(intent) {
            self.intent = None;
            self.browser.playlist_selection_mut().cancel_manual();
            cx.emit(PlaylistEvent::Failed(intent));
        }
    }
    fn ready_entry_selection(
        &self,
        intent: ManualIntentId,
        commit: selection::EntryCommit,
        cx: &mut Context<Self>,
    ) {
        cx.emit(PlaylistEvent::Ready(intent, RefCell::new(Some(commit))));
    }
    pub(in crate::gui) fn play_selection(&mut self, cx: &mut Context<Self>) {
        if self.browser.playlists().track_selection.ready()
            && let Some(row) = self.browser.playlists().track_selection.active
        {
            self.send(
                Command::Play {
                    track_id: row.track_id,
                },
                cx,
            );
        }
    }
    pub(in crate::gui) fn editor_open(&self) -> bool {
        self.playlist_editor.is_some()
    }
    pub(in crate::gui) fn action(&self) -> Option<&PlaylistAction> {
        self.playlist_action.as_ref()
    }
    pub(in crate::gui) fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.cancel_selection(cx);
        self.browser.remove_playlist_selection();
        self.schedule_refresh_wake(cx);
        cx.notify();
    }

    fn request_queue_replace(
        &self,
        replacement: crate::gui::coordination::queue_replace::QueueReplacement,
        cx: &mut Context<Self>,
    ) {
        cx.emit(PlaylistEvent::QueueReplace(RefCell::new(Some(replacement))));
    }
    fn open_object_menu(
        &self,
        request: crate::gui::ContentMenuRequest,
        guard: crate::gui::list_interaction::ContentGuard,
        remove: Option<Command>,
        cx: &mut Context<Self>,
    ) {
        cx.emit(PlaylistEvent::ContentMenu(RefCell::new(Some(Box::new(
            PlaylistContentMenu {
                request,
                guard,
                remove,
            },
        )))));
    }
}

pub(super) struct PlaylistDrag {
    i18n: std::sync::Arc<rivu_presentation::i18n::Localizer>,
    pub(super) playlist_id: i64,
    // GPUI keeps the original on_drag value; the constructor creates only its preview.
    entry_ids: std::cell::OnceCell<Vec<i64>>,
    pub(super) track_ids: std::cell::OnceCell<Vec<i64>>,
    pub(super) revision: u64,
    stamp: rivu_protocol::model::QueryStamp,
    entry_generation: u64,
}

#[derive(Clone)]
pub(super) struct PlaylistTarget {
    id: i64,
    name: String,
    focus: FocusHandle,
}

#[derive(Clone)]
pub(super) enum PlaylistAction {
    Menu(PlaylistTarget, gpui::Point<gpui::Pixels>),
    Delete(PlaylistTarget),
}

#[cfg(test)]
mod playlist_drag_tests {
    use super::PlaylistDrag;

    #[test]
    fn playlist_drop_rejects_empty_groups_and_selected_targets() {
        let drag = PlaylistDrag {
            i18n: std::sync::Arc::new(rivu_presentation::i18n::Localizer::new("en")),
            playlist_id: 8,
            entry_ids: std::cell::OnceCell::from(vec![7, 40, 2]),
            track_ids: std::cell::OnceCell::from(vec![9, 9, 3]),
            revision: 19,
            stamp: Default::default(),
            entry_generation: 4,
        };
        for target in [7, 40, 2] {
            assert!(drag.command(Some(target), false).is_none());
            assert!(drag.command(Some(target), true).is_none());
        }
        for after in [false, true] {
            assert!(matches!(
                drag.command(Some(99), after),
                Some(rivu_protocol::model::Command::MovePlaylistEntries {
                    playlist_id: 8,
                    entry_ids,
                    before_entry_id: Some(99),
                    after: actual_after,
                    expected_revision: 19,
                }) if entry_ids == [7, 40, 2] && actual_after == after
            ));
        }
        assert!(drag.targets_source(crate::gui::DragDestination::Playlist(8)));
        assert!(
            drag.targets_source(crate::gui::DragDestination::PlaylistAt {
                playlist_id: 8,
                index: 2,
                revision: 19,
            })
        );
        assert!(
            !drag.targets_source(crate::gui::DragDestination::PlaylistAt {
                playlist_id: 9,
                index: 2,
                revision: 19,
            })
        );
        assert!(!drag.targets_source(crate::gui::DragDestination::QueueAt {
            index: 2,
            structure_revision: 19,
        }));
        let empty = PlaylistDrag {
            entry_ids: Default::default(),
            ..drag
        };
        assert!(empty.command(None, false).is_none());
    }

    #[test]
    fn playlist_transfer_preserves_occurrences_and_rejects_invalid_sources_and_targets() {
        use crate::{
            gui::{DragDestination, list_interaction::ListDrag},
            projection::GuiSnapshot,
        };
        let drag = || PlaylistDrag {
            i18n: std::sync::Arc::new(rivu_presentation::i18n::Localizer::new("en")),
            playlist_id: 8,
            entry_ids: std::cell::OnceCell::from(vec![7, 40, 2]),
            track_ids: std::cell::OnceCell::from(vec![9, 9, 3]),
            revision: 19,
            stamp: Default::default(),
            entry_generation: 4,
        };
        let mut state = GuiSnapshot::default();
        state.queue.revision = 5;
        state.queue.structure_revision = 6;
        std::sync::Arc::make_mut(&mut state.library.playlist_entry_revisions).insert(8, 19);
        std::sync::Arc::make_mut(&mut state.library.playlist_entry_revisions).insert(9, 20);
        let pending = PlaylistDrag {
            track_ids: Default::default(),
            ..drag()
        };
        assert!(!ListDrag::Playlist(pending).can_transfer(&state, DragDestination::Queue));
        let empty = PlaylistDrag {
            track_ids: std::cell::OnceCell::from(Vec::new()),
            ..drag()
        };
        assert!(!ListDrag::Playlist(empty).can_transfer(&state, DragDestination::Queue));
        let drag = ListDrag::Playlist(drag());
        assert_eq!(drag.track_ids(), [9, 9, 3]);
        assert!(drag.can_transfer(&state, DragDestination::Queue));
        assert!(drag.can_transfer(
            &state,
            DragDestination::PlaylistAt {
                playlist_id: 9,
                index: 1,
                revision: 20
            }
        ));
        // Same-source drops belong to the owner's occurrence reorder, never copy transfer.
        assert!(!drag.can_transfer(&state, DragDestination::Playlist(8)));
        assert!(!drag.can_transfer(
            &state,
            DragDestination::PlaylistAt {
                playlist_id: 8,
                index: 1,
                revision: 19
            }
        ));
        assert!(!drag.can_transfer(
            &state,
            DragDestination::QueueAt {
                index: 1,
                structure_revision: 5
            }
        ));
        assert!(drag.can_transfer(
            &state,
            DragDestination::QueueAt {
                index: 1,
                structure_revision: 6
            }
        ));
        assert!(!drag.can_transfer(
            &state,
            DragDestination::PlaylistAt {
                playlist_id: 9,
                index: 1,
                revision: 19
            }
        ));
        std::sync::Arc::make_mut(&mut state.library.playlist_entry_revisions).insert(8, 21);
        assert!(!drag.can_transfer(&state, DragDestination::Queue));
        std::sync::Arc::make_mut(&mut state.library.playlist_entry_revisions).remove(&8);
        assert!(!drag.can_transfer(&state, DragDestination::Queue));
    }
}

#[cfg(test)]
mod content_menu_keyboard_tests;
#[cfg(test)]
mod test_support;
