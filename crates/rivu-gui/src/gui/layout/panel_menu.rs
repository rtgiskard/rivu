//! Panel catalog and context-menu presentation, options, and layout actions.

use crate::gui::shell::panels::PanelKind;
use crate::gui::window::*;
use rivu_ui::{
    Popover, caption, checked_menu_item, column, menu_item, row, surface::MenuIndicator,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::gui) enum PanelMenuPage {
    Main,
    AudioVisualizerStyle,
    ArtworkStyle,
    ConfirmClearQueue,
    LibraryColumns,
}

#[derive(Clone, Copy)]
pub(in crate::gui) struct PanelMenu {
    pub(in crate::gui) panel_id: u64,
    pub(in crate::gui) tab_bar_visible: bool,
    pub(in crate::gui) position: Point<Pixels>,
    pub(in crate::gui) page: PanelMenuPage,
}

impl WindowView {
    fn update_visualizer_options(
        &mut self,
        panel_id: u64,
        update: impl FnOnce(&mut AudioVisualizerOptions),
        cx: &mut Context<Self>,
    ) {
        self.panel_menu = None;
        if let Some(previous) = self
            .workspace
            .layouts
            .current()
            .audio_visualizer_options(panel_id)
        {
            let mut options = previous;
            update(&mut options);
            if options != previous {
                self.workspace
                    .layouts
                    .current_mut()
                    .set_audio_visualizer_options(panel_id, options);
                self.persist_layout(cx);
            }
        }
        cx.notify();
    }

    pub(in crate::gui) fn open_keyboard_panel_menu(
        &mut self,
        panel_id: u64,
        tab_bar_visible: bool,
        anchor: Measured,
        cx: &mut Context<Self>,
    ) {
        let position = self
            .workspace
            .interaction
            .measurements()
            .get(&anchor)
            .map(|bounds| bounds.bottom_left());
        let Some(position) = position else {
            return;
        };
        self.panel_menu = Some(PanelMenu {
            panel_id,
            tab_bar_visible,
            position,
            page: PanelMenuPage::Main,
        });
        cx.notify();
    }

