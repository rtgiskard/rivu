use super::*;

impl Playlists {
    pub(in crate::gui) fn dismiss_playlist_action(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.playlist_action = None;
        self.focus_layout(window, cx);
        cx.notify();
    }

    fn playlist_action_callback(
        action: &PlaylistAction,
        callback: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static {
        let (target, deleting) = match action {
            PlaylistAction::Menu(target, _) => (target, false),
            PlaylistAction::Delete(target) => (target, true),
        };
        let focus = target.focus.clone();
        let id = target.id;
        move |this, window, cx| {
            let current = this.playlist_action.as_ref().is_some_and(|action| {
                let (target, current_deleting) = match action {
                    PlaylistAction::Menu(target, _) => (target, false),
                    PlaylistAction::Delete(target) => (target, true),
                };
                target.focus == focus && target.id == id && deleting == current_deleting
            });
            if current {
                callback(this, window, cx);
            }
        }
    }

    pub(in crate::gui) fn playlist_action_overlay(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = rivu_ui::theme::palette(cx);
        let Some(action) = self.playlist_action.as_ref() else {
            return div().into_any_element();
        };

        if let PlaylistAction::Menu(target, position) = action {
            let id = target.id;
            let has_tracks = self.state.current_track().is_some();
            let entry_revision = self
                .state
                .library
                .playlist_entry_revisions
                .get(&id)
                .copied();

            let dismiss = Self::playlist_action_callback(action, |this, window, cx| {
                this.dismiss_playlist_action(window, cx);
                cx.stop_propagation();
            });
            let menu = rivu_ui::Popover::menu(cx, "playlist-row-menu", window)
                .map(|surface| self.menu_surface(surface))
                .on_mouse_down_out(cx.listener(move |this, _, window, cx| {
                    dismiss(this, window, cx);
                }))
                .child(
                    rivu_ui::menu_item(
                        "playlist-row-play",
                        self.tr("li-replace-queue"),
                        cx,
                        Self::playlist_action_callback(action, move |this, window, cx| {
                            let Some(PlaylistAction::Menu(target, _)) = this.playlist_action.take()
                            else {
                                return;
                            };
                            this.focus_layout(window, cx);
                            this.request_queue_replace(
                                crate::gui::coordination::queue_replace::QueueReplacement::Playlist {
                                    id: target.id,
                                    name: target.name,
                                },
                                cx,
                            );
                        }),
                    )
                    .debug_selector(|| "playlist-row-play".into()),
                )
                .child(
                    rivu_ui::menu_item(
                        "playlist-row-queue",
                        self.tr("li-queue"),
                        cx,
                        Self::playlist_action_callback(action, move |this, window, cx| {
                            this.dismiss_playlist_action(window, cx);
                            if let Some(revision) = entry_revision {
                                cx.emit(PlaylistEvent::AppendPlaylist { id, revision });
                            } else {
                                this.report_error(
                                    this.i18n.text("li-source-changed").to_owned(),
                                    cx,
                                );
                            }
                        }),
                    )
                    .debug_selector(|| "playlist-row-queue".into()),
                )
                .child(rivu_ui::menu_separator(theme))
                .child(rivu_ui::disabled_control(
                    theme,
                    rivu_ui::menu_item(
                        "playlist-row-add",
                        self.tr("gl-add-current"),
                        cx,
                        Self::playlist_action_callback(action, move |this, window, cx| {
                            let Some(track_id) = this.state.current_track().map(|track| track.id)
                            else {
                                return;
                            };
                            this.dismiss_playlist_action(window, cx);
                            this.send(
                                Command::AddPlaylist {
                                    playlist_id: id,
                                    track_ids: vec![track_id],
                                },
                                cx,
                            );
                        }),
                    ),
                    !has_tracks,
                ))
                .child(rivu_ui::disabled_control(
                    theme,
                    rivu_ui::menu_item(
                        "playlist-row-deduplicate",
                        self.tr("shell-remove-duplicates"),
                        cx,
                        Self::playlist_action_callback(action, move |this, window, cx| {
                            let Some(revision) = entry_revision else {
                                return;
                            };
                            this.dismiss_playlist_action(window, cx);
                            this.send(
                                Command::DeduplicatePlaylist {
                                    playlist_id: id,
                                    expected_revision: revision,
                                },
                                cx,
                            );
                        }),
                    ),
                    entry_revision.is_none(),
                ))
                .child(rivu_ui::menu_item(
                    "playlist-row-rename",
                    self.tr("gl-rename"),
                    cx,
                    Self::playlist_action_callback(action, move |this, window, cx| {
let Some(PlaylistAction::Menu(target, _)) = this.playlist_action.take() else { return; };
this.begin_playlist_name(PlaylistNameAction::Rename { playlist_id: target.id }, target.name, window, cx);
                    }),
                ))
                .child(rivu_ui::danger_menu_item(
                    theme,
                    rivu_ui::menu_item(
                        "playlist-row-delete",
                        self.tr("gl-delete"),
                        cx,
                        Self::playlist_action_callback(action, move |this, _, cx| {
let Some(PlaylistAction::Menu(target, _)) = this.playlist_action.take() else { return; };
this.playlist_action = Some(PlaylistAction::Delete(target));
                            cx.notify();
                        }),
                    )
                    .debug_selector(|| "playlist-row-delete".into()),
                ));
            return gpui::anchored()
                .position(*position)
                .snap_to_window()
                .child(menu)
                .into_any_element();
        }
        let PlaylistAction::Delete(target) = action else {
            unreachable!()
        };
        let id = target.id;
        let title = self.i18n.format(
            "gl-confirm-delete-playlist",
            &[("name", target.name.as_str().into())],
        );
        let detail = self.i18n.text("gl-delete-playlist-note").to_owned();
        rivu_ui::Dialog::backdrop("playlist-action-modal")
            .map(|surface| self.dialog_surface(surface))
            .child(
                rivu_ui::Dialog::scroll_card(theme, "playlist-action-card", window)
                    .w(gpui::rems(26.25))
                    .child(panel_header(theme, title, detail).flex_shrink_0())
                    .child(
                        row()
                            .flex_shrink_0()
                            .justify_end()
                            .child(
                                IconButton::new(
                                    "playlist-action-cancel",
                                    "",
                                    self.tr("action-cancel"),
                                )
                                .build(
                                    IconButtonStyle::Surface,
                                    IconButtonDensity::Regular,
                                    cx,
                                    Self::playlist_action_callback(action, |this, window, cx| {
                                        this.dismiss_playlist_action(window, cx)
                                    }),
                                ),
                            )
                            .child(danger_control(
                                theme,
                                IconButton::new(
                                    "playlist-action-confirm",
                                    "󰆴",
                                    self.tr("gl-delete-playlist"),
                                )
                                .build(
                                    IconButtonStyle::Surface,
                                    IconButtonDensity::Regular,
                                    cx,
                                    Self::playlist_action_callback(
                                        action,
                                        move |this, window, cx| {
                                            this.dismiss_playlist_action(window, cx);
                                            this.send(
                                                Command::DeletePlaylist { playlist_id: id },
                                                cx,
                                            );
                                        },
                                    ),
                                )
                                .debug_selector(|| "playlist-action-confirm".into()),
                            )),
                    ),
            )
            .into_any_element()
    }
}
