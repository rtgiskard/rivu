use super::{Queue, QueueDrag, QueueEvent, QueueIdentity};
use crate::gui::{
    DragDestination,
    components::{
        search::set_search_counts,
        track::{TrackMarker, TrackText, favorite_button, track_list_row},
    },
    list_interaction::{
        ContentDrag, ContentMenuRequest, LibraryDrag, ListDrag, TrackSource, can_transfer,
    },
};
use gpui::{
    AnyElement, Context, Div, EntityId, ExternalPaths, SharedString, Window, prelude::*, rgb,
};
use rivu_protocol::model::Command;
use rivu_ui::{
    IconButton, IconButtonDensity, IconButtonGroup, IconButtonStyle, StatusKind, VirtualList,
    caption, hover_actions, list_panel_header, list_viewport, panel_surface, row, status_message,
};
use std::cell::RefCell;

impl QueueDrag {
    fn insertion_index(
        &self,
        target: Option<(QueueIdentity, bool)>,
        total: usize,
    ) -> Option<usize> {
        let entries = self.entries.get()?;
        if entries.is_empty()
            || target.is_some_and(|(target, _)| {
                entries
                    .binary_search_by_key(&target.position, |row| row.position)
                    .is_ok_and(|index| entries[index].id == target.id)
            })
        {
            return None;
        }
        let position = target.map_or(total, |(target, after)| {
            target.position + usize::from(after)
        });
        position.checked_sub(entries.partition_point(|row| row.position < position))
    }
}

/// Retained and loading rows do not authorize positions, but a drop aimed at them
/// must not fall through to the list's append target.
fn absorb_drops(row: gpui::Stateful<Div>) -> gpui::Stateful<Div> {
    fn absorb<T: 'static>(row: gpui::Stateful<Div>) -> gpui::Stateful<Div> {
        row.on_drop(|_: &T, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
    }
    absorb::<ContentDrag>(absorb::<LibraryDrag>(absorb::<ListDrag>(absorb::<
        ExternalPaths,
    >(row))))
}

impl Queue {
    fn send_queue_position_action(
        &mut self,
        structure_revision: u64,
        command: Command,
        cx: &mut Context<Self>,
    ) {
        self.refresh(cx);
        if self.state.queue.structure_revision == structure_revision {
            self.send(command, cx);
        } else {
            cx.emit(QueueEvent::Error(
                self.context.i18n.text("li-source-changed").to_owned(),
            ));
        }
    }

    pub(in crate::gui) fn selected_queue_ids_in_order(&self) -> Vec<u64> {
        self.model.ordered_ids()
    }

    fn queue_drop_index(
        &self,
        drag: &QueueDrag,
        target: Option<(QueueIdentity, bool)>,
        owner: gpui::EntityId,
    ) -> Option<usize> {
        if self.model.query.is_some()
            || drag.owner != owner
            || drag.structure_revision != self.state.queue.structure_revision
        {
            return None;
        }
        drag.insertion_index(target, self.state.queue.total)
    }

    fn move_queue_entry(
        &mut self,
        drag: &QueueDrag,
        target: Option<(QueueIdentity, bool)>,
        cx: &mut Context<Self>,
    ) {
        self.refresh(cx);
        let Some(index) = self.queue_drop_index(drag, target, cx.entity().entity_id()) else {
            if drag.structure_revision != self.state.queue.structure_revision {
                cx.emit(QueueEvent::Error(
                    self.context.i18n.text("li-source-changed").to_owned(),
                ));
            }
            return;
        };
        self.send(
            Command::MoveQueueEntries {
                queue_ids: drag
                    .entries
                    .get()
                    .unwrap()
                    .iter()
                    .map(|row| row.id)
                    .collect(),
                index,
                expected_revision: self.state.queue.structure_revision,
            },
            cx,
        );
    }