    pub(in crate::gui) fn render_panel_catalog(
        &self,
        theme: &'static rivu_format::palette::Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let mut choices = row().gap_1().flex_wrap();
        let mut visualizations = row().gap_1().flex_wrap();
        for &panel_kind in PanelKind::ALL {
            let kind = panel_kind.key();
            let title = self.tr(panel_kind.title_id());
            let available = self
                .workspace
                .layouts
                .current()
                .existing_singleton(kind)
                .is_none();
            let drag = PanelDrag {
                source: DockSource::Catalog(kind),
                title: title.clone(),
            };
            let choice = div()
                .id(kind)
                .role(Role::Group)
                .aria_label(title.clone())
                .flex()
                .items_center()
                .gap_1()
                .min_w_0()
                .flex_shrink_0()
                .max_w_full()
                .px_2()
                .py_1()
                .min_h_8()
                .rounded_sm()
                .text_sm()
                .when(available, |view| {
                    let fill = crate::gui::appearance::material::surface(cx).fill(theme.highlight);
                    view.hover(move |style| style.bg(fill))
                })
                .when(!available, |view| view.text_color(rgb(theme.muted)))
                .child(div().text_color(rgb(theme.muted)).child("⠿"))
                .child(div().min_w_0().truncate().child(title.clone()))
                .when(
                    available && !self.workspace.layouts.current().locked,
                    |view| {
                        let entity = cx.entity().downgrade();
                        view.cursor_move()
                            .on_drag(drag, move |drag, _, window, cx| {
                                let _ = entity.update(cx, |this, cx| {
                                    if this.workspace.layouts.current().locked
                                        || this
                                            .workspace
                                            .layouts
                                            .current()
                                            .existing_singleton(kind)
                                            .is_some()
                                    {
                                        return;
                                    }
                                    this.shell.dismiss(shell::Surface::PanelCatalog);
                                    this.start_panel_docking(drag.source, window, cx);
                                    if !this.panel_docking_blocked(cx) {
                                        this.update_panel_docking(
                                            window.mouse_position(),
                                            window,
                                            cx,
                                        );
                                    }
                                    cx.notify();
                                });
                                cx.new(|_| drag.clone())
                            })
                    },
                );
            if matches!(
                panel_kind,
                PanelKind::Metadata
                    | PanelKind::Artwork
                    | PanelKind::Lyrics
                    | PanelKind::AudioProcessing
                    | PanelKind::AudioVisualizer
            ) {
                visualizations = visualizations.child(choice);
            } else {
                choices = choices.child(choice);
            }
        }
        Popover::surface(cx, "panel-catalog")
            .flex()
            .flex_col()
            .min_w_0()
            .min_h_0()
            .map(|surface| self.menu_surface(surface, cx))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.shell.dismiss(shell::Surface::PanelCatalog);
                cx.stop_propagation();
                cx.notify();
            }))
            .max_w_full()
            .p_2()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(theme.muted))
                    .child(self.tr("shell-add-panel")),
            )
            .child(rivu_ui::menu_separator(theme))
            .child(choices)
            .child(visualizations)
    }

    pub(in crate::gui) fn render_panel_menu(
        &self,
        state: PanelMenu,
        theme: &'static rivu_format::palette::Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let panel_kind = self
            .workspace
            .layouts
            .current()
            .root
            .as_ref()
            .and_then(|root| root.find_panel(&|panel| panel.id == state.panel_id))
            .map(|panel| panel.kind.as_str());
        let is_queue = panel_kind == Some("queue");
        let is_library = panel_kind == Some("library");
        let is_waveform = self
            .workspace
            .layouts
            .current()
            .audio_visualizer_options(state.panel_id)
            .is_some_and(|options| {
                options.style == rivu_format::config::AudioVisualizerStyle::Waveform
            });
        let is_audio_visualizer = panel_kind == Some("audio_visualizer");
        let is_artwork = panel_kind == Some("artwork");
        let mut menu = Popover::menu(cx, "panel-context-menu", window)
            .map(|surface| self.menu_surface(surface, cx))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.panel_menu = None;
                cx.stop_propagation();
                cx.notify();
            }));
        match state.page {
            PanelMenuPage::Main => {
                if is_library {
                    menu = menu.child(menu_item(
                        "library-columns-menu",
                        self.tr("shell-track-information-menu"),
                        cx,
                        move |this, _, cx| {
                            this.panel_menu = Some(PanelMenu {
                                page: PanelMenuPage::LibraryColumns,
                                ..state
                            });
                            cx.notify();
                        },
                    ));
                }
                if let Some(options) = self
                    .workspace
                    .layouts
                    .current()
                    .artwork_options(state.panel_id)
                    .filter(|_| is_artwork)
                {
                    menu = menu
                        .child(menu_item(
                            "artwork-style-menu",
                            self.i18n.format(
                                "shell-style-menu",
                                &[(
                                    "style",
                                    artwork_panel::artwork_style_label(&self.i18n, options.style)
                                        .into(),
                                )],
                            ),
                            cx,
                            move |this, _, cx| {
                                this.panel_menu = Some(PanelMenu {
                                    page: PanelMenuPage::ArtworkStyle,
                                    ..state
                                });
                                cx.notify();
                            },
                        ))
                        .child(checked_menu_item(
                            "artwork-rotation",
                            self.tr("shell-artwork-rotation"),
                            options.mode == rivu_format::config::ArtworkMode::Rotating,
                            MenuIndicator::Check,
                            cx,
                            move |this, _, cx| {
                                this.panel_menu = None;
                                if let Some(mut options) = this
                                    .workspace
                                    .layouts
                                    .current()
                                    .artwork_options(state.panel_id)
                                {
                                    options.mode = match options.mode {
                                        rivu_format::config::ArtworkMode::Static => {
                                            rivu_format::config::ArtworkMode::Rotating
                                        }
                                        rivu_format::config::ArtworkMode::Rotating => {
                                            rivu_format::config::ArtworkMode::Static
                                        }
                                    };
                                    this.workspace
                                        .layouts
                                        .current_mut()
                                        .set_artwork_options(state.panel_id, options);
                                    this.persist_layout(cx);
                                }
                                cx.notify();
                            },
                        ))
                        .child(menu_item(
                            "artwork-settings",
                            self.tr("shell-artwork-settings"),
                            cx,
                            move |this, window, cx| {
                                this.panel_menu = None;
                                if let Some(options) = this
                                    .workspace
                                    .layouts
                                    .current()
                                    .artwork_options(state.panel_id)
                                {
                                    this.settings.update(cx, |settings, cx| {
                                        settings.open_artwork(state.panel_id, options, window, cx)
                                    });
                                    this.shell.open(shell::Surface::Settings);
                                    cx.notify();
                                }
                            },
                        ))
                        .child(rivu_ui::menu_separator(theme));
                }
                if is_audio_visualizer
                    && let Some(options) = self
                        .workspace
                        .layouts
                        .current()
                        .audio_visualizer_options(state.panel_id)
                {
                    menu = menu.child(menu_item(
                        "audio-visualizer-style-menu",
                        self.i18n.format(
                            "shell-style-menu",
                            &[(
                                "style",
                                visualization::visualization_style_label(&self.i18n, options.style)
                                    .into(),
                            )],
                        ),
                        cx,
                        move |this, _, cx| {
                            this.panel_menu = Some(PanelMenu {
                                page: PanelMenuPage::AudioVisualizerStyle,
                                ..state
                            });
                            cx.notify();
                        },
                    ));
                    menu = menu.child(rivu_ui::menu_separator(theme));
                    menu = menu
                        .when(
                            !matches!(
                                options.style,
                                rivu_format::config::AudioVisualizerStyle::Waveform
                                    | rivu_format::config::AudioVisualizerStyle::Spectrogram
                            ),
                            |menu| {
                                menu.child(checked_menu_item(
                                    "audio-visualizer-grid",
                                    self.tr("shell-reference-lines"),
                                    options.reference_lines,
                                    MenuIndicator::Check,
                                    cx,
                                    move |this, _, cx| {
                                        this.update_visualizer_options(
                                            state.panel_id,
                                            |options| {
                                                options.reference_lines = !options.reference_lines
                                            },
                                            cx,
                                        );
                                    },
                                ))
                            },
                        )
                        .child(checked_menu_item(
                            "audio-visualizer-labels",
                            self.tr("shell-labels"),
                            options.labels,
                            MenuIndicator::Check,
                            cx,
                            move |this, _, cx| {
                                this.update_visualizer_options(
                                    state.panel_id,
                                    |options| options.labels = !options.labels,
                                    cx,
                                );
                            },
                        ))
                        .when(
                            options.style
                                == rivu_format::config::AudioVisualizerStyle::Oscilloscope,
                            |menu| {
                                menu.child(checked_menu_item(
                                    "oscilloscope-shared-grid",
                                    self.tr("shell-oscilloscope-shared-axes"),
                                    options.oscilloscope_overlay_channels,
                                    MenuIndicator::Check,
                                    cx,
                                    move |this, _, cx| {
                                        this.update_visualizer_options(
                                            state.panel_id,
                                            |options| {
                                                options.oscilloscope_overlay_channels =
                                                    !options.oscilloscope_overlay_channels
                                            },
                                            cx,
                                        );
                                    },
                                ))
                            },
                        );
                }
                if is_waveform && self.state.system.config.visualization_enabled {
                    menu = menu.child(rivu_ui::disabled_control(
                        theme,
                        menu_item(
                            "load-full-waveform",
                            self.tr("shell-load-waveform"),
                            cx,
                            |this, _, cx| {
                                this.panel_menu = None;
                                this.load_full_waveform(cx);
                                cx.notify();
                            },
                        ),
                        self.full_waveform_target(cx).is_none(),
                    ));
                    menu = menu.child(menu_item(
                        "waveform-click-seek",
                        if self.state.system.config.waveform_seek_enabled {
                            self.tr("shell-waveform-seek-on")
                        } else {
                            self.tr("shell-waveform-seek")
                        },
                        cx,
                        |this, _, cx| {
                            this.panel_menu = None;
                            if let Err(error) = this.handle.update_config(
                                rivu_protocol::model::ConfigMutation::ToggleWaveformSeek,
                            ) {
                                this.error = Some(format!("{error:#}"));
                            }
                            cx.notify();
                        },
                    ));
                }
                if is_queue {
                    menu = menu
                        .child(menu_item(
                            "randomize-queue",
                            self.tr("shell-randomize-queue"),
                            cx,
                            |this, _, cx| {
                                this.panel_menu = None;
                                this.send(Command::RandomizeQueue, cx);
                                cx.notify();
                            },
                        ))
                        .child(menu_item(
                            "deduplicate-queue",
                            self.tr("shell-remove-duplicates"),
                            cx,
                            |this, _, cx| {
                                this.panel_menu = None;
                                this.send(Command::DeduplicateQueue, cx);
                                cx.notify();
                            },
                        ))
                        .child(menu_item(
                            "queue-save-playlist",
                            self.tr("shell-save-playlist"),
                            cx,
                            |this, window, cx| this.save_queue_as_playlist(window, cx),
                        ))
                        .child(rivu_ui::danger_menu_item(
                            theme,
                            menu_item(
                                "clear-queue",
                                self.tr("shell-clear-queue"),
                                cx,
                                move |this, _, cx| {
                                    this.panel_menu = Some(PanelMenu {
                                        page: PanelMenuPage::ConfirmClearQueue,
                                        ..state
                                    });
                                    cx.notify();
                                },
                            ),
                        ));
                }
                menu = menu
                    .when(
                        is_library || is_queue || is_waveform || is_audio_visualizer,
                        |view| view.child(div().h(px(1.)).mx_2().my_1().bg(rgb(theme.border))),
                    )
                    .child(menu_item(
                        "toggle-tab-bar",
                        if state.tab_bar_visible {
                            self.tr("shell-hide-tab-bar")
                        } else {
                            self.tr("shell-show-tab-bar")
                        },
                        cx,
                        move |this, _, cx| {
                            this.workspace
                                .layouts
                                .current_mut()
                                .set_tab_bar_visible(state.panel_id, !state.tab_bar_visible);
                            this.panel_menu = None;
                            this.persist_layout(cx);
                        },
                    ));
            }
            PanelMenuPage::LibraryColumns => {
                menu = menu
                    .child(rivu_ui::menu_title(
                        theme,
                        self.tr("shell-track-information"),
                    ))
                    .child(rivu_ui::menu_separator(theme));
                for column in rivu_format::config::LibraryColumn::ALL {
                    let enabled = self.state.system.config.library_columns.enabled(column);
                    menu = menu.child(checked_menu_item(
                        column.key(),
                        self.tr(match column {
                            rivu_format::config::LibraryColumn::Artist => "gl-artist",
                            rivu_format::config::LibraryColumn::Album => "gl-album",
                            rivu_format::config::LibraryColumn::Duration => "gl-duration",
                            rivu_format::config::LibraryColumn::Codec => "gl-codec",
                            rivu_format::config::LibraryColumn::Bitrate => "gl-bitrate",
                        }),
                        enabled,
                        MenuIndicator::Check,
                        cx,
                        move |this, _, cx| {
                            if let Err(error) = this.handle.update_config(
                                rivu_protocol::model::ConfigMutation::ToggleLibraryColumn(column),
                            ) {
                                this.error = Some(format!("{error:#}"));
                            }
                            cx.notify();
                        },
                    ));
                }
                menu = menu
                    .child(rivu_ui::menu_separator(theme))
                    .child(rivu_ui::menu_back(
                        "library-columns-back",
                        self.tr("shell-back"),
                        cx,
                        move |this, _, cx| {
                            this.panel_menu = Some(PanelMenu {
                                page: PanelMenuPage::Main,
                                ..state
                            });
                            cx.notify();
                        },
                    ));
            }
            PanelMenuPage::ArtworkStyle => {
                menu = menu
                    .child(rivu_ui::menu_title(theme, self.tr("shell-artwork-style")))
                    .child(rivu_ui::menu_separator(theme));
                for style in artwork_panel::ARTWORK_STYLES {
                    let selected = self
                        .workspace
                        .layouts
                        .current()
                        .artwork_options(state.panel_id)
                        .is_some_and(|options| options.style == style);
                    let label = self.tr(artwork_panel::artwork_style_id(style));
                    menu = menu.child(checked_menu_item(
                        ("artwork-style", style as usize),
                        label,
                        selected,
                        MenuIndicator::Radio,
                        cx,
                        move |this, _, cx| {
                            this.panel_menu = None;
                            if let Some(mut options) = this
                                .workspace
                                .layouts
                                .current()
                                .artwork_options(state.panel_id)
                            {
                                options.style = style;
                                if this
                                    .workspace
                                    .layouts
                                    .current_mut()
                                    .set_artwork_options(state.panel_id, options)
                                {
                                    this.persist_layout(cx);
                                }
                            }
                            cx.notify();
                        },
                    ));
                }
                menu = menu
                    .child(rivu_ui::menu_separator(theme))
                    .child(rivu_ui::menu_back(
                        "artwork-style-back",
                        self.tr("shell-back"),
                        cx,
                        move |this, _, cx| {
                            this.panel_menu = Some(PanelMenu {
                                page: PanelMenuPage::Main,
                                ..state
                            });
                            cx.notify();
                        },
                    ));
            }
            PanelMenuPage::AudioVisualizerStyle => {
                menu = menu
                    .child(rivu_ui::menu_title(
                        theme,
                        self.tr("shell-visualizer-style"),
                    ))
                    .child(rivu_ui::menu_separator(theme));
                if let Some(options) = self
                    .workspace
                    .layouts
                    .current()
                    .audio_visualizer_options(state.panel_id)
                {
                    for style in visualization::AUDIO_VISUALIZER_STYLES {
                        let selected = options.style == style;
                        menu = menu.child(checked_menu_item(
                            ("audio-visualizer-style", style as usize),
                            self.tr(visualization::visualization_style_id(style)),
                            selected,
                            MenuIndicator::Radio,
                            cx,
                            move |this, _, cx| {
                                this.update_visualizer_options(
                                    state.panel_id,
                                    |options| options.style = style,
                                    cx,
                                );
                            },
                        ));
                    }
                }
                menu = menu
                    .child(rivu_ui::menu_separator(theme))
                    .child(rivu_ui::menu_back(
                        "audio-visualizer-style-back",
                        self.tr("shell-back"),
                        cx,
                        move |this, _, cx| {
                            this.panel_menu = Some(PanelMenu {
                                page: PanelMenuPage::Main,
                                ..state
                            });
                            cx.notify();
                        },
                    ));
            }
            PanelMenuPage::ConfirmClearQueue => {
                menu = menu
                    .child(div().px_2().py_2().text_sm().child(self.i18n.format(
                        "shell-clear-queue-confirm",
                        &[("count", self.state.queue.total.into())],
                    )))
                    .child(
                        caption(theme, self.tr("shell-clear-stops-playback"))
                            .px_2()
                            .pb_2(),
                    )
                    .child(
                        column()
                            .child(menu_item(
                                "cancel-clear-queue",
                                self.tr("action-cancel"),
                                cx,
                                |this, _, cx| {
                                    this.panel_menu = None;
                                    cx.notify();
                                },
                            ))
                            .child(rivu_ui::danger_menu_item(
                                theme,
                                menu_item(
                                    "confirm-clear-queue",
                                    self.tr("shell-clear-queue"),
                                    cx,
                                    |this, _, cx| {
                                        this.panel_menu = None;
                                        this.send(Command::ClearQueue, cx);
                                        cx.notify();
                                    },
                                )
                                .debug_selector(|| "confirm-clear-queue".into()),
                            )),
                    );
            }
        }
        anchored()
            .position(state.position)
            .snap_to_window()
            .child(menu)
            .into_any_element()
    }
}
