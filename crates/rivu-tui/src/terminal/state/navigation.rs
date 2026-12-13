use super::*;

#[derive(Default)]
pub(in crate::terminal) struct SearchState {
    pub(in crate::terminal) query: String,
    pub(in crate::terminal) applied_query: String,
    pub(in crate::terminal) editing: bool,
    pub(in crate::terminal) active: bool,
}

impl LibraryTree {
    pub(super) fn other_action(&mut self, action: Action) -> Option<KeyAction> {
        if action == Action::EnqueueCollection {
            let (directories, other_tracks) = if self.other_tracks {
                (Vec::new(), true)
            } else {
                match self.entries.selected() {
                    Some(DirectoryRow::OtherTracks) => (Vec::new(), true),
                    Some(DirectoryRow::Directory { path }) => (vec![path.clone()], false),
                    _ => return Some(KeyAction::Ignored),
                }
            };
            return Some(KeyAction::Command(Command::EnqueueSources {
                directories,
                track_ids: Vec::new(),
                other_tracks,
            }));
        }
        if matches!(
            action,
            Action::CheckOtherTracks | Action::ForceCheckOtherTracks
        ) {
            return Some(KeyAction::Command(Command::CheckOtherTracks {
                force: action == Action::ForceCheckOtherTracks,
            }));
        }
        match action {
            Action::FilterFavorites => {
                self.favorite = if self.favorite.is_some() {
                    None
                } else {
                    Some(true)
                };
            }
            Action::FilterMissing => {
                self.missing = if self.missing.is_some() {
                    None
                } else {
                    Some(true)
                };
            }
            Action::CycleSort => {
                self.sort = match self.sort {
                    rivu_protocol::model::LibrarySort::Id => {
                        rivu_protocol::model::LibrarySort::Album
                    }
                    rivu_protocol::model::LibrarySort::Album => {
                        rivu_protocol::model::LibrarySort::MostPlayed
                    }
                    rivu_protocol::model::LibrarySort::MostPlayed => {
                        rivu_protocol::model::LibrarySort::Id
                    }
                };
            }
            _ => return None,
        }
        self.preserve_track();
        let selection = std::mem::take(&mut self.entries.selection);
        let viewport_rows = self.entries.viewport_rows;
        self.entries = PagedList {
            selection,
            viewport_rows,
            ..PagedList::default()
        };
        Some(KeyAction::Ignored)
    }
}

impl UiState {
    pub(in crate::terminal) fn open_search(&mut self) {
        self.search.active = true;
        self.search.editing = true;
        self.search.query.clone_from(&self.search.applied_query);
        self.mark_local_change();
    }

    fn refilter_results(&mut self, state: &TuiSnapshot) {
        self.view
            .refilter(&mut self.queue, state, &self.search.applied_query);
        self.reconcile_read(state);
    }

    pub(super) fn clear_search(&mut self, state: &TuiSnapshot) {
        if !self.search.active {
            return;
        }
        let had_query = !self.search.applied_query.is_empty();
        self.search = SearchState::default();
        if let View::LibraryResults(rows) = &self.view {
            // A global track result is not a root directory/OtherTracks row.
            // Returning to Tree therefore has no reachable matching identity.
            let mut tree = LibraryTree::new(&state.configuration.library_roots);
            tree.entries.viewport_rows = rows.viewport_rows;
            self.view = View::Tree(tree);
        }
        if had_query {
            self.refilter_results(state);
        }
        self.mark_local_change();
    }

    pub(super) fn submit_search(&mut self, state: &TuiSnapshot) {
        let query = self.search.query.trim();
        let query_changed = self.search.applied_query != query;
        if query.is_empty() {
            self.clear_search(state);
            return;
        }
        if query_changed {
            self.search.applied_query.clear();
            self.search.applied_query.push_str(query);
        }
        self.search.editing = false;
        if let View::Tree(tree) = &self.view
            && !tree.other_tracks
            && tree.directory.as_os_str().is_empty()
        {
            self.view = View::LibraryResults(
                PagedList {
                    viewport_rows: tree.entries.viewport_rows,
                    ..PagedList::default()
                }
                .into(),
            );
        }
        if query_changed {
            self.refilter_results(state);
        }
        self.mark_local_change();
    }

    fn store_page(&mut self) {
        match std::mem::take(&mut self.view) {
            view @ View::Tree(_) => self.cached_library = Some(view),
            view @ View::Recent(_) => self.cached_recent = Some(view),
            view @ (View::Playlists(_) | View::PlaylistDetail { .. }) => {
                self.cached_playlists = Some(view);
            }
            View::Queue | View::LibraryResults(_) => {}
        }
    }

    pub(super) fn locate_now(&mut self, state: &TuiSnapshot) {
        let Some(id) = state
            .queue
            .current_id
            .filter(|_| state.playback.status != rivu_protocol::model::PlaybackStatus::Stopped)
        else {
            self.set_notice(
                self.i18n.text("terminal-now-unavailable").into(),
                NoticeKind::Warning,
            );
            return;
        };
        if !matches!(self.view, View::Queue) {
            self.clear_search(state);
            self.store_page();
        }
        self.reopen_view_queries();
        self.startup_hint_deadline = None;
        self.queue.locator = Some(QueueLocator::LocateNow(id));
    }