    fn drop_external_paths(
        &mut self,
        paths: &ExternalPaths,
        destination: DragDestination,
        cx: &mut Context<Self>,
    ) {
        self.refresh(cx);
        let (index, expected_revision) = match destination {
            DragDestination::Queue => (None, None),
            DragDestination::QueueAt {
                index,
                structure_revision,
            } if self.model.query.is_none() && destination.current(&self.state) => {
                (Some(index), Some(structure_revision))
            }
            _ => {
                cx.emit(QueueEvent::Error(
                    self.context.i18n.text("li-source-changed").to_owned(),
                ));
                return;
            }
        };
        self.send(
            Command::QueueExternalPaths {
                paths: paths.paths().to_vec(),
                index,
                expected_revision,
            },
            cx,
        );
    }

    fn queue_append_drop_target<E: gpui::InteractiveElement>(
        element: E,
        cx: &mut Context<Self>,
    ) -> E {
        let theme = rivu_ui::theme::palette(cx);
        let owner = cx.entity().downgrade();
        element
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
                this.drop_external_paths(paths, DragDestination::Queue, cx);
            }))
            .drag_over::<ExternalPaths>(|style, _, _, _| style.border_color(rgb(theme.accent)))
            .on_drop(cx.listener(|this, drag: &ListDrag, window, cx| {
                window.prevent_default();
                this.drop_list_drag(drag, None, DragDestination::Queue, cx);
            }))
            .can_drop(move |value, _, cx| {
                owner.upgrade().is_some_and(|owner| {
                    let this = owner.read(cx);
                    if let Some(drag) = value.downcast_ref::<ListDrag>().and_then(ListDrag::queue) {
                        this.queue_drop_index(drag, None, owner.entity_id())
                            .is_some()
                    } else if value.is::<ExternalPaths>() {
                        true
                    } else {
                        can_transfer(
                            value,
                            &this.state,
                            DragDestination::Queue,
                            this.library_selection_pending,
                        )
                    }
                })
            })
            .drag_over::<ListDrag>(|style, _, _, _| style.border_color(rgb(theme.accent)))
            .on_drop(cx.listener(|this, drag: &LibraryDrag, window, cx| {
                window.prevent_default();
                this.resolve_library_drag(drag, DragDestination::Queue, cx);
            }))
            .drag_over::<LibraryDrag>(|style, _, _, _| style.border_color(rgb(theme.accent)))
            .on_drop(cx.listener(|this, drag: &ContentDrag, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
                this.drop_content(drag, DragDestination::Queue, cx);
            }))
            .drag_over::<ContentDrag>(|style, _, _, _| style.border_color(rgb(theme.accent)))
    }

    pub(in crate::gui) fn render_panel(
        &mut self,
        panel_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = rivu_ui::theme::palette(cx);
        let matched = self
            .model
            .rows
            .display_total(cx.background_executor().now());
        let total = self.state.queue.total;
        self.queue_search.update(cx, |search, cx| {
            if let Some(matched) = matched {
                set_search_counts(search, matched, total, &self.context.i18n, cx);
            } else {
                search.clear_counts(cx);
            }
        });
        let selection_count = self.model.len();
        let header = list_panel_header(
            theme,
            self.tr("shell-panel-queue"),
            self.context.i18n.format(
                "gl-queue-count",
                &[
                    ("total", (self.state.queue.total).into()),
                    ("selected", (selection_count).into()),
                ],
            ),
        )
        .id(("queue-count", panel_id))
        .tooltip({
            let text = self.tr("gl-queue-drag-hint");
            rivu_ui::text_tooltip(text)
        });
        let tools = rivu_ui::panel_header_actions()
            .child(self.queue_search.clone())
            .when(self.model.rows.retired(), |actions| {
                actions.child(
                    IconButton::new(
                        ("queue-retired-retry", panel_id),
                        "󰑐",
                        self.tr("gl-retry-loading"),
                    )
                    .surface(crate::gui::appearance::material::surface(cx))
                    .build(
                        IconButtonStyle::Surface,
                        IconButtonDensity::Regular,
                        cx,
                        |this, _, cx| this.retry_queue_page(cx),
                    ),
                )
            })
            .child(
                IconButton::new(
                    ("queue-locate-playing", panel_id),
                    "",
                    self.tr("gl-locate-playing-entry"),
                )
                .surface(crate::gui::appearance::material::surface(cx))
                .enabled(self.state.queue.current_id.is_some())
                .build(
                    IconButtonStyle::Surface,
                    IconButtonDensity::Regular,
                    cx,
                    |this, window, cx| this.locate_playing_queue(window, cx),
                ),
            );
        let (selection_message, selection_kind): (SharedString, _) =
            if let Some(error) = &self.model.selection_error {
                (error.clone().into(), StatusKind::Error)
            } else if self.model.busy {
                (
                    self.context.i18n.text("gl-selection-loading").into(),
                    StatusKind::Info,
                )
            } else {
                ("".into(), StatusKind::Info)
            };
        let status = row()
            .min_h_8()
            .flex_shrink_0()
            .overflow_hidden()
            .child(
                status_message(
                    ("queue-selection-status", panel_id),
                    theme,
                    selection_message,
                    selection_kind,
                )
                .flex_1()
                .min_w_0()
                .truncate(),
            )
            .when(
                self.model.selection_error.is_some() || self.model.selection_retired,
                |status| {
                    status.child(
                        IconButton::new(
                            ("queue-selection-retry", panel_id),
                            "󰑐",
                            self.tr("gl-retry-selection"),
                        )
                        .surface(crate::gui::appearance::material::surface(cx))
                        .build(
                            IconButtonStyle::Surface,
                            IconButtonDensity::Regular,
                            cx,
                            |this, _, cx| {
                                if this.model.selection_error.is_some()
                                    || this.model.selection_retired
                                {
                                    this.refresh_queue(cx);
                                    cx.notify();
                                }
                            },
                        ),
                    )
                },
            );
        let scroll = self.context.scroll.borrow_mut().list(("queue", panel_id));
        self.reveal_queue_locate(&scroll, cx);
        Self::queue_append_drop_target(panel_surface(("queue-panel", panel_id)), cx)
            .child(rivu_ui::panel_heading_row(header, tools))
            .when(
                self.model
                    .locate_filtered
                    .is_some_and(|id| Some(id) == self.state.queue.current_id),
                |panel| {
                    panel.child(
                        crate::gui::appearance::material::button(
                            ("queue-clear-and-locate", panel_id),
                            self.tr("search-clear-and-locate"),
                            cx,
                            |this, window, cx| {
                                this.queue_search.update(cx, |search, cx| search.clear(cx));
                                this.apply_queue_search(None, cx);
                                this.locate_playing_queue(window, cx);
                            },
                        )
                        .self_start(),
                    )
                },
            )
            .when(matched == Some(0), |panel| {
                panel.child(caption(
                    theme,
                    self.tr(if total == 0 {
                        "search-empty"
                    } else {
                        "search-no-matches"
                    }),
                ))
            })
            .when(
                self.model.busy
                    || self.model.selection_error.is_some()
                    || self.model.selection_retired,
                |panel| panel.child(status),
            )
            .when(
                self.state
                    .system
                    .scan_visible(rivu_protocol::model::MediaTaskOwner::Queue),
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
            .child(list_viewport(
                Self::queue_append_drop_target(
                    VirtualList::new(
                        ("queue-rows", panel_id),
                        self.model.rows.len(),
                        &scroll,
                        cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                            let row_height = rivu_ui::list_row_height(window, cx);
                            let active_id = this
                                .focused
                                .then(|| this.model.active().map(|row| row.id))
                                .flatten();
                            let now = cx.background_executor().now();
                            let current_id = this.state.queue.current_id;
                            let marker = |entry: &rivu_protocol::model::QueueRow| {
                                if current_id == Some(entry.id) {
                                    TrackMarker::Current
                                } else {
                                    TrackMarker::Index(entry.position)
                                }
                            };
                            range
                                .map(|index| {
                                    if this.model.rows.get(index).is_none()
                                        && let Some(entry) = this.model.rows.display(index, now)
                                    {
                                        let row = track_list_row(
                                            theme,
                                            rivu_ui::list_row(
                                                theme,
                                                ("queue-entry", entry.id),
                                                false,
                                                row_height,
                                                crate::gui::appearance::material::surface(cx),
                                            ),
                                            TrackText::from(&entry.track),
                                            marker(entry),
                                            &this.context.i18n,
                                        );
                                        // Row-value refreshes keep occurrence positions, so
                                        // those retained rows stay boundaries for an
                                        // in-flight drop; older-structure rows absorb it.
                                        let Some(source) = this
                                            .model
                                            .positioned(index, now)
                                            .map(QueueIdentity::from)
                                        else {
                                            return absorb_drops(row);
                                        };
                                        return this.with_queue_row_drop_zones(
                                            row,
                                            source,
                                            this.state.queue.structure_revision,
                                            theme,
                                            cx,
                                        );
                                    }
                                    let Some(entry) = this.model.rows.get(index) else {
                                        return absorb_drops(
                                            this.paged_loading_row(index, row_height, cx),
                                        );
                                    };
                                    let queue_id = entry.id;
                                    let track_id = entry.track.id;
                                    let favorite = entry.track.favorite;
                                    let position = entry.position;
                                    let can_move_down = position + 1 < this.state.queue.total;
                                    let structure_revision = this.state.queue.structure_revision;
                                    let source = QueueIdentity::from(entry);
                                    let drag_owner = cx.entity().downgrade();
                                    let drag_i18n = std::sync::Arc::clone(&this.context.i18n);
                                    let drag = QueueDrag {
                                        owner: cx.entity().entity_id(),
                                        source,
                                        entries: Default::default(),
                                        structure_revision,
                                    };
                                    track_list_row(
                                        theme,
                                        rivu_ui::list_row(
                                            theme,
                                            ("queue-entry", queue_id),
                                            this.model.contains(&queue_id),
                                            row_height,
                                            crate::gui::appearance::material::surface(cx),
                                        ),
                                        TrackText::from(&entry.track),
                                        marker(entry),
                                        &this.context.i18n,
                                    )
                                    .when(entry.track.missing, |row| {
                                        row.child(caption(theme, this.tr("gl-missing")))
                                    })
                                    .when(this.queue_locate_emphasized(queue_id), |row| {
                                        row.border_1().border_color(rgb(theme.accent)).bg(
                                            rivu_ui::row_background(
                                                theme,
                                                this.model.contains(&queue_id),
                                                true,
                                                crate::gui::appearance::material::surface(cx),
                                            ),
                                        )
                                    })
                                    .when(active_id == Some(queue_id), |row| {
                                        row.border_color(rgb(theme.accent))
                                    })
                                    .group("queue-track-row")
                                    .relative()
                                    .child(
                                        hover_actions(
                                            theme,
                                            ("queue-entry-actions", queue_id),
                                            "queue-track-row",
                                            this.model.contains(&queue_id),
                                            crate::gui::appearance::material::surface(cx),
                                        )
                                        .when(this.queue_locate_emphasized(queue_id), |actions| {
                                            rivu_ui::floating_action_surface(
                                                crate::gui::appearance::material::surface(cx),
                                                if this.model.contains(&queue_id) {
                                                    theme.selected_hover
                                                } else {
                                                    theme.highlight
                                                },
                                                actions,
                                            )
                                        })
                                        .child(
                                            IconButtonGroup::new(
                                                IconButtonStyle::RowAction,
                                                IconButtonDensity::Compact,
                                            )
                                            .surface(crate::gui::appearance::material::surface(cx))
                                            .button(
                                                IconButton::new(
                                                    ("queue-entry-play", queue_id),
                                                    "",
                                                    this.tr("gl-play-queue-entry"),
                                                ),
                                                cx,
                                                move |this, _, cx| {
                                                    this.send(Command::PlayQueue { queue_id }, cx)
                                                },
                                            )
                                            .button(
                                                favorite_button(
                                                    ("queue-entry-favorite", queue_id),
                                                    favorite,
                                                    |key| this.tr(key),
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
                                                    ("queue-entry-remove", queue_id),
                                                    "",
                                                    this.tr("gl-remove-queue"),
                                                ),
                                                cx,
                                                move |this, _, cx| {
                                                    this.send(
                                                        Command::RemoveQueueEntries {
                                                            queue_ids: vec![queue_id],
                                                        },
                                                        cx,
                                                    )
                                                },
                                                |control| {
                                                    control.debug_selector(|| {
                                                        "queue-entry-remove".into()
                                                    })
                                                },
                                            )
                                            .button_with(
                                                IconButton::new(
                                                    ("queue-entry-up", queue_id),
                                                    "",
                                                    this.tr("gl-entry-up"),
                                                )
                                                .enabled(position > 0),
                                                cx,
                                                move |this, _, cx| {
                                                    if position > 0 {
                                                        this.send_queue_position_action(
                                                            structure_revision,
                                                            Command::MoveQueue {
                                                                queue_id,
                                                                index: position - 1,
                                                                expected_revision:
                                                                    structure_revision,
                                                            },
                                                            cx,
                                                        );
                                                    }
                                                },
                                                |control| {
                                                    control
                                                        .debug_selector(|| "queue-entry-up".into())
                                                },
                                            )
                                            .button(
                                                IconButton::new(
                                                    ("queue-entry-down", queue_id),
                                                    "",
                                                    this.tr("gl-entry-down"),
                                                )
                                                .enabled(can_move_down),
                                                cx,
                                                move |this, _, cx| {
                                                    if can_move_down {
                                                        this.send_queue_position_action(
                                                            structure_revision,
                                                            Command::MoveQueue {
                                                                queue_id,
                                                                index: position + 1,
                                                                expected_revision:
                                                                    structure_revision,
                                                            },
                                                            cx,
                                                        );
                                                    }
                                                },
                                            )
                                            .into_div(),
                                        ),
                                    )
                                    .on_mouse_down(
                                        gpui::MouseButton::Right,
                                        cx.listener(
                                            move |this, event: &gpui::MouseDownEvent, _, cx| {
                                                cx.emit(QueueEvent::FocusRequested);
                                                this.refresh(cx);
                                                let rows = this.model.operation_rows(
                                                    source,
                                                    cx.background_executor().now(),
                                                );
                                                if structure_revision
                                                    != this.state.queue.structure_revision
                                                    || rows.is_empty()
                                                {
                                                    cx.stop_propagation();
                                                    cx.emit(QueueEvent::Error(
                                                        this.context
                                                            .i18n
                                                            .text("li-source-changed")
                                                            .to_owned(),
                                                    ));
                                                    return;
                                                }
                                                if !this.model.contains(&queue_id) {
                                                    this.select_queue_entry(
                                                        queue_id, false, false, cx,
                                                    );
                                                    cx.notify();
                                                }
                                                // Keep the clicked occurrence frozen across deferred selection reads.
                                                let track_ids =
                                                    rows.iter().map(|row| row.track_id).collect();
                                                let queue_ids =
                                                    rows.iter().map(|row| row.id).collect();
                                                cx.emit(QueueEvent::ContentMenu {
                                                    request: std::cell::RefCell::new(Some(
                                                        ContentMenuRequest {
                                                            source: TrackSource::Tracks(track_ids),
                                                            position: event.position,
                                                            play: Some(Command::PlayQueue {
                                                                queue_id,
                                                            }),
                                                        },
                                                    )),
                                                    structure_revision,
                                                    remove: std::cell::RefCell::new(Some(
                                                        Command::RemoveQueueEntries { queue_ids },
                                                    )),
                                                });
                                                cx.stop_propagation();
                                            },
                                        ),
                                    )
                                    .on_click(cx.listener(
                                        move |this, event: &gpui::ClickEvent, _, cx| {
                                            cx.emit(QueueEvent::FocusRequested);
                                            let modifiers = event.modifiers();
                                            this.select_queue_entry(
                                                queue_id,
                                                modifiers.shift,
                                                modifiers.control,
                                                cx,
                                            );
                                            if event.click_count() == 2 {
                                                this.send(Command::PlayQueue { queue_id }, cx);
                                            }
                                        },
                                    ))
                                    .when(
                                        this.model.ready()
                                            && this.model.query.is_none()
                                            && this.model.selection_error.is_none(),
                                        |row| {
                                            row.on_drag(
                                                ListDrag::Queue(drag),
                                                move |drag, _, window, cx| {
                                                    let ListDrag::Queue(drag) = drag else {
                                                        unreachable!()
                                                    };
                                                    rivu_ui::begin_list_drag(window, cx);
                                                    drag.entries.get_or_init(|| {
                                                        drag_owner
                                                            .update(cx, |this, cx| {
                                                                this.refresh(cx);
                                                                if drag.structure_revision
                                                                    != this
                                                                        .state
                                                                        .queue
                                                                        .structure_revision
                                                                    || !this.model.ready()
                                                                    || this.model.query.is_some()
                                                                    || this
                                                                        .model
                                                                        .selection_error
                                                                        .is_some()
                                                                {
                                                                    return Vec::new();
                                                                }
                                                                this.model.operation_rows(
                                                                    drag.source,
                                                                    cx.background_executor().now(),
                                                                )
                                                            })
                                                            .unwrap_or_default()
                                                    });
                                                    let label = drag_i18n
                                                        .format(
                                                            "gl-move-queue-entries",
                                                            &[(
                                                                "count",
                                                                drag.entries
                                                                    .get()
                                                                    .map_or(0, Vec::len)
                                                                    .into(),
                                                            )],
                                                        )
                                                        .into();
                                                    cx.new(|_| rivu_ui::ListDragPreview { label })
                                                },
                                            )
                                        },
                                    )
                                    .map(|row| {
                                        this.with_queue_row_drop_zones(
                                            row,
                                            source,
                                            structure_revision,
                                            theme,
                                            cx,
                                        )
                                    })
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .on_viewport_deferred(cx.weak_entity(), Self::ensure_queue_range),
                    cx,
                )
                .h_full()
                .min_h_0()
                .w_full()
                .scrollbar(
                    ("queue-scrollbar", panel_id),
                    crate::gui::appearance::material::surface(cx),
                )
                .map(|view| crate::gui::appearance::texture_styles::list_fade(view, cx)),
            ))
            .into_any_element()
    }
    fn queue_row_drop_valid(
        &self,
        value: &dyn std::any::Any,
        target: QueueIdentity,
        after: bool,
        destination: DragDestination,
        owner: EntityId,
    ) -> bool {
        if self.model.query.is_some() || !destination.current(&self.state) {
            return false;
        }
        if let Some(drag) = value.downcast_ref::<ListDrag>().and_then(ListDrag::queue) {
            self.queue_drop_index(drag, Some((target, after)), owner)
                .is_some()
        } else if value.is::<ExternalPaths>() {
            true
        } else {
            can_transfer(
                value,
                &self.state,
                destination,
                self.library_selection_pending,
            )
        }
    }

    fn with_queue_row_drop_zones(
        &self,
        mut row: gpui::Stateful<Div>,
        target: QueueIdentity,
        structure_revision: u64,
        theme: &'static rivu_format::palette::Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        row.style().overflow.y = Some(gpui::Overflow::Visible);
        row.style().overflow.x = Some(gpui::Overflow::Visible);
        row.relative().children(
            [false, true].map(|after| {
                self.queue_row_drop_zone(target, structure_revision, after, theme, cx)
            }),
        )
    }

    fn queue_row_drop_zone(
        &self,
        target: QueueIdentity,
        structure_revision: u64,
        after: bool,
        theme: &'static rivu_format::palette::Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // The occurrence and position were rendered under `structure_revision`;
        // while that structure is current they authorize the boundary even if
        // row values refresh before mouse-up.
        let destination = DragDestination::QueueAt {
            index: target.position + usize::from(after),
            structure_revision,
        };
        let owner = cx.weak_entity();
        macro_rules! indicator {
            ($zone:expr, $payload:ty) => {{
                let owner = owner.clone();
                $zone.drag_over::<$payload>(move |style, drag, _, cx| {
                    if owner.upgrade().is_some_and(|owner| {
                        owner.read(cx).queue_row_drop_valid(
                            drag,
                            target,
                            after,
                            destination,
                            owner.entity_id(),
                        )
                    }) {
                        style.border_color(rgb(theme.accent))
                    } else {
                        style
                    }
                })
            }};
        }
        let zone = rivu_ui::list_drop_target(
            (
                if after {
                    "queue-insert-after"
                } else {
                    "queue-insert-before"
                },
                target.id,
            ),
            after,
        )
        .can_drop(|value, _, _| {
            value.is::<ListDrag>()
                || value.is::<LibraryDrag>()
                || value.is::<ContentDrag>()
                || value.is::<ExternalPaths>()
        })
        .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
            // Consume rejected positional drops instead of falling back to append.
            this.drop_external_paths(paths, destination, cx);
        }))
        .on_drop(cx.listener(move |this, drag: &ListDrag, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
            this.refresh(cx);
            if this.queue_row_drop_valid(drag, target, after, destination, cx.entity().entity_id())
            {
                this.drop_list_drag(drag, Some((target, after)), destination, cx);
            }
        }))
        .on_drop(cx.listener(move |this, drag: &LibraryDrag, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
            this.refresh(cx);
            if this.queue_row_drop_valid(drag, target, after, destination, cx.entity().entity_id())
            {
                this.resolve_library_drag(drag, destination, cx);
            }
        }))
        .on_drop(cx.listener(move |this, drag: &ContentDrag, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
            this.refresh(cx);
            if this.queue_row_drop_valid(drag, target, after, destination, cx.entity().entity_id())
            {
                this.drop_content(drag, destination, cx);
            }
        }));
        let zone = indicator!(zone, ListDrag);
        let zone = indicator!(zone, LibraryDrag);
        let zone = indicator!(zone, ContentDrag);
        rivu_ui::list_drop_overlay(indicator!(zone, ExternalPaths)).into_any_element()
    }
}

