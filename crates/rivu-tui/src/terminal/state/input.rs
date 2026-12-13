use super::*;

use rivu_presentation::collections::PlaylistNameAction;

pub(in crate::terminal) enum KeyAction {
    Quit,
    Shutdown,
    Search,
    Command(Command),
    SaveOrder(Command),
    WritePlaylistName(Command),
    Ignored,
}

pub(in crate::terminal) fn resolve_key(key: KeyEvent, context: KeyboardContext) -> Option<Action> {
    if key
        .modifiers
        .intersects(KeyModifiers::HYPER | KeyModifiers::META)
    {
        return None;
    }
    let modifiers = Modifiers {
        control: key.modifiers.contains(KeyModifiers::CONTROL),
        alt: key.modifiers.contains(KeyModifiers::ALT),
        shift: key.modifiers.contains(KeyModifiers::SHIFT) || key.code == KeyCode::BackTab,
        platform: key.modifiers.contains(KeyModifiers::SUPER),
        function: false,
    };
    let mut encoded = [0_u8; 4];
    let name = match key.code {
        KeyCode::Char(' ') => "space",
        KeyCode::Char(character) => character.encode_utf8(&mut encoded),
        KeyCode::Left => "left",
        KeyCode::Right => "right",
        KeyCode::Up => "up",
        KeyCode::Down => "down",
        KeyCode::Home => "home",
        KeyCode::End => "end",
        KeyCode::PageUp => "pageup",
        KeyCode::PageDown => "pagedown",
        KeyCode::Enter => "enter",
        KeyCode::Esc => "escape",
        KeyCode::Tab | KeyCode::BackTab => "tab",
        KeyCode::Backspace => "backspace",
        KeyCode::Delete => "delete",
        KeyCode::F(1) => "f1",
        _ => return None,
    };
    keyboard::resolve(name, modifiers, context)
}

pub(in crate::terminal) enum PlaylistNamePhase {
    Editing(Option<String>),
    Saving,
    Unknown,
}

pub(in crate::terminal) struct PlaylistName {
    target: Option<i64>,
    pub(in crate::terminal) text: String,
    pub(in crate::terminal) phase: PlaylistNamePhase,
}

impl PlaylistName {
    pub(in crate::terminal) fn label(&self) -> &'static str {
        if self.target.is_some() {
            ":rename "
        } else {
            ":save "
        }
    }
}

impl UiState {
    pub(in crate::terminal) fn keyboard_context(&self) -> KeyboardContext {
        if self.search.editing {
            return KeyboardContext::TuiSearchQuery;
        }
        match &self.view {
            View::Queue => KeyboardContext::TuiQueue,
            View::Recent(_) => KeyboardContext::TuiRecent,
            View::LibraryResults(_) => KeyboardContext::TuiSearchResults,
            View::Tree(tree) if tree.other_tracks => KeyboardContext::TuiOther,
            View::Tree(tree)
                if matches!(tree.entries.selected(), Some(DirectoryRow::OtherTracks)) =>
            {
                KeyboardContext::TuiOtherTarget
            }
            View::Tree(_) => KeyboardContext::TuiTree,
            View::Playlists(_) => KeyboardContext::TuiPlaylists,
            View::PlaylistDetail { .. } => KeyboardContext::TuiPlaylistTracks,
        }
    }

    fn open_playlist_name(&mut self, verb: &str, name: &str) -> KeyAction {
        let (target, initial) = match (verb, &self.view) {
            ("save", View::Queue) => (None, ""),
            ("rename", View::Playlists(rows)) => {
                let Some(row) = rows.selected() else {
                    self.set_notice(
                        self.i18n.text("terminal-rename-selection").into(),
                        NoticeKind::Warning,
                    );
                    return KeyAction::Ignored;
                };
                (Some(row.id), row.name.as_str())
            }
            _ => {
                let hint = if verb == "save" {
                    "terminal-command-save"
                } else {
                    "terminal-command-rename"
                };
                self.set_notice(self.i18n.text(hint).into(), NoticeKind::Warning);
                return KeyAction::Ignored;
            }
        };
        self.playlist_name = Some(PlaylistName {
            target,
            text: if name.is_empty() {
                initial.into()
            } else {
                name.into()
            },
            phase: PlaylistNamePhase::Editing(None),
        });
        if name.is_empty() {
            KeyAction::Ignored
        } else {
            self.submit_playlist_name()
        }
    }

