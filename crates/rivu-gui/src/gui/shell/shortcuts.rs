use crate::gui::layout::Node;
use crate::gui::*;
use gpui::{prelude::*, *};
use rivu_presentation::keyboard::{self, Action, Context as KeyContext, Modifiers as KeyModifiers};
use rivu_protocol::model::Command;
use rivu_ui::{Dialog, IconButton, IconButtonDensity, IconButtonStyle, caption, column, row};

fn visible_panel(node: &Node, id: u64) -> Option<&layout::Panel> {
    match node {
        Node::Split { children, .. } => children.iter().find_map(|child| visible_panel(child, id)),
        Node::Tabs { panels, active, .. } => {
            panels.iter().find(|panel| panel.id == id && *active == id)
        }
    }
}

pub(in crate::gui) fn modifiers(event: &KeyDownEvent) -> KeyModifiers {
    let modifiers = event.keystroke.modifiers;
    KeyModifiers {
        control: modifiers.control,
        alt: modifiers.alt,
        shift: modifiers.shift,
        platform: modifiers.platform,
        function: modifiers.function,
    }
}

impl WindowView {
    pub(in crate::gui) fn open_keyboard_help(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_interaction(window, cx);
        self.shell.open_help(self.keyboard_context());
        cx.notify();
    }

    pub(in crate::gui) fn keyboard_panel(&self) -> Option<&layout::Panel> {
        visible_panel(
            self.workspace.layouts.current().root.as_ref()?,
            self.search_panel?,
        )
    }

    fn keyboard_context(&self) -> KeyContext {
        match self.keyboard_panel().map(|panel| panel.kind.as_str()) {
            Some("library") => KeyContext::GuiLibrary,
            Some("queue") => KeyContext::GuiQueue,
            Some("playlists") if self.active_list_focus() == Some(ListFocus::PlaylistTracks) => {
                KeyContext::GuiPlaylistTracks
            }
            Some("playlists") => KeyContext::GuiPlaylists,
            Some("history") => KeyContext::GuiHistory,
            Some("albums") => KeyContext::GuiAlbums,
            _ => KeyContext::Gui,
        }
    }