impl Queue {
    pub(super) fn resolve_library_drag(
        &mut self,
        drag: &LibraryDrag,
        destination: DragDestination,
        cx: &mut Context<Self>,
    ) {
        self.refresh(cx);
        if can_transfer(
            drag,
            &self.state,
            destination,
            self.library_selection_pending,
        ) {
            cx.emit(QueueEvent::DropLibrary(
                RefCell::new(Some(drag.nodes().to_vec())),
                destination,
            ));
        }
    }

    pub(super) fn drop_content(
        &mut self,
        drag: &ContentDrag,
        destination: DragDestination,
        cx: &mut Context<Self>,
    ) {
        self.refresh(cx);
        if can_transfer(
            drag,
            &self.state,
            destination,
            self.library_selection_pending,
        ) && let Some(source) = drag.source()
        {
            cx.emit(QueueEvent::DropContent(
                RefCell::new(Some(source.clone())),
                destination,
            ));
        }
    }

    fn drop_list_drag(
        &mut self,
        drag: &ListDrag,
        target: Option<(QueueIdentity, bool)>,
        destination: DragDestination,
        cx: &mut Context<Self>,
    ) {
        if let Some(source) = drag.queue() {
            self.move_queue_entry(source, target, cx);
            return;
        }
        self.refresh(cx);
        if drag.can_transfer(&self.state, destination) {
            cx.emit(QueueEvent::DropPlaylist(
                RefCell::new(Some(drag.track_ids())),
                destination,
            ));
        } else {
            cx.emit(QueueEvent::Error(
                self.context.i18n.text("li-source-changed").to_owned(),
            ));
        }
    }