    fn submit_playlist_name(&mut self) -> KeyAction {
        let draft = self.playlist_name.as_mut().unwrap();
        let action = match draft.target {
            Some(playlist_id) => PlaylistNameAction::Rename { playlist_id },
            None => PlaylistNameAction::SaveQueue,
        };
        let Some(command) = action.command(&draft.text) else {
            draft.phase = PlaylistNamePhase::Editing(Some(
                self.i18n.text("terminal-playlist-name-required").into(),
            ));
            return KeyAction::Ignored;
        };
        draft.phase = PlaylistNamePhase::Saving;
        KeyAction::WritePlaylistName(command)
    }

    pub(in crate::terminal) fn complete_playlist_name(&mut self, result: Result<(), String>) {
        let Some(draft) = self.playlist_name.as_mut() else {
            return;
        };
        match result {
            Ok(()) => {
                let key = if draft.target.is_some() {
                    "terminal-playlist-renamed"
                } else {
                    "terminal-playlist-saved"
                };
                self.playlist_name = None;
                self.set_notice(self.i18n.text(key).into(), NoticeKind::Success);
            }
            Err(error) => {
                draft.phase = PlaylistNamePhase::Editing(Some(error));
            }
        }
        self.mark_local_change();
    }

    pub(in crate::terminal) fn playlist_name_unknown(&mut self) {
        if let Some(draft) = &mut self.playlist_name {
            draft.phase = PlaylistNamePhase::Unknown;
            self.mark_local_change();
        }
    }

