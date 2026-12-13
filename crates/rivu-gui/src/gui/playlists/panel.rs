use super::*;

impl Playlists {
    pub(in crate::gui::playlists) fn empty_playlist_view(
        &self,
        kind: ViewRequestKind,
        panel_id: u64,
        row_height: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = rivu_ui::theme::palette(cx);
        let rows_error = if kind == ViewRequestKind::Entries {
            self.browser.playlists().entries().rows.error(0)
        } else {
            self.browser.playlists().summaries().rows.error(0)
        };
        let pending = self.browser.view_pending(kind);
        let playlist_id = self.browser.playlists().selected();
        let message = if let Some(error) = rows_error {
            error
        } else if pending {
            self.i18n.text("shell-loading")
        } else if kind == ViewRequestKind::Entries
            && self.browser.playlists().selected_total().is_none()
        {
            self.i18n.text("gl-playlist-count-unknown")
        } else if (kind == ViewRequestKind::Entries
            && self.browser.playlists().entries().query.is_some()
            && self
                .browser
                .playlists()
                .selected_total()
                .is_some_and(|total| total > 0))
            || (kind == ViewRequestKind::Summaries
                && self.browser.playlists().summaries().query.is_some()
                && self.state.library.playlist_total > 0)
        {
            self.i18n.text("search-no-matches")
        } else if kind == ViewRequestKind::Entries {
            self.i18n.text("gl-playlist-empty")
        } else {
            self.i18n.text("gl-no-playlists")
        };
        let message: SharedString = message.to_owned().into();
        row()
            .h(row_height)
            .flex_shrink_0()
            .w_full()
            .overflow_hidden()
            .min_h_0()
            .child(
                status_message(
                    (
                        if kind == ViewRequestKind::Entries {
                            "playlist-entries-empty-status"
                        } else {
                            "playlist-catalog-empty-status"
                        },
                        panel_id,
                    ),
                    theme,
                    message,
                    if rows_error.is_some() {
                        StatusKind::Error
                    } else {
                        StatusKind::Info
                    },
                )
                .flex_1()
                .min_w_0()
                .truncate()
                .when(
                    pending && !self.loading_text.show(&kind, rows_error.is_some()),
                    |text| text.invisible(),
                ),
            )
            .when(rows_error.is_some(), |view| {
                view.child(
                    IconButton::new(
                        (
                            if kind == ViewRequestKind::Entries {
                                "playlist-entries-empty-retry"
                            } else {
                                "playlist-catalog-empty-retry"
                            },
                            panel_id,
                        ),
                        "󰑐",
                        self.tr("gl-retry"),
                    )
                    .surface(crate::gui::appearance::material::surface(cx))
                    .build(
                        IconButtonStyle::Surface,
                        IconButtonDensity::Regular,
                        cx,
                        move |this, _, cx| {
                            if this.browser.view_pending(kind) {
                                return;
                            }
                            if kind == ViewRequestKind::Entries {
                                if this.browser.playlists().selected() == playlist_id
                                    && this.browser.playlists().entries().rows.error(0).is_some()
                                    && let Some(id) = playlist_id
                                {
                                    this.request_playlist_entries(id, 0, cx);
                                }
                            } else if this.browser.playlists().summaries().rows.error(0).is_some() {
                                this.request_playlist_summaries(0, cx);
                            }
                        },
                    ),
                )
            })
    }

    fn selection_status(&self, panel_id: u64, cx: &mut Context<Self>) -> Div {
        let theme = rivu_ui::theme::palette(cx);
        let playlist_id = self.browser.playlists().selected();
        let selection_entry = self.browser.playlists().selected_entry();
        let selection_unavailable = !self.browser.playlists().track_selection.ready();
        let selection_pending = self.browser.playlists().track_selection.busy;
        let selection_message: SharedString =
            if !selection_unavailable || self.browser.playlists().track_selection.retired {
                "".into()
            } else if selection_pending {
                self.tr("gl-selection-refreshing")
            } else {
                self.tr("gl-selection-unavailable")
            };
        row()
            .flex_shrink_0()
            .min_w_0()
            .min_h_8()
            .overflow_hidden()
            .child(
                status_message(
                    ("playlist-selection-status", panel_id),
                    theme,
                    selection_message,
                    StatusKind::Info,
                )
                .flex_1()
                .min_w_0()
                .truncate(),
            )
            .child(div().min_w_16().min_h_8().flex_shrink_0().when(
                selection_unavailable && !selection_pending,
                |slot| {
                    slot.child(
                        IconButton::new(
                            ("retry-playlist-entry", panel_id),
                            "󰑐",
                            self.tr("gl-retry"),
                        )
                        .surface(crate::gui::appearance::material::surface(cx))
                        .build(
                            IconButtonStyle::Surface,
                            IconButtonDensity::Regular,
                            cx,
                            move |this, _, cx| {
                                this.refresh(cx);
                                if this.browser.playlists().selected() == playlist_id
                                    && this.browser.playlists().selected_entry() == selection_entry
                                    && !this.browser.playlists().track_selection.ready()
                                    && !this.browser.playlists().track_selection.busy
                                {
                                    this.refresh_entry_selection(cx);
                                    cx.notify();
                                }
                            },
                        ),
                    )
                },
            ))
    }