    pub(super) fn paged_loading_row(
        &self,
        index: usize,
        height: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let error = self.model.rows.error(index);
        rivu_ui::loading::paged_loading_row(
            ("loading-row", index),
            error,
            self.loading.show(&(), error.is_some()),
            rivu_ui::loading::LoadingRowLabels {
                message: self.tr(if error.is_some() {
                    "shell-loading-failed"
                } else {
                    "shell-loading"
                }),
                retry: self.tr("gl-retry-loading"),
                copy_error: self.tr("shell-copy-message"),
            },
            height,
            cx,
            |this, _, cx| {
                this.retry_queue_page(cx);
                cx.notify();
            },
        )
    }
}
#[cfg(test)]
mod queue_drag_tests {
    use super::{QueueDrag, QueueIdentity};

    fn identity(position: usize) -> QueueIdentity {
        QueueIdentity {
            id: position as u64 + 10,
            track_id: 7,
            position,
            offset: position,
        }
    }

    fn drag(positions: &[usize]) -> QueueDrag {
        QueueDrag {
            owner: 1_u64.into(),
            source: identity(positions[0]),
            entries: std::cell::OnceCell::from(
                positions.iter().copied().map(identity).collect::<Vec<_>>(),
            ),
            structure_revision: 4,
        }
    }

