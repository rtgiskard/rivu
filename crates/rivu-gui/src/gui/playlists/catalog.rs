use super::*;

#[derive(Clone)]
struct PlaylistCatalogDrag {
    playlist_id: i64,
    revision: u64,
}

impl Playlists {
    fn can_move_catalog(&self, drag: &PlaylistCatalogDrag) -> bool {
        self.browser.playlists().summaries().query.is_none()
            && self.state.library.playlist_revision == drag.revision
    }

    fn move_catalog(
        &mut self,
        drag: &PlaylistCatalogDrag,
        target: Option<i64>,
        after: bool,
        cx: &mut Context<Self>,
    ) {
        self.refresh(cx);
        if self.can_move_catalog(drag)
            && target != Some(drag.playlist_id)
            && target.is_none_or(|id| {
                self.browser
                    .playlists()
                    .summaries()
                    .rows
                    .iter()
                    .any(|row| row.id == id)
            })
        {
            self.send(
                Command::MovePlaylist {
                    playlist_id: drag.playlist_id,
                    before_playlist_id: target,
                    after,
                    expected_revision: drag.revision,
                },
                cx,
            );
        } else if !self.can_move_catalog(drag) {
            self.report_error(self.i18n.text("li-source-changed").to_owned(), cx);
        }
    }

    pub(in crate::gui) fn catalog_len(&self) -> usize {
        self.browser.playlists().summaries().rows.len()
    }
    pub(in crate::gui) fn catalog_identity(&self) -> (u64, Option<&str>) {
        (
            self.state.library.playlist_revision,
            self.browser.playlists().summaries().query.as_deref(),
        )
    }
    pub(in crate::gui) fn catalog_row(
        &self,
        index: usize,
    ) -> Option<&rivu_protocol::model::PlaylistSummary> {
        self.browser.playlists().summaries().rows.get(index)
    }
    pub(in crate::gui) fn catalog_display_row(
        &self,
        index: usize,
        now: std::time::Instant,
    ) -> Option<&rivu_protocol::model::PlaylistSummary> {
        self.browser
            .playlists()
            .summaries()
            .rows
            .display(index, now)
    }
    pub(in crate::gui) fn catalog_loading_row(
        &self,
        index: usize,
        height: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        self.paged_loading_row(ViewRequestKind::Summaries, index, height, cx)
    }