    pub(in crate::gui) fn keyboard_input(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let modifiers = modifiers(event);
        let plain = modifiers == KeyModifiers::default();
        let cancel = key == "escape" && plain;
        if self.metadata.update(cx, |metadata, cx| {
            metadata.source_menu_key(event, window, cx)
        }) {
            cx.stop_propagation();
            return;
        }
        if cancel && self.dismiss_input_composition(window, cx) {
            cx.stop_propagation();
            return;
        }
        let surface = self.current_keyboard_surface(cx);
        match surface {
            Some(shell::KeyboardSurface::Dialog(shell::DialogSurface::KeyboardHelp)) => {
                if let Some(action) = keyboard::resolve(key, modifiers, KeyContext::GuiHelp) {
                    self.help_key(action, cx);
                }
                cx.stop_propagation();
                return;
            }
            Some(shell::KeyboardSurface::Menu(..)) => {
                if plain {
                    self.menu_key(key, window, cx);
                }
                cx.stop_propagation();
                return;
            }
            _ => {}
        }
        if rivu_ui::tab_key(event) {
            if surface.is_some() && surface != Some(shell::KeyboardSurface::Settings) {
                self.shell.scope().advance(modifiers.shift, window, cx);
            } else if modifiers.shift {
                window.focus_prev(cx);
            } else {
                window.focus_next(cx);
            }
            cx.stop_propagation();
            return;
        }
        // Leaving an editor is one operation; dismissing its containing surface is another.
        if cancel
            && surface
                != Some(shell::KeyboardSurface::Dialog(
                    shell::DialogSurface::PlaylistEditor,
                ))
            && self.input_focused(window, cx)
        {
            self.metadata
                .update(cx, |metadata, cx| metadata.cancel_edit(cx));
            self.focus_keyboard_surface(window, cx);
            cx.stop_propagation();
            return;
        }
        match surface {
            Some(shell::KeyboardSurface::Dialog(dialog)) => {
                use shell::DialogSurface;
                if cancel {
                    match dialog {
                        DialogSurface::PlaylistDelete => {
                            self.playlists.update(cx, |playlists, cx| {
                                playlists.dismiss_playlist_action(window, cx)
                            });
                        }
                        DialogSurface::QueueReplacement => self.dismiss_queue_replace(window, cx),
                        DialogSurface::TextureControls => self.close_material_controls(cx),
                        DialogSurface::PlaylistEditor => {
                            self.playlists.update(cx, |playlists, cx| {
                                playlists.cancel_playlist_name(window, cx)
                            });
                        }
                        DialogSurface::DuplicateReview => {
                            self.duplicates
                                .update(cx, |duplicates, cx| duplicates.handle_cancel(cx));
                        }
                        DialogSurface::About => {
                            self.shell.dismiss(shell::Surface::About);
                            cx.notify();
                        }
                        DialogSurface::LayoutAction => {
                            self.layout_action = None;
                            self.focus_keyboard_surface(window, cx);
                            cx.notify();
                        }
                        DialogSurface::LayoutManager => {
                            self.shell.dismiss(shell::Surface::Layouts);
                            self.focus_keyboard_surface(window, cx);
                            cx.notify();
                        }
                        DialogSurface::KeyboardHelp => {
                            unreachable!("handled before editor and Tab routing");
                        }
                    }
                    cx.stop_propagation();
                } else if !matches!(
                    dialog,
                    DialogSurface::LayoutManager | DialogSurface::LayoutAction
                ) && (dialog != DialogSurface::PlaylistEditor
                    || !self.input_focused(window, cx))
                    && (dialog != DialogSurface::TextureControls
                        || !self.material_input_focused(window, cx))
                {
                    cx.stop_propagation();
                }
                return;
            }
            Some(shell::KeyboardSurface::Settings) => return,
            Some(shell::KeyboardSurface::Menu(..)) => unreachable!("menus handled before Tab"),
            None => {}
        }
        let context = self.keyboard_context();
        let action = keyboard::resolve(key, modifiers, context);
        if action == Some(Action::Search) && self.route_search_key(true, window, cx) {
            cx.stop_propagation();
            return;
        }
        if cancel && self.route_search_key(false, window, cx) {
            cx.stop_propagation();
            return;
        }
        if self.input_focused(window, cx) {
            return;
        }
        // Native controls own Enter/Space; playback never also activates behind them.
        if !self.shell.layout_focus().is_focused(window) {
            return;
        }
        let Some(action) = action else { return };
        if action == Action::Toggle && event.is_held {
            cx.stop_propagation();
            return;
        }
        match action {
            Action::Cancel => self.request_clear_selection(cx),
            Action::Up | Action::Down => {
                if let Some(focus) = self.active_list_focus() {
                    self.navigate_list(focus, action == Action::Down, cx);
                }
            }
            Action::First | Action::Last => {
                if let Some(focus) = self.active_list_focus() {
                    let last = action == Action::Last;
                    match focus {
                        ListFocus::Library => self
                            .library
                            .update(cx, |library, cx| library.jump_library_edge(last, cx)),
                        ListFocus::Queue => self
                            .queue
                            .update(cx, |queue, cx| queue.jump_queue_edge(last, cx)),
                        ListFocus::PlaylistTracks => self
                            .playlists
                            .update(cx, |playlists, cx| playlists.jump_playlist_edge(last, cx)),
                    }
                }
            }
            Action::PageUp | Action::PageDown => {
                let panel = self
                    .workspace
                    .scroll_views
                    .borrow()
                    .page(action == Action::PageDown, window.mouse_position());
                if let Some(id) = panel {
                    if let Some(albums) = self.album_browsers.get(&id) {
                        albums.update(cx, |_, cx| cx.notify());
                    } else if let Some(view) = self.panel_views.get(&id) {
                        view.update(cx, |_, cx| cx.notify());
                    }
                }
            }
            Action::Parent | Action::Expand => {
                if self.active_list_focus() == Some(ListFocus::Library) {
                    self.library.update(cx, |library, cx| {
                        library.library_tree_key(
                            if action == Action::Parent {
                                "left"
                            } else {
                                "right"
                            },
                            cx,
                        );
                    });
                }
            }
            Action::Activate => {
                if let Some(focus) = self.active_list_focus() {
                    self.play_focused_selection(focus, cx);
                }
            }
            Action::Remove => {
                if let Some(focus) = self.active_list_focus() {
                    self.remove_focused_queue(focus, cx);
                }
            }
            Action::SelectAll => match context {
                KeyContext::GuiQueue => self
                    .queue
                    .update(cx, |queue, cx| queue.select_all_queue_entries(cx)),
                KeyContext::GuiPlaylistTracks => self.playlists.update(cx, |playlists, cx| {
                    playlists.select_all_playlist_entries(cx)
                }),
                KeyContext::GuiHistory => self
                    .history
                    .update(cx, |history, cx| history.select_all(cx)),
                _ => {}
            },
            Action::ExtendUp | Action::ExtendDown | Action::AddExtendUp | Action::AddExtendDown => {
                let down = matches!(action, Action::ExtendDown | Action::AddExtendDown);
                let multi = matches!(action, Action::AddExtendUp | Action::AddExtendDown);
                self.playlists.update(cx, |playlists, cx| {
                    playlists.navigate_playlist(down, true, multi, cx)
                });
            }
            _ => {
                if let Some(command) = keyboard::playback_command(
                    action,
                    &self.state.playback,
                    self.state.queue.current_id,
                ) {
                    if matches!(&command, Command::AdjustVolume { .. }) {
                        self.cancel_volume_drag(cx);
                    }
                    self.playback
                        .update(cx, |playback, cx| playback.send(command, cx));
                }
            }
        }
        cx.stop_propagation();
    }