    #[test]
    fn queue_transfer_requires_current_initialized_occurrences_and_playlist_destination() {
        use crate::{gui::list_interaction::ListDrag, projection::GuiSnapshot};
        let selected = ListDrag::Queue(drag(&[1, 3]));
        let mut state = GuiSnapshot::default();
        state.queue.structure_revision = 4;
        std::sync::Arc::make_mut(&mut state.library.playlist_entry_revisions).insert(7, 9);
        assert!(selected.can_transfer(&state, super::DragDestination::Playlist(7)));
        assert!(!selected.can_transfer(&state, super::DragDestination::Queue));
        assert_eq!(selected.track_ids(), vec![7, 7]);
        // Row-value edits such as play counts keep the dragged occurrences current.
        state.queue.revision += 1;
        assert!(selected.can_transfer(&state, super::DragDestination::Playlist(7)));
        state.queue.structure_revision = 5;
        assert!(!selected.can_transfer(&state, super::DragDestination::Playlist(7)));
        state.queue.structure_revision = 4;
        let pending = QueueDrag {
            owner: 1_u64.into(),
            source: identity(1),
            entries: Default::default(),
            structure_revision: 4,
        };
        let empty = QueueDrag {
            entries: std::cell::OnceCell::from(Vec::new()),
            ..pending
        };
        assert!(!ListDrag::Queue(empty).can_transfer(&state, super::DragDestination::Playlist(7)));
        assert!(
            !ListDrag::Queue(pending).can_transfer(&state, super::DragDestination::Playlist(7))
        );
    }