    pub(super) fn switch_tab(&mut self, backward: bool, state: &TuiSnapshot) {
        self.clear_search(state);
        let target = match (self.view.tab(), backward) {
            (TopTab::Queue, false) | (TopTab::Library, true) => TopTab::Playlists,
            (TopTab::Playlists, false) | (TopTab::Recent, true) => TopTab::Library,
            (TopTab::Library, false) | (TopTab::Queue, true) => TopTab::Recent,
            (TopTab::Recent, false) | (TopTab::Playlists, true) => TopTab::Queue,
        };
        self.store_page();
        self.view = match target {
            TopTab::Queue => View::Queue,
            TopTab::Playlists => self
                .cached_playlists
                .take()
                .unwrap_or_else(|| View::Playlists(PagedList::default())),
            TopTab::Library => self.cached_library.take().unwrap_or_else(|| {
                View::Tree(LibraryTree::new(&state.configuration.library_roots))
            }),
            TopTab::Recent => self.cached_recent.take().unwrap_or_else(|| {
                let mut recent = RecentTracks::default();
                recent.sync(state, "");
                View::Recent(recent)
            }),
        };
        self.startup_hint_deadline = None;
        self.reopen_view_queries();
        self.mark_local_change();
    }

    fn cancel_pending_lookup(&mut self) -> bool {
        // Navigation owns the current selection even while a locator is
        // pending. Cancel that intent, then apply the actual action below.
        let cancelled = match &mut self.view {
            View::Queue if self.queue.locator.is_some() => {
                self.queue.locator = None;
                self.queue.selected_id = None;
                if !self.queue.loaded {
                    self.queue.selection.select(Some(0));
                }
                true
            }
            View::LibraryResults(rows) if rows.anchor.is_some() => {
                rows.anchor = None;
                rows.selected_id = None;
                if !rows.loaded {
                    rows.selection.select(Some(0));
                }
                true
            }
            View::Tree(tree) if tree.anchor.is_some() || tree.entries.identity_lookup.is_some() => {
                tree.anchor = None;
                tree.selected_track_id = None;
                tree.entries.identity_lookup = None;
                if !tree.entries.loaded {
                    tree.entries.selection.select(Some(0));
                }
                true
            }
            View::PlaylistDetail { detail, .. } if detail.entry_anchor.is_some() => {
                detail.entry_anchor = None;
                detail.selected_entry_id = None;
                if !detail.entries.loaded {
                    detail.entries.selection.select(Some(0));
                }
                true
            }
            View::Playlists(rows) if rows.identity_lookup.is_some() => {
                rows.identity_lookup = None;
                if !rows.loaded {
                    rows.selection.select(Some(0));
                }
                true
            }
            _ => false,
        };
        if cancelled {
            self.cancel_query();
        }
        cancelled
    }

    fn navigate_rows(&mut self, action: Action) {
        let cancelled = matches!(
            action,
            Action::Up
                | Action::Down
                | Action::PageUp
                | Action::PageDown
                | Action::First
                | Action::Last
        ) && self.cancel_pending_lookup();
        let page_size = self.page_size;
        let moved = match &mut self.view {
            View::Recent(recent) => recent.entries.navigate_action(action, page_size),
            View::LibraryResults(results) => results.navigate(action, page_size),
            View::Tree(tree) => {
                let moved = tree.entries.navigate_action(action, page_size);
                if moved {
                    tree.anchor = None;
                    tree.selected_track_id = tree.selected_track();
                }
                moved
            }
            View::Playlists(rows) => rows.navigate_action(action, page_size),
            View::PlaylistDetail { detail, .. } => {
                let moved = detail.entries.navigate_action(action, page_size);
                if moved {
                    detail.entry_anchor = None;
                    detail.selected_entry_id = detail.entries.selected().map(|entry| entry.id);
                }
                moved
            }
            View::Queue => {
                let moved = self.queue.navigate_action(action, page_size);
                if moved {
                    self.queue.locator = None;
                    self.queue.selected_id = self.queue.selected().map(|row| row.id);
                }
                moved
            }
        };
        if moved || cancelled {
            if matches!(action, Action::First | Action::Last) {
                self.cancel_query();
            }
            self.mark_local_change();
        }
    }

