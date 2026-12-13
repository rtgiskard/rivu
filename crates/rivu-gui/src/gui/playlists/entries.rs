use super::*;

#[derive(Clone, Copy)]
struct EntrySource {
    playlist_id: i64,
    revision: u64,
    generation: u64,
    index: usize,
    row: selection::EntryIdentity,
}

#[derive(Clone, Copy)]
struct EntryList {
    playlist_id: i64,
    row_height: gpui::Pixels,
    theme: &'static rivu_format::palette::Palette,
    selection_unavailable: bool,
}
impl Playlists {
    pub(in crate::gui::playlists) fn render_entries(
        &self,
        playlist_id: i64,
        panel_id: u64,
        row_height: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = rivu_ui::theme::palette(cx);
        let selection_unavailable = !self.browser.playlists().track_selection.ready();
        self.context.scroll.borrow_mut().register_list(
            ("playlist-entries", panel_id),
            &self.browser.playlists().entries().scroll,
        );
        let entries_len = self.browser.playlists().entries().rows.len();
        let list = EntryList {
            playlist_id,
            row_height,
            theme,
            selection_unavailable,
        };
        let entries = VirtualList::new(
            ("playlist-entries", panel_id),
            entries_len,
            &self.browser.playlists().entries().scroll,
            cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                let now = cx.background_executor().now();
                range
                    .map(|index| this.render_entry_row(list, index, now, window, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .on_viewport_deferred(cx.weak_entity(), move |this, range, cx| {
            if this.browser.playlists().entries().playlist_id == Some(playlist_id) {
                this.ensure_entry_range(range, cx);
            }
        })
        .on_drop(cx.listener(move |this, drag: &ListDrag, window, cx| {
            window.prevent_default();
            this.transfer_list_drag(drag, crate::gui::DragDestination::Playlist(playlist_id), cx);
        }))
        .can_drop({
            let owner = cx.weak_entity();
            move |value, _, cx| {
                owner.upgrade().is_some_and(|owner| {
                    value.downcast_ref::<ListDrag>().is_some_and(|drag| {
                        owner.read(cx).can_transfer_content(
                            drag,
                            crate::gui::DragDestination::Playlist(playlist_id),
                        )
                    })
                })
            }
        })
        .h_full()
        .min_h_0()
        .w_full();
        let entries = if entries_len == 0 {
            self.empty_playlist_view(ViewRequestKind::Entries, panel_id, row_height, cx)
                .into_any_element()
        } else {
            entries
                .scrollbar(
                    ("playlist-entries-scrollbar", panel_id),
                    crate::gui::appearance::material::surface(cx),
                )
                .into_any_element()
        };
        column()
            .flex_1()
            .min_h_0()
            .child(
                list_viewport(entries)
                    .flex_none()
                    .flex_shrink_1()
                    .h(row_height * entries_len.max(1) as f32)
                    .max_h(gpui::relative(1.)),
            )
            .child(
                div()
                    .id(("playlist-append", panel_id))
                    .flex_1()
                    .min_h_4()
                    .w_full()
                    .on_drop(cx.listener(move |this, drag: &ListDrag, window, cx| {
                        window.prevent_default();
                        this.transfer_list_drag(
                            drag,
                            crate::gui::DragDestination::Playlist(playlist_id),
                            cx,
                        );
                    }))
                    .can_drop({
                        let owner = cx.weak_entity();
                        move |value, _, cx| {
                            owner.upgrade().is_some_and(|owner| {
                                value.downcast_ref::<ListDrag>().is_some_and(|drag| {
                                    owner.read(cx).can_transfer_content(
                                        drag,
                                        crate::gui::DragDestination::Playlist(playlist_id),
                                    )
                                })
                            })
                        }
                    })
                    .drag_over::<ListDrag>({
                        let background = rivu_ui::row_background(
                            theme,
                            false,
                            true,
                            crate::gui::appearance::material::surface(cx),
                        );
                        move |style, _, _, _| style.bg(background)
                    }),
            )
    }

    fn render_entry_row(
        &self,
        list: EntryList,
        index: usize,
        now: std::time::Instant,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let EntryList {
            playlist_id,
            row_height,
            theme,
            selection_unavailable,
        } = list;
        let Some(e) = self.browser.playlists().entries().rows.display(index, now) else {
            return self
                .paged_loading_row(ViewRequestKind::Entries, index, row_height, cx)
                .into_any_element();
        };
        let fresh = self.browser.playlists().entries().rows.get(index).is_some();
        let entry_id = e.id;
        let track_id = e.track_id;
        let position = e.position;
        let favorite = e.favorite;
        let row = track_list_row(
            theme,
            rivu_ui::list_row(
                theme,
                ("playlist-entry", entry_id as u64),
                self.browser.playlists().track_selection.contains(entry_id),
                row_height,
                crate::gui::appearance::material::surface(cx),
            ),
            TrackText::from(e),
            TrackMarker::Index(position),
            &self.i18n,
        )
        .when(e.missing, |row| {
            row.child(caption(theme, self.tr("gl-missing")))
        })
        .when(
            (self.focused && self.layout_focus.is_focused(window))
                && self.browser.focus()
                    == Some(crate::gui::BrowserFocus::List(ListFocus::PlaylistTracks))
                && self.browser.playlists().selected_entry() == Some(entry_id),
            |row| row.border_color(rgb(theme.accent)),
        )
        .group("playlist-track-row")
        .relative()
        .map(|mut row| {
            row.style().overflow.y = Some(gpui::Overflow::Visible);
            row.style().overflow.x = Some(gpui::Overflow::Visible);
            row
        })
        .gap_0();
        if !fresh {
            return row.into_any_element();
        }
        let revision = self.playlist_revision(playlist_id);
        let stamp = self.playlist_occurrence_stamp(playlist_id);
        let entry_generation = self.browser.playlists().entry_generation();
        let source = EntrySource {
            playlist_id,
            revision,
            generation: entry_generation,
            index,
            row: selection::entry_identity(e),
        };
        let drag_owner = cx.entity().downgrade();
        let drag = PlaylistDrag {
            i18n: std::sync::Arc::clone(&self.i18n),
            playlist_id,
            entry_ids: Default::default(),
            track_ids: Default::default(),
            revision,
            stamp,
            entry_generation,
        };
        row.child(
            hover_actions(
                theme,
                ("playlist-track-actions", entry_id as u64),
                "playlist-track-row",
                self.browser.playlists().track_selection.contains(entry_id),
                crate::gui::appearance::material::surface(cx),
            )
            .child(
                IconButtonGroup::new(IconButtonStyle::RowAction, IconButtonDensity::Compact)
                    .surface(crate::gui::appearance::material::surface(cx))
                    .button(
                        IconButton::new(
                            ("playlist-entry-play", entry_id as u64),
                            "",
                            self.tr("gl-play-track"),
                        ),
                        cx,
                        move |this, _, cx| this.send(Command::Play { track_id }, cx),
                    )
                    .button(
                        favorite_button(
                            ("playlist-entry-favorite", entry_id as u64),
                            favorite,
                            |key| self.tr(key),
                        ),
                        cx,
                        move |this, _, cx| {
                            this.send(
                                Command::ToggleFavorite {
                                    track_ids: vec![track_id],
                                },
                                cx,
                            )
                        },
                    )
                    .button_with(
                        IconButton::new(
                            ("playlist-entry-remove", entry_id as u64),
                            "",
                            self.tr("gl-remove-playlist"),
                        ),
                        cx,
                        move |this, _, cx| {
                            this.refresh(cx);
                            if this.browser.playlists().selected() != Some(playlist_id)
                                || this.playlist_occurrence_stamp(playlist_id) != stamp
                            {
                                this.report_error(
                                    this.i18n.text("li-source-changed").to_owned(),
                                    cx,
                                );
                                return;
                            }
                            this.send(
                                Command::RemovePlaylistEntries {
                                    playlist_id,
                                    entry_ids: vec![entry_id],
                                    expected_revision: revision,
                                },
                                cx,
                            );
                        },
                        |control| control.debug_selector(|| "playlist-entry-remove".into()),
                    )
                    .into_div(),
            ),
        )
        .on_mouse_down(
            gpui::MouseButton::Left,
            cx.listener(move |this, _, window, cx| {
                this.focus_layout(window, cx);
                this.focus_list(cx);
            }),
        )
        .on_mouse_down(
            gpui::MouseButton::Right,
            cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                this.focus_layout(window, cx);
                this.focus_list(cx);
                this.refresh(cx);
                let Some(rows) = this.operation_rows(source, cx) else {
                    cx.stop_propagation();
                    this.report_error(this.i18n.text("li-source-changed").to_owned(), cx);
                    return;
                };
                let track_ids = rows.iter().map(|row| row.track_id).collect();
                let entry_ids = rows.iter().map(|row| row.id).collect();
                this.open_object_menu(
                    crate::gui::ContentMenuRequest {
                        source: TrackSource::Tracks(track_ids),
                        position: event.position,
                        play: Some(Command::Play { track_id }),
                    },
                    crate::gui::list_interaction::ContentGuard::Playlist(playlist_id, revision),
                    Some(Command::RemovePlaylistEntries {
                        playlist_id,
                        entry_ids,
                        expected_revision: revision,
                    }),
                    cx,
                );
                cx.stop_propagation();
            }),
        )
        .on_click(
            cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                this.refresh(cx);
                if this.browser.playlists().selected() != Some(playlist_id)
                    || this
                        .browser
                        .playlists()
                        .entries()
                        .rows
                        .get(index)
                        .is_none_or(|row| row.id != entry_id)
                {
                    return;
                }
                this.focus_layout(window, cx);
                this.focus_list(cx);
                let modifiers = event.modifiers();
                this.select_playlist_entry(entry_id, index, modifiers.shift, modifiers.control, cx);
                if event.click_count() == 2 {
                    this.send(Command::Play { track_id }, cx);
                }
                cx.notify();
            }),
        )
        .when(
            !selection_unavailable && self.browser.playlists().entries().query.is_none(),
            |row| {
                row.on_drag(ListDrag::Playlist(drag), move |drag, _, window, cx| {
                    let ListDrag::Playlist(drag) = drag else {
                        unreachable!()
                    };
                    rivu_ui::begin_list_drag(window, cx);
                    drag.entry_ids.get_or_init(|| {
                        drag_owner
                            .update(cx, |this, cx| {
                                this.refresh(cx);
                                if this.browser.playlists().entries().query.is_some()
                                    || !this.browser.playlists().track_selection.ready()
                                {
                                    return Vec::new();
                                }
                                let Some(rows) = this.operation_rows(source, cx) else {
                                    return Vec::new();
                                };
                                let _ = drag
                                    .track_ids
                                    .set(rows.iter().map(|row| row.track_id).collect());
                                rows.iter().map(|row| row.id).collect()
                            })
                            .unwrap_or_default()
                    });
                    let label = drag
                        .i18n
                        .format(
                            "gl-move-playlist-entries",
                            &[("count", drag.entry_ids.get().map_or(0, Vec::len).into())],
                        )
                        .into();
                    cx.new(|_| rivu_ui::ListDragPreview { label })
                })
            },
        )
        .children(
            [false, true]
                .into_iter()
                .map(|after| Self::entry_drop_target(source, position, after, theme, cx)),
        )
        .into_any_element()
    }

    // Context menus and drag previews both operate on the clicked occurrence
    // alone when it falls outside the current selection.
    fn operation_rows(
        &mut self,
        source: EntrySource,
        cx: &mut Context<Self>,
    ) -> Option<Vec<selection::EntryIdentity>> {
        if self.playlist_revision(source.playlist_id) != source.revision {
            return None;
        }
        let rows = self.browser.playlists().operation_rows(
            source.playlist_id,
            source.generation,
            source.row,
        );
        if rows.is_empty() {
            return None;
        }
        if !self
            .browser
            .playlists()
            .track_selection
            .contains(source.row.id)
        {
            self.select_playlist_entry(source.row.id, source.index, false, false, cx);
        }
        Some(rows)
    }

    fn entry_drop_target(
        source: EntrySource,
        position: usize,
        after: bool,
        theme: &'static rivu_format::palette::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let entry_id = source.row.id;
        let playlist_id = source.playlist_id;
        let revision = source.revision;
        let destination = crate::gui::DragDestination::PlaylistAt {
            playlist_id,
            index: position + usize::from(after),
            revision,
        };
        let owner = cx.weak_entity();
        let valid = move |value: &dyn std::any::Any, cx: &gpui::App| {
            owner.upgrade().is_some_and(|owner| {
                owner
                    .read(cx)
                    .can_drop_playlist_row(value, destination, entry_id)
            })
        };
        rivu_ui::list_drop_overlay(
            rivu_ui::list_drop_target(
                (
                    if after {
                        "playlist-insert-after"
                    } else {
                        "playlist-insert-before"
                    },
                    entry_id as u64,
                ),
                after,
            )
            .can_drop(|value, _, _| {
                value.is::<LibraryDrag>()
                    || value.is::<crate::gui::ContentDrag>()
                    || value.is::<ListDrag>()
            })
            .on_drop(cx.listener(move |this, drag: &LibraryDrag, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
                this.drop_playlist_row(drag, destination, entry_id, after, cx);
            }))
            .on_drop(
                cx.listener(move |this, drag: &crate::gui::ContentDrag, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                    this.drop_playlist_row(drag, destination, entry_id, after, cx);
                }),
            )
            .on_drop(cx.listener(move |this, drag: &ListDrag, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
                this.drop_playlist_row(drag, destination, entry_id, after, cx);
            }))
            .drag_over::<LibraryDrag>({
                let valid = valid.clone();
                move |style, drag, _, cx| {
                    if valid(drag, cx) {
                        style.border_color(rgb(theme.accent))
                    } else {
                        style
                    }
                }
            })
            .drag_over::<crate::gui::ContentDrag>({
                let valid = valid.clone();
                move |style, drag, _, cx| {
                    if valid(drag, cx) {
                        style.border_color(rgb(theme.accent))
                    } else {
                        style
                    }
                }
            })
            .drag_over::<ListDrag>(move |style, drag, _, cx| {
                if valid(drag, cx) {
                    style.border_color(rgb(theme.accent))
                } else {
                    style
                }
            }),
        )
    }
}