    pub(super) fn render_catalog(
        &self,
        panel_id: u64,
        row_height: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = rivu_ui::theme::palette(cx);
        let playlist_id = self.browser.playlists().selected();
        let catalog_len = self.browser.playlists().summaries().rows.len();
        self.context.scroll.borrow_mut().register_list(
            ("playlist-catalog", panel_id),
            &self.browser.playlists().summaries().scroll,
        );
        let catalog = VirtualList::new(
            ("playlist-catalog", panel_id),
            catalog_len,
            &self.browser.playlists().summaries().scroll,
            cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                let now = cx.background_executor().now();
                range
                    .map(|index| this.render_catalog_row(index, row_height, now, theme, window, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .on_viewport_deferred(cx.weak_entity(), Self::ensure_playlist_range)
        .on_drop(cx.listener(|this, drag: &PlaylistCatalogDrag, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
            this.move_catalog(drag, None, false, cx);
        }))
        .can_drop({
            let owner = cx.weak_entity();
            move |value, _, cx| {
                value
                    .downcast_ref::<PlaylistCatalogDrag>()
                    .is_some_and(|drag| {
                        owner
                            .upgrade()
                            .is_some_and(|owner| owner.read(cx).can_move_catalog(drag))
                    })
            }
        })
        .h_full()
        .min_h_0()
        .w_full();
        let catalog = if catalog_len == 0 {
            self.empty_playlist_view(ViewRequestKind::Summaries, panel_id, row_height, cx)
                .into_any_element()
        } else {
            catalog
                .scrollbar(
                    ("playlist-catalog-scrollbar", panel_id),
                    crate::gui::appearance::material::surface(cx),
                )
                .into_any_element()
        };
        list_viewport(catalog).when(playlist_id.is_some(), |view| {
            view.flex_none()
                .h(row_height * catalog_len.max(1) as f32)
                .max_h(gpui::relative(1. / 3.))
        })
    }

    fn render_catalog_row(
        &self,
        index: usize,
        row_height: gpui::Pixels,
        now: std::time::Instant,
        theme: &'static rivu_format::palette::Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(p) = self.catalog_display_row(index, now) else {
            return self
                .catalog_loading_row(index, row_height, cx)
                .into_any_element();
        };
        let fresh = self.catalog_row(index).is_some();
        let id = p.id;
        let name = gpui::SharedString::from(p.name.clone());
        let playable = p.entry_count > 0;
        let row = list_row(
            theme,
            ("playlist", id as u64),
            self.browser.playlists().selected() == Some(id),
            row_height,
            crate::gui::appearance::material::surface(cx),
        )
        .when(
            (self.focused && self.layout_focus.is_focused(window))
                && self.browser.focus() == Some(crate::gui::BrowserFocus::Playlists)
                && self.browser.playlists().selected() == Some(id),
            |row| row.border_color(rgb(theme.accent)),
        )
        .group("playlist-catalog-row")
        .relative()
        .map(|mut row| {
            row.style().overflow.y = Some(gpui::Overflow::Visible);
            row.style().overflow.x = Some(gpui::Overflow::Visible);
            row
        })
        .gap_0()
        .child(row_text(
            theme,
            ("playlist-text", id as u64),
            name.clone(),
            self.i18n
                .format("gl-track-count", &[("count", (p.entry_count).into())]),
        ));
        if !fresh {
            return row.into_any_element();
        }
        let play_name = name.clone();
        let menu_name = name.clone();
        let context_name = name.clone();
        let drag_label = name.clone();
        let catalog_revision = self.state.library.playlist_revision;
        let drop_background = rivu_ui::row_background(
            theme,
            self.browser.playlists().selected() == Some(id),
            true,
            crate::gui::appearance::material::surface(cx),
        );
        row
                        .child(
                            hover_actions(
                                theme,
                                ("playlist-catalog-actions", id as u64),
                                "playlist-catalog-row",
                                self.browser.playlists().selected() == Some(id),
                                crate::gui::appearance::material::surface(cx),
                            )
                                .can_drop({
                                    let owner = cx.weak_entity();
                                    move |value, _, cx| {
                                        owner.upgrade().is_some_and(|owner| {
                                            owner.read(cx).can_transfer_content(
                                                value,
                                                crate::gui::DragDestination::Playlist(id),
                                            )
                                        })
                                    }
                                })
                                .group_drag_over::<LibraryDrag>("playlist-catalog-row", |style| {
                                    style.bg(crate::gui::appearance::material::surface(cx).fill(if self.browser.playlists().selected() == Some(id) { theme.selected_hover } else { theme.highlight }))
                                })
                                .group_drag_over::<crate::gui::ContentDrag>("playlist-catalog-row", |style| {
                                    style.bg(crate::gui::appearance::material::surface(cx).fill(if self.browser.playlists().selected() == Some(id) { theme.selected_hover } else { theme.highlight }))
                                })
                                .group_drag_over::<ListDrag>("playlist-catalog-row", |style| {
                                    style.bg(crate::gui::appearance::material::surface(cx).fill(if self.browser.playlists().selected() == Some(id) { theme.selected_hover } else { theme.highlight }))
                                })
                                .child(
                                    IconButtonGroup::new(IconButtonStyle::RowAction, IconButtonDensity::Compact).surface(crate::gui::appearance::material::surface(cx))
                                        .button(
                                            IconButton::new(("playlist-row-play", id as u64), "", self.tr("gl-play-playlist")).enabled(playable),
                                            cx,
                                            move |this, window, cx| {
                                        if !playable {
                                            return;
                                        }
                                        this.focus_layout(window, cx);
                                        this.request_queue_replace(
                                            crate::gui::coordination::queue_replace::QueueReplacement::Playlist {
                                                id,
                                                name: play_name.to_string(),
                                            },
                                            cx,
                                        );
                                    },
                                        )
                                        .button(
                                            IconButton::new(("playlist-row-menu", id as u64), "󰇙", self.tr("gl-playlist-actions")),
                                            cx,
                                            move |this, window, cx| {
                                        this.focus_layout(window, cx);
                                        cx.emit(PlaylistEvent::ClearMenus);

                                        this.playlist_action = Some(PlaylistAction::Menu(
                                            PlaylistTarget {
                                                id,
                                                name: menu_name.to_string(),
                                                focus: cx.focus_handle(),
                                            },
                                            window.mouse_position(),
                                        ));
                                        cx.notify();
                                    },
                                        )
                                        .into_div(),
                                ),
                        )
                        .on_mouse_down(
                            gpui::MouseButton::Right,
                            cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                                this.focus_layout(window, cx);
                                cx.emit(PlaylistEvent::ClearMenus);

                                this.focus_catalog(cx);
                                this.select_playlist_container(
                                    id,
                                    context_name.to_string(),
                                    index,
                                    cx,
                                );
                                this.playlist_action = Some(PlaylistAction::Menu(
                                    PlaylistTarget {
                                        id,
                                        name: context_name.to_string(),
                                        focus: cx.focus_handle(),
                                    },
                                    event.position,
                                ));
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.focus_layout(window, cx);
                            this.focus_catalog(cx);
                            this.select_playlist_container(id, name.to_string(), index, cx);
                            cx.notify();
                        }))
                        .when(self.browser.playlists().summaries().query.is_none(), |row| {
                            row.on_drag(
                                PlaylistCatalogDrag { playlist_id: id, revision: catalog_revision },
                                move |_, _, window, cx| {
                                    rivu_ui::begin_list_drag(window, cx);
                                    cx.new(|_| rivu_ui::ListDragPreview { label: drag_label.clone() })
                                },
                            )
                        })
                        .on_drop(cx.listener(move |this, drag: &LibraryDrag, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                            this.resolve_library_drag(drag, crate::gui::DragDestination::Playlist(id), cx);
                        }))
                        .on_drop(
                            cx.listener(move |this, drag: &crate::gui::ContentDrag, window, cx| {
                                window.prevent_default();
                                cx.stop_propagation();
                                this.drop_content(drag, crate::gui::DragDestination::Playlist(id), cx);
                            }),
                        )
                        .on_drop(cx.listener(move |this, drag: &ListDrag, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                            this.transfer_list_drag(drag, crate::gui::DragDestination::Playlist(id), cx);
                        }))
                        .can_drop({
                            let owner = cx.weak_entity();
                            move |value, _, cx| {
                                owner.upgrade().is_some_and(|owner| {
                                    owner.read(cx).can_transfer_content(
                                        value,
                                        crate::gui::DragDestination::Playlist(id),
                                    )
                                })
                            }
                        })
                        .drag_over::<LibraryDrag>(move |style, _, _, _| style.bg(drop_background))
                        .drag_over::<crate::gui::ContentDrag>(move |style, _, _, _| {
                            style.bg(drop_background)
                        })
                        .drag_over::<ListDrag>(move |style, _, _, _| style.bg(drop_background))
                        .children([false, true].into_iter().map(|after| {
                            let owner = cx.weak_entity();
                            let highlight_owner = owner.clone();
                            rivu_ui::list_drop_overlay(rivu_ui::list_drop_target(
                                (if after { "catalog-insert-after" } else { "catalog-insert-before" }, id as u64),
                                after,
                            )
                            .can_drop(move |value, _, cx| {
                                value.downcast_ref::<PlaylistCatalogDrag>().is_some_and(|drag| {
                                    owner.upgrade().is_some_and(|owner| owner.read(cx).can_move_catalog(drag))
                                })
                            })
                            .on_drop(cx.listener(move |this, drag: &PlaylistCatalogDrag, window, cx| {
                                window.prevent_default();
                                cx.stop_propagation();
                                this.move_catalog(drag, Some(id), after, cx);
                            }))
                            .drag_over::<PlaylistCatalogDrag>(move |style, drag, _, cx| {
                                if drag.playlist_id != id && highlight_owner.upgrade().is_some_and(|owner| owner.read(cx).can_move_catalog(drag)) {
                                    style.border_color(rgb(theme.accent))
                                } else {
                                    style
                                }
                            }))
                        }))
                        .into_any_element()
    }
}