    fn summary_status(&self, panel_id: u64, cx: &mut Context<Self>) -> Option<Div> {
        let theme = rivu_ui::theme::palette(cx);
        self.browser.playlist_lookup_failure().map(|(key, error)| {
            let message: SharedString = self
                .i18n
                .format(
                    "gl-playlist-summary-unavailable",
                    &[("error", error.into())],
                )
                .into();
            row()
                .flex_shrink_0()
                .min_w_0()
                .min_h_8()
                .overflow_hidden()
                .child(
                    status_message(
                        ("playlist-summary-status", panel_id),
                        theme,
                        message,
                        StatusKind::Error,
                    )
                    .flex_1()
                    .min_w_0()
                    .truncate(),
                )
                .child(
                    IconButton::new(
                        ("retry-playlist-summary", panel_id),
                        "󰑐",
                        self.tr("gl-retry"),
                    )
                    .surface(crate::gui::appearance::material::surface(cx))
                    .build(
                        IconButtonStyle::Surface,
                        IconButtonDensity::Regular,
                        cx,
                        move |this, _, cx| this.retry_playlist_selection(key, cx),
                    ),
                )
        })
    }

    fn sync_search_counts(&self, cx: &mut Context<Self>) -> Option<usize> {
        let now = cx.background_executor().now();
        let matched = self.browser.playlists().summaries().rows.display_total(now);
        let total = self.state.library.playlist_total;
        self.playlist_search.update(cx, |search, cx| {
            if let Some(matched) = matched {
                set_search_counts(search, matched, total, &self.i18n, cx);
            } else {
                search.clear_counts(cx);
            }
        });
        let entries = self.browser.playlists().entries();
        let matched = entries.rows.display_total(now);
        // Unfiltered entries of the selected playlist carry the same count while
        // the catalog summary refreshes.
        let selected = self.browser.playlists().selected();
        let total = self.browser.playlists().selected_total().or_else(|| {
            matched.filter(|_| entries.query.is_none() && entries.playlist_id == selected)
        });
        self.playlist_entries_search.update(cx, |search, cx| {
            if let (Some(matched), Some(total)) = (matched, total) {
                set_search_counts(search, matched, total, &self.i18n, cx);
            } else {
                search.clear_counts(cx);
            }
        });
        total
    }