    fn help_key(&mut self, action: Action, cx: &mut Context<Self>) {
        if action == Action::Cancel {
            self.shell.close_help();
            cx.notify();
            return;
        }
        let handle = self.shell.help_scroll();
        let mut offset = handle.offset();
        let maximum = handle.max_offset().y.max(px(0.));
        let page = handle.bounds().size.height;
        match action {
            Action::Up => offset.y += px(32. * self.state.system.config.ui_scale),
            Action::Down => offset.y -= px(32. * self.state.system.config.ui_scale),
            Action::PageUp => offset.y += page,
            Action::PageDown => offset.y -= page,
            Action::First => offset.y = px(0.),
            Action::Last => offset.y = -maximum,
            _ => return,
        }
        handle.set_offset(point(offset.x, offset.y.max(-maximum).min(px(0.))));
        cx.notify();
    }

    pub(in crate::gui) fn keyboard_help_overlay(
        &self,
        context: KeyContext,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = rivu_ui::theme::palette(cx);
        let mut rows = column().flex_shrink_0().gap_2();
        let mut row_count = 0;
        for binding in keyboard::help_rows(&[context]) {
            rows = rows.child(
                row()
                    .items_start()
                    .flex_wrap()
                    .gap_4()
                    .line_height(rems(1.25))
                    .child(
                        div()
                            .w_48()
                            .max_w_full()
                            .flex_shrink_0()
                            .text_color(rgb(theme.accent))
                            .child(binding.label()),
                    )
                    .child(div().flex_1().min_w_0().child(self.tr(binding.description))),
            );
            row_count += 1;
        }
        Dialog::backdrop("keyboard-help-modal")
            .map(|surface| self.dialog_surface(surface))
            .child(
                Dialog::card(theme)
                    .id("keyboard-help-card")
                    .w(rems(42.))
                    .max_w(relative(0.9))
                    .max_h(relative(0.85))
                    .min_h_0()
                    .p_4()
                    .gap_3()
                    .child(
                        row().child(self.tr("shell-keyboard-help")).child(
                            IconButton::new(
                                "keyboard-help-close",
                                "",
                                self.tr("shell-close-keyboard-help"),
                            )
                            .build(
                                IconButtonStyle::Quiet,
                                IconButtonDensity::Regular,
                                cx,
                                |this, _, cx| {
                                    this.shell.close_help();
                                    cx.notify();
                                },
                            )
                            .focus(|style| {
                                style
                                    .border_color(gpui::transparent_black())
                                    .text_color(rgb(theme.accent))
                            })
                            .ml_auto(),
                        ),
                    )
                    .child(caption(theme, self.tr("shell-keyboard-scope")))
                    .child(
                        div()
                            .h(rems(row_count as f32 * 1.75 - 0.5))
                            .flex_shrink_1()
                            .min_h_0()
                            .px_4()
                            .child(rivu_ui::scrollable_area(
                                "keyboard-help-scrollbar",
                                column().id("keyboard-help-scroll").size_full().child(rows),
                                self.shell.help_scroll(),
                                rivu_ui::SurfaceStyle::Opaque,
                            )),
                    )
                    .child(caption(theme, self.tr("shell-keyboard-help-navigation")))
                    .child(
                        row().px_4().flex_wrap().gap_2().children(
                            keyboard::help_rows(&[KeyContext::GuiHelp])
                                .map(|binding| caption(theme, binding.label())),
                        ),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn hidden_tabs_cannot_own_row_commands() {
        let panel = |id, kind: &str| layout::Panel {
            id,
            kind: kind.into(),
            show_tab_bar: true,
            audio_visualizer: None,
            artwork: None,
        };
        let node = Node::Tabs {
            id: 1,
            panels: vec![panel(2, "queue"), panel(3, "albums")],
            active: 3,
        };
        assert!(visible_panel(&node, 2).is_none());
        assert_eq!(
            visible_panel(&node, 3).map(|panel| panel.kind.as_str()),
            Some("albums")
        );
    }
}