    fn playlist_name_key(&mut self, key: KeyEvent) -> KeyAction {
        let draft = self.playlist_name.as_ref().unwrap();
        if !matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT)
            || matches!(draft.phase, PlaylistNamePhase::Saving)
            || (matches!(draft.phase, PlaylistNamePhase::Unknown) && key.code != KeyCode::Esc)
        {
            return KeyAction::Ignored;
        }
        self.mark_local_change();
        let draft = self.playlist_name.as_mut().unwrap();
        match key.code {
            KeyCode::Esc => self.playlist_name = None,
            KeyCode::Enter => return self.submit_playlist_name(),
            KeyCode::Backspace => {
                draft.text.pop();
            }
            KeyCode::Char(c) if !c.is_control() && draft.text.len() + c.len_utf8() <= 256 => {
                draft.text.push(c)
            }
            _ => {}
        }
        KeyAction::Ignored
    }

    fn command_key(&mut self, key: KeyEvent, state: &TuiSnapshot) -> KeyAction {
        const MAX_COMMAND_BYTES: usize = 256;
        if key.modifiers.intersects(
            KeyModifiers::CONTROL
                | KeyModifiers::ALT
                | KeyModifiers::SUPER
                | KeyModifiers::HYPER
                | KeyModifiers::META,
        ) {
            return KeyAction::Ignored;
        }
        match key.code {
            KeyCode::Esc => self.command_input = None,
            KeyCode::Enter => {
                let input = self.command_input.take().unwrap_or_default();
                self.mark_local_change();
                let input = input.trim();
                let (verb, argument) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
                if matches!(verb, "save" | "rename") {
                    return self.open_playlist_name(verb, argument.trim());
                }
                if verb == "scan" {
                    let argument = argument.trim();
                    let paths = if argument.is_empty() {
                        state.configuration.library_roots.clone()
                    } else {
                        let path = PathBuf::from(argument);
                        if !path.is_absolute() {
                            self.set_notice(
                                self.i18n.text("terminal-scan-absolute-path").into(),
                                NoticeKind::Error,
                            );
                            return KeyAction::Ignored;
                        }
                        vec![path]
                    };
                    return KeyAction::Command(Command::Scan {
                        paths,
                        force: false,
                    });
                }
                return match input.trim() {
                    "" => KeyAction::Ignored,
                    "q" | "quit" => KeyAction::Quit,
                    "qa" | "qall" => KeyAction::Shutdown,
                    "now" => {
                        self.locate_now(state);
                        KeyAction::Ignored
                    }
                    "help" => {
                        self.show_help = true;
                        self.help_scroll = 0;
                        KeyAction::Ignored
                    }
                    command => {
                        self.set_notice(
                            format!("{}: {command}", self.i18n.text("terminal-command-unknown")),
                            NoticeKind::Error,
                        );
                        KeyAction::Ignored
                    }
                };
            }
            KeyCode::Backspace => {
                if let Some(input) = &mut self.command_input {
                    input.pop();
                }
            }
            KeyCode::Char(character) if !character.is_control() => {
                if let Some(input) = &mut self.command_input
                    && input.len() + character.len_utf8() <= MAX_COMMAND_BYTES
                {
                    input.push(character);
                }
            }
            _ => return KeyAction::Ignored,
        }
        self.mark_local_change();
        KeyAction::Ignored
    }

    fn overlay_key(&mut self, action: Option<Action>) -> KeyAction {
        let (scroll, max_scroll) = if self.details_active {
            if action == Some(Action::Cancel) {
                self.details_active = false;
                self.cancel_query();
                self.mark_local_change();
                return KeyAction::Ignored;
            }
            let details = &mut self.details;
            match details.display_state() {
                DetailState::Loading => return KeyAction::Ignored,
                DetailState::Error(_) => (&mut details.error_scroll, details.error_max_scroll),
                _ => (&mut details.scroll, details.max_scroll),
            }
        } else {
            if matches!(action, Some(Action::Help | Action::Cancel)) {
                self.show_help = false;
                self.mark_local_change();
                return KeyAction::Ignored;
            }
            (&mut self.help_scroll, self.help_max_scroll)
        };
        match action {
            Some(Action::Up) => *scroll = scroll.saturating_sub(1),
            Some(Action::Down) => *scroll = scroll.saturating_add(1).min(max_scroll),
            Some(Action::PageUp) => *scroll = scroll.saturating_sub(self.page_size),
            Some(Action::PageDown) => {
                *scroll = scroll.saturating_add(self.page_size).min(max_scroll)
            }
            Some(Action::First) => *scroll = 0,
            Some(Action::Last) => *scroll = max_scroll,
            _ => return KeyAction::Ignored,
        }
        self.mark_local_change();
        KeyAction::Ignored
    }

    pub(in crate::terminal) fn key_action(
        &mut self,
        key: KeyEvent,
        state: &TuiSnapshot,
    ) -> KeyAction {
        // Global terminal exit wins over editors and modal input ownership.
        let overlay_action = resolve_key(key, KeyboardContext::TuiHelp);
        if overlay_action == Some(Action::Close) {
            self.queue_replace = None;
            return KeyAction::Quit;
        }
        if self.playlist_name.is_some() {
            return self.playlist_name_key(key);
        }
        if self.reorder.is_some() {
            return self.reorder_key(key);
        }
        if let Some(pending) = self.queue_replace.take() {
            self.mark_local_change();
            if !pending.valid(self, state) {
                return KeyAction::Ignored;
            }
            if key.modifiers.intersects(
                KeyModifiers::CONTROL
                    | KeyModifiers::ALT
                    | KeyModifiers::SUPER
                    | KeyModifiers::HYPER
                    | KeyModifiers::META,
            ) {
                self.queue_replace = Some(pending);
                return KeyAction::Ignored;
            }
            match key.code {
                KeyCode::Enter | KeyCode::Char('y' | 'Y') => {
                    return KeyAction::Command(Command::PlayPlaylist {
                        playlist_id: pending.playlist_id,
                    });
                }
                KeyCode::Esc | KeyCode::Char('n' | 'N') => return KeyAction::Ignored,
                KeyCode::Tab | KeyCode::BackTab => {}
                _ => {
                    self.queue_replace = Some(pending);
                    return KeyAction::Ignored;
                }
            }
        }
        if self.command_input.is_some() {
            return self.command_key(key, state);
        }

        if self.details_active || self.show_help {
            return self.overlay_key(overlay_action);
        }
        let context = self.keyboard_context();

        let resolved = resolve_key(key, context);
        if resolved == Some(Action::CancelScan) {
            return if state.system.scanning
                && !state.system.scan_progress.as_ref().is_some_and(|progress| {
                    progress.phase == rivu_protocol::model::ScanPhase::Saving
                })
                && let Some(id) = state.system.scan_task_id
            {
                KeyAction::Command(Command::CancelScan { id })
            } else {
                KeyAction::Ignored
            };
        }
        // The query editor owns all printable characters, including keys that
        // control playback elsewhere. Control/Alt/Super chords are never text.
        if context == KeyboardContext::TuiSearchQuery
            && !key.modifiers.intersects(
                KeyModifiers::CONTROL
                    | KeyModifiers::ALT
                    | KeyModifiers::SUPER
                    | KeyModifiers::HYPER
                    | KeyModifiers::META,
            )
            && let KeyCode::Char(character) = key.code
        {
            self.search.query.push(character);
            self.mark_local_change();
            return KeyAction::Ignored;
        }
        if self.search.active && resolved == Some(Action::Cancel) {
            self.clear_search(state);
            return KeyAction::Ignored;
        }
        if self.search.editing {
            match resolved {
                Some(Action::Activate) => self.submit_search(state),
                Some(Action::Backspace) => {
                    self.search.query.pop();
                    self.mark_local_change();
                }
                Some(Action::Traverse) => self.switch_tab(
                    key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT),
                    state,
                ),
                Some(Action::Help) => {
                    self.show_help = true;
                    self.help_scroll = 0;
                    self.mark_local_change();
                }
                _ => {}
            }
            return KeyAction::Ignored;
        }
        if key.code == KeyCode::Char(':')
            && !key.modifiers.intersects(
                KeyModifiers::CONTROL
                    | KeyModifiers::ALT
                    | KeyModifiers::SUPER
                    | KeyModifiers::HYPER
                    | KeyModifiers::META,
            )
        {
            self.command_input = Some(String::new());
            self.mark_local_change();
            return KeyAction::Ignored;
        }
        let Some(action) = resolved else {
            return KeyAction::Ignored;
        };
        if action == Action::Toggle && key.kind == crossterm::event::KeyEventKind::Repeat {
            return KeyAction::Ignored;
        }
        if let View::Tree(tree) = &mut self.view
            && let Some(result) = tree.other_action(action)
        {
            if matches!(result, KeyAction::Ignored) {
                self.cancel_query();
                self.mark_local_change();
            }
            return result;
        }
        if matches!(action, Action::Help | Action::Search | Action::Traverse) {
            self.startup_hint_deadline = None;
        }
        match action {
            Action::Help => {
                self.show_help = true;
                self.help_scroll = 0;
                self.mark_local_change();
                return KeyAction::Ignored;
            }
            Action::Details => {
                self.open_details();
                return KeyAction::Ignored;
            }
            Action::Reorder => {
                self.begin_reorder(state);
                return KeyAction::Ignored;
            }

            Action::Enqueue | Action::Favorite => {
                if action == Action::Enqueue && matches!(self.view, View::Queue | View::Recent(_)) {
                    return KeyAction::Ignored;
                }
                let Some(track_id) = self.selected_track() else {
                    return KeyAction::Ignored;
                };
                let track_ids = vec![track_id];
                return KeyAction::Command(if action == Action::Enqueue {
                    Command::Enqueue { track_ids }
                } else {
                    Command::ToggleFavorite { track_ids }
                });
            }

            Action::Search => return KeyAction::Search,
            Action::Traverse => {
                self.switch_tab(
                    key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT),
                    state,
                );
                return KeyAction::Ignored;
            }
            _ => {}
        }
        if let Some(command) =
            keyboard::playback_command(action, &state.playback, state.queue.current_id)
        {
            return KeyAction::Command(command);
        }

        self.view_action(action, state)
    }
}