    pub(in crate::gui) fn render_panel(
        &mut self,
        panel_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = rivu_ui::theme::palette(cx);
        let owner = cx.weak_entity();
        window.defer(cx, move |_, cx| {
            let _ = owner.update(cx, |this, cx| this.request_playlist_selection(cx));
        });
        let total = self.sync_search_counts(cx);
        let row_height = list_row_height(window, cx);
        let playlist_id = self.browser.playlists().selected();
        let selection_unavailable = !self.browser.playlists().track_selection.ready();
        let catalog = self.render_catalog(panel_id, row_height, cx);
        let mut lists = column().flex_1().min_h_0().gap_2().child(catalog);
        if let Some(playlist_id) = playlist_id {
            lists = lists.child(panel_heading_row(
                div()
                    .min_w_0()
                    .truncate()
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.focus_list(cx)),
                    )
                    .child(caption(
                        theme,
                        total.map_or_else(
                            || "—".to_owned(),
                            |count| {
                                self.i18n
                                    .format("gl-track-count", &[("count", count.into())])
                            },
                        ),
                    )),
                panel_header_actions().child(self.playlist_entries_search.clone()),
            ));
            lists = lists.child(self.render_entries(playlist_id, panel_id, row_height, cx));
        }
        panel_surface(("playlists-panel", panel_id))
            .on_drop(cx.listener(|this, drag: &LibraryDrag, window, cx| {
                window.prevent_default();
                if let Some(id) = this.browser.playlists().selected() {
                    this.resolve_library_drag(drag, crate::gui::DragDestination::Playlist(id), cx);
                }
            }))
            .can_drop({
                let owner = cx.weak_entity();
                move |value, _, cx| {
                    owner.upgrade().is_some_and(|owner| {
                        let app = owner.read(cx);
                        app.browser.playlists().selected().is_some_and(|id| {
                            app.can_transfer_content(
                                value,
                                crate::gui::DragDestination::Playlist(id),
                            )
                        })
                    })
                }
            })
            .drag_over::<LibraryDrag>(|style, _, _, _| style.border_color(rgb(theme.accent)))
            .on_drop(
                cx.listener(|this, drag: &crate::gui::ContentDrag, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                    if let Some(id) = this.browser.playlists().selected() {
                        this.drop_content(drag, crate::gui::DragDestination::Playlist(id), cx);
                    }
                }),
            )
            .on_drop(cx.listener(|this, drag: &ListDrag, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
                if let Some(id) = this.browser.playlists().selected() {
                    this.transfer_list_drag(drag, crate::gui::DragDestination::Playlist(id), cx);
                }
            }))
            .drag_over::<crate::gui::ContentDrag>(|style, _, _, _| {
                style.border_color(rgb(theme.accent))
            })
            .drag_over::<ListDrag>(|style, _, _, _| style.border_color(rgb(theme.accent)))
            .child(panel_heading_row(
                list_panel_header(
                    theme,
                    self.tr("shell-panel-playlists"),
                    if let Some(total) = self
                        .browser
                        .playlists()
                        .summaries()
                        .rows
                        .display_total(cx.background_executor().now())
                    {
                        self.i18n
                            .format(
                                "gl-playlist-count",
                                &[
                                    ("total", total.into()),
                                    (
                                        "selected",
                                        self.browser.playlists().track_selection.len().into(),
                                    ),
                                ],
                            )
                            .into()
                    } else {
                        self.tr("shell-loading")
                    },
                )
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.focus_catalog(cx)),
                ),
                panel_header_actions()
                    .child(self.playlist_search.clone())
                    .child(
                        IconButton::new(
                            ("playlist-create", panel_id),
                            "",
                            self.tr("playlist-create"),
                        )
                        .surface(crate::gui::appearance::material::surface(cx))
                        .build(
                            IconButtonStyle::Surface,
                            IconButtonDensity::Regular,
                            cx,
                            |this, window, cx| {
                                this.begin_playlist_name(
                                    PlaylistNameAction::Create {
                                        track_ids: Vec::new(),
                                    },
                                    String::new(),
                                    window,
                                    cx,
                                );
                            },
                        ),
                    )
                    .child(
                        IconButton::new(
                            ("playlist-import", panel_id),
                            "",
                            self.tr("gl-import-playlist"),
                        )
                        .surface(crate::gui::appearance::material::surface(cx))
                        .build(
                            IconButtonStyle::Surface,
                            IconButtonDensity::Regular,
                            cx,
                            |this, _, cx| this.choose_playlist_import(cx),
                        ),
                    )
                    .child(
                        IconButton::new(
                            ("playlist-export", panel_id),
                            "",
                            self.tr("gl-export-playlist"),
                        )
                        .surface(crate::gui::appearance::material::surface(cx))
                        .enabled(playlist_id.is_some())
                        .build(
                            IconButtonStyle::Surface,
                            IconButtonDensity::Regular,
                            cx,
                            move |this, _, cx| {
                                if let Some(id) = playlist_id {
                                    this.choose_playlist_export(id, cx);
                                }
                            },
                        ),
                    ),
            ))
            .when(
                self.state
                    .system
                    .scan_visible(rivu_protocol::model::MediaTaskOwner::Playlist),
                |panel| {
                    panel.child(crate::gui::components::media_task::media_task_status(
                        &self.state.system,
                        &self.context,
                        panel_id,
                        window,
                        cx,
                        Self::send,
                    ))
                },
            )
            .when(selection_unavailable, |panel| {
                panel.child(self.selection_status(panel_id, cx))
            })
            .when_some(self.summary_status(panel_id, cx), |panel, status| {
                panel.child(status)
            })
            .child(lists)
            .into_any_element()
    }
}