    #[test]
    fn queue_drop_rejects_uninitialized_or_empty_occurrences() {
        let mut pending = drag(&[1]);
        pending.entries = Default::default();
        assert_eq!(pending.insertion_index(None, 5), None);
        assert_eq!(pending.insertion_index(Some((identity(3), false)), 5), None);
        pending.entries.set(Vec::new()).unwrap();
        assert_eq!(pending.insertion_index(None, 0), None);
        assert_eq!(pending.insertion_index(Some((identity(3), true)), 5), None);
    }

    #[test]
    fn queue_drop_returns_post_removal_insertion_index() {
        // All occurrences have the same track ID; only their queue positions count.
        for (positions, target, after, expected) in [
            (&[1][..], Some(4), false, Some(3)),
            (&[3], Some(1), false, Some(1)),
            (&[1], None, false, Some(4)),
            (&[1, 3], Some(4), false, Some(2)),
            (&[1, 3], Some(0), false, Some(0)),
            (&[1, 3], None, false, Some(3)),
            (&[1, 3], Some(1), false, None),
            (&[1, 3], Some(3), true, None),
            (&[1], Some(3), true, Some(3)),
            (&[3], Some(0), true, Some(1)),
            (&[1, 3], Some(2), true, Some(2)),
            (&[0, 1], Some(4), true, Some(3)),
        ] {
            assert_eq!(
                drag(positions).insertion_index(target.map(|pos| (identity(pos), after)), 5),
                expected,
                "{positions:?} -> {target:?}, after={after}"
            );
        }
    }
}