    pub(super) fn view_action(&mut self, action: Action, state: &TuiSnapshot) -> KeyAction {
        match (&self.view, action) {
            (View::Queue, Action::Activate | Action::Remove) => {
                let Some(row) = self.queue.selected() else {
                    return KeyAction::Ignored;
                };
                return KeyAction::Command(if action == Action::Activate {
                    Command::PlayQueue { queue_id: row.id }
                } else {
                    Command::RemoveQueue { queue_id: row.id }
                });
            }
            (View::PlaylistDetail { detail, .. }, Action::Remove) => {
                if let Some(entry) = detail.entries.selected() {
                    return KeyAction::Command(Command::RemovePlaylistEntry { entry_id: entry.id });
                }
            }
            (View::Playlists(rows), Action::Activate) => {
                if let Some(playlist) = rows.selected() {
                    if !confirm_queue_replace(&state.configuration, &state.queue) {
                        return KeyAction::Command(Command::PlayPlaylist {
                            playlist_id: playlist.id,
                        });
                    }
                    self.queue_replace = Some(QueueReplaceConfirmation {
                        playlist_id: playlist.id,
                        queue_structure_revision: state.queue.structure_revision,
                        playlist_revision: state
                            .library
                            .playlist_entry_revisions
                            .get(&playlist.id)
                            .copied(),
                        prompt: self.i18n.format(
                            "terminal-confirm-queue-replace",
                            &[("name", playlist.name.as_str().into())],
                        ),
                    });
                    self.startup_hint_deadline = None;
                    self.mark_local_change();
                }
            }
            (View::Playlists(_), Action::Expand) => self.open_playlist(state),
            (View::PlaylistDetail { .. }, Action::Cancel | Action::Parent) => {
                self.close_playlist(state)
            }
            (View::Recent(_) | View::Playlists(_), Action::Cancel) => {
                if let View::Playlists(rows) = &mut self.view {
                    rows.navigate_action(action, self.page_size);
                }
                self.store_page();
                self.reopen_view_queries();
                self.mark_local_change();
            }
            (
                View::Tree(_),
                Action::Cancel | Action::Parent | Action::Activate | Action::Expand,
            ) => return self.tree_action(action, state),
            (_, Action::Activate) => {
                if let Some(track_id) = self.selected_track() {
                    return KeyAction::Command(Command::Play { track_id });
                }
            }
            _ => self.navigate_rows(action),
        }
        KeyAction::Ignored
    }

    pub(super) fn selected_track(&self) -> Option<i64> {
        match &self.view {
            View::Queue => self.queue.selected().map(|row| row.track.id),
            View::Recent(recent) => recent.selected().map(|entry| entry.track_id),
            View::LibraryResults(results) => results.selected().map(|track| track.id),
            View::PlaylistDetail { detail, .. } => {
                detail.entries.selected().map(|entry| entry.track_id)
            }
            View::Tree(tree) => tree.selected_track(),
            View::Playlists(_) => None,
        }
    }

    fn open_playlist(&mut self, state: &TuiSnapshot) {
        let View::Playlists(playlists) = &mut self.view else {
            return;
        };
        let Some(playlist) = playlists.selected() else {
            return;
        };
        let detail = PlaylistDetail {
            playlist_id: playlist.id,
            name: playlist.name.clone(),
            summary_dirty: false,
            failed_summary: None,
            entries: PagedList::default(),
            entry_anchor: None,
            selected_entry_id: None,
        };
        self.view = View::PlaylistDetail {
            playlists: (
                if self.search.active {
                    ListState::default()
                } else {
                    std::mem::take(&mut playlists.selection)
                },
                playlists.viewport_rows,
            ),
            detail,
        };
        self.clear_search(state);
        self.reopen_view_queries();
        self.mark_local_change();
    }

    fn close_playlist(&mut self, state: &TuiSnapshot) {
        let View::PlaylistDetail { playlists, .. } = std::mem::take(&mut self.view) else {
            unreachable!()
        };
        self.reopen_view_queries();
        self.view = View::Playlists(PagedList {
            selection: playlists.0,
            viewport_rows: playlists.1,
            ..PagedList::default()
        });
        self.clear_search(state);
        self.mark_local_change();
    }

    fn tree_action(&mut self, action: Action, state: &TuiSnapshot) -> KeyAction {
        let View::Tree(mut tree) = std::mem::take(&mut self.view) else {
            unreachable!()
        };
        let mut command = None;
        let mut close = false;
        let changed = match action {
            Action::Cancel | Action::Parent => {
                let changed = tree.parent();
                close = action == Action::Cancel && !changed;
                changed || close
            }
            _ => {
                let depth = tree.ancestors.len();
                if action == Action::Activate
                    || matches!(
                        tree.entries.selected(),
                        Some(DirectoryRow::Directory { .. } | DirectoryRow::OtherTracks)
                    )
                {
                    command = tree.activate();
                }
                let changed = tree.ancestors.len() != depth;
                if changed
                    && self.search.active
                    && let Some((_, selection, _)) = tree.ancestors.last_mut()
                {
                    *selection = ListState::default();
                }
                changed
            }
        };
        if changed {
            self.cancel_query();
        }
        self.view = if close {
            self.cached_library = Some(View::Tree(tree));
            View::Queue
        } else {
            View::Tree(tree)
        };
        if changed {
            if self.search.active {
                self.clear_search(state);
            }
            self.mark_local_change();
        }
        command.map_or(KeyAction::Ignored, KeyAction::Command)
    }
}
