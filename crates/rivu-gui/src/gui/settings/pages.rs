//! Settings page composition; session transitions and control text remain with the owner.
use super::{
    Field, Measured, SettingChoice, Settings, SettingsEvent, SettingsPage, SpectrumLayoutMode,
    VisualPage, ffmpeg_hint, model::Target, settings_card, spectrum_style_label, visual_switch,
    visualization_palette_label,
};
use crate::gui::artwork_panel::ARTWORK_STYLES;
use crate::gui::visualization::AUDIO_VISUALIZER_STYLES;
use crate::gui::visualization::visualization_style_label;
use gpui::{Context, Div, SharedString, div, prelude::*, rems, rgb};
use rivu_format::config::AnalysisWindow;
use rivu_format::config::ArtworkDirection;
use rivu_format::config::ArtworkMode;
use rivu_format::config::AudioVisualizerStyle;
use rivu_format::config::LogLevel;
use rivu_format::config::PRESENTATION_LANGUAGES;
use rivu_format::config::ReplayGainPeakPolicy;
use rivu_format::config::SpectrumStyle;
use rivu_format::config::VisualizationPalette;
use rivu_format::config::VisualizationSignal;
use rivu_presentation::theme::Theme;
use rivu_ui::ChoiceSelect;
use rivu_ui::{
    ChoiceItem, FormField, IconButton, IconButtonDensity, IconButtonStyle, StatusKind, button,
    caption, column, copyable_message, disabled_control, input_aligned_control, row, section_group,
    status_message, text_tooltip, theme::palette, two_column,
};

impl Settings {
    pub(super) fn info_label(
        &self,
        colors: &'static rivu_format::palette::Palette,
        label: SharedString,
        help_key: &'static str,
    ) -> Div {
        row().gap_2().child(caption(colors, label)).child(
            div()
                .id(help_key)
                .flex_shrink_0()
                .child(
                    caption(colors, "")
                        .opacity(0.6)
                        .text_color(rgb(colors.text)),
                )
                .tooltip(text_tooltip(self.tr(help_key))),
        )
    }

    fn artwork_cache_settings(&self, cx: &mut Context<Self>) -> Div {
        let colors = palette(cx);
        let busy = self.artwork_cache_busy.is_some();
        let mut content = column().gap_2().child(
            column()
                .w_full()
                .flex_shrink_0()
                .gap_1()
                .child(self.info_label(
                    colors,
                    self.tr("settings-expire-files-older-than-days"),
                    "settings-artwork-disk-help",
                ))
                .child(
                    row()
                        .items_center()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            div()
                                .id("settings-artwork-cache-age")
                                .w(rems(7.))
                                .flex_shrink_0()
                                .child(self.artwork_cache_age.clone()),
                        )
                        .child(
                            row()
                                .gap_2()
                                .flex_shrink_0()
                                .child(
                                    rivu_ui::IconButton::new(
                                        "settings-artwork-cache-calculate",
                                        "󰃬",
                                        self.tr("settings-calculate-usage"),
                                    )
                                    .enabled(!(busy))
                                    .build(
                                        rivu_ui::IconButtonStyle::Surface,
                                        rivu_ui::IconButtonDensity::Regular,
                                        cx,
                                        |this, _, cx| this.maintain_artwork_cache(false, cx),
                                    ),
                                )
                                .child(
                                    rivu_ui::IconButton::new(
                                        "settings-artwork-cache-clean",
                                        "󰆴",
                                        self.tr("settings-clean-expired"),
                                    )
                                    .enabled(!(busy))
                                    .build(
                                        rivu_ui::IconButtonStyle::Surface,
                                        rivu_ui::IconButtonDensity::Regular,
                                        cx,
                                        |this, _, cx| this.maintain_artwork_cache(true, cx),
                                    ),
                                ),
                        ),
                )
                .child(status_message(
                    "settings-cache-cleanup-warning",
                    colors,
                    self.tr("settings-cache-cleanup-warning"),
                    StatusKind::Info,
                )),
        );
        content = column()
            .gap_2()
            .child(self.pair(
                Field::ArtworkFileLimitMib,
                Field::ArtworkDecodeBudgetMib,
                cx,
            ))
            .child(content);
        if let Some((days, clean)) = self.artwork_cache_busy {
            content = content.child(status_message(
                "settings-cache-progress",
                colors,
                self.i18n.format(
                    if clean {
                        "settings-cache-cleaning"
                    } else {
                        "settings-cache-calculating"
                    },
                    &[("days", days.to_string().into())],
                ),
                StatusKind::Info,
            ));
        }
        if let Some((days, clean, report)) = &self.artwork_cache_report {
            content = content
                .child(status_message(
                    "settings-cache-report",
                    colors,
                    self.i18n.format(
                        if *clean {
                            "settings-cache-cleaned"
                        } else {
                            "settings-cache-calculated"
                        },
                        &[("days", days.to_string().into())],
                    ),
                    if report.failed_files == 0 {
                        StatusKind::Success
                    } else {
                        StatusKind::Error
                    },
                ))
                .child(caption(
                    colors,
                    self.i18n.format(
                        "settings-cache-total",
                        &[
                            ("files", report.files.to_string().into()),
                            ("bytes", report.bytes.to_string().into()),
                        ],
                    ),
                ))
                .child(caption(
                    colors,
                    self.i18n.format(
                        "settings-cache-expired",
                        &[
                            ("files", report.expired_files.to_string().into()),
                            ("bytes", report.expired_bytes.to_string().into()),
                        ],
                    ),
                ))
                .child(caption(
                    colors,
                    self.i18n.format(
                        "settings-cache-removed",
                        &[
                            ("files", report.removed_files.to_string().into()),
                            ("bytes", report.removed_bytes.to_string().into()),
                        ],
                    ),
                ))
                .child(status_message(
                    "settings-cache-failures",
                    colors,
                    self.i18n.format(
                        "settings-cache-failures",
                        &[("count", report.failed_files.to_string().into())],
                    ),
                    if report.failed_files == 0 {
                        StatusKind::Info
                    } else {
                        StatusKind::Error
                    },
                ));
            if let Some(error) = &report.first_error {
                content = content.child(
                    copyable_message(
                        "copy-artwork-cache-file-error",
                        self.tr("shell-copy-message"),
                        error.clone(),
                        cx,
                    )
                    .text_color(rgb(colors.error)),
                );
            }
            if report.failed_files > 0 {
                content =
                    content.child(caption(colors, self.tr("settings-cache-permissions-help")));
            }
        }
        if let Some(error) = &self.artwork_cache_error {
            content = content.child(
                copyable_message(
                    "copy-artwork-cache-error",
                    self.tr("shell-copy-message"),
                    error.clone(),
                    cx,
                )
                .text_color(rgb(colors.error)),
            );
        }
        settings_card(colors, self.tr("settings-artwork-cache"), content)
    }

    fn library_roots(&self, cx: &mut Context<Self>) -> Div {
        let colors = palette(cx);
        let mut paths = column()
            .id("settings-library-roots-list")
            .debug_selector(|| "settings-library-roots-list".into())
            .max_h_40()
            .pl_3()
            .overflow_y_scroll()
            .gap_1();
        let session = self.model.session();
        let now = cx.background_executor().now();
        for (index, path) in self.model.draft.library_roots.iter().enumerate() {
            let stats = self.root_stats_label(path, now);
            let stats_hint: SharedString = self
                .root_stats_error()
                .map(|error| SharedString::from(error.to_owned()))
                .unwrap_or_else(|| self.tr("settings-library-root-stats-hint"));
            let root = path.clone();
            let path: SharedString = path.to_string_lossy().into_owned().into();
            paths = paths.child(
                row()
                    .id(("settings-root-row", index))
                    .group("settings-root-row")
                    .gap_1()
                    .child(
                        div()
                            .id(("settings-library-root-path", index))
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis_middle()
                            .child(path.clone())
                            .tooltip(text_tooltip(path)),
                    )
                    .child(
                        div()
                            .id(("settings-library-root-stats", index))
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .text_color(rgb(colors.muted))
                            .child(stats)
                            .tooltip(text_tooltip(stats_hint)),
                    )
                    .child(rivu_ui::hover_reveal(
                        ("settings-root-remove-reveal", index),
                        "settings-root-row",
                        rivu_ui::IconButton::new(
                            ("settings-library-root-remove", index),
                            "",
                            self.tr("settings-remove-library-folder"),
                        )
                        .build(
                            rivu_ui::IconButtonStyle::Quiet,
                            rivu_ui::IconButtonDensity::Regular,
                            cx,
                            move |this, _, cx| {
                                if !this.active
                                    || this.page != SettingsPage::Library
                                    || this.model.target() != Target::Global
                                    || this.model.session() != session
                                {
                                    return;
                                }
                                let Some(index) = this
                                    .model
                                    .draft
                                    .library_roots
                                    .iter()
                                    .position(|path| path == &root)
                                else {
                                    return;
                                };
                                this.model.draft.library_roots.remove(index);
                                this.model.edited();
                                this.sync_library_stats(cx);
                                cx.notify();
                            },
                        )
                        .debug_selector(move || format!("settings-root-remove-{index}")),
                    )),
            );
        }
        if self.model.draft.library_roots.is_empty() {
            paths = paths.child(caption(colors, self.tr("settings-library-folders-empty")));
        }
        column()
            .gap_2()
            .child(
                row()
                    .gap_2()
                    .child(caption(colors, self.tr("settings-library-folders")))
                    .child(
                        div()
                            .id("settings-library-folders-help")
                            .child(
                                caption(colors, "")
                                    .opacity(0.6)
                                    .hover(|style| style.opacity(1.)),
                            )
                            .tooltip(text_tooltip(self.tr("settings-library-folders-add-hint"))),
                    )
                    .when(self.root_stats_retryable(), |header| {
                        header.child(button(
                            "settings-root-stats-retry",
                            self.tr("settings-retry-statistics"),
                            cx,
                            |this, _, cx| {
                                this.root_stats.retry(cx.background_executor().now());
                                this.sync_library_stats(cx);
                                cx.notify();
                            },
                        ))
                    }),
            )
            .child(paths)
    }

    pub(super) fn library_settings(&mut self, cx: &mut Context<Self>) -> Div {
        let library = settings_card(
            palette(cx),
            self.tr("shell-panel-library"),
            column()
                .gap_2()
                .child(self.library_roots(cx))
                .child(self.pair(Field::ScanMaxDepth, Field::ScanMinDurationSeconds, cx)),
        );
        column()
            .gap_3()
            .child(library)
            .child(settings_card(
                palette(cx),
                self.tr("settings-relocation"),
                column()
                    .gap_2()
                    .child(caption(palette(cx), self.tr("settings-relocation-help")))
                    .child(row().child(button(
                        "settings-same-files",
                        self.tr("settings-review-candidates"),
                        cx,
                        |this, _, cx| {
                            this.dropdown.close();
                            cx.emit(SettingsEvent::ReviewDuplicates);
                        },
                    ))),
            ))
            .child(self.artwork_cache_settings(cx))
    }

    pub(super) fn playback_settings(&mut self, cx: &mut Context<Self>) -> Div {
        let chosen_device: SharedString = self
            .model
            .draft
            .output_device
            .clone()
            .unwrap_or_else(|| self.tr("settings-system-default").to_string())
            .into();
        let refresh = IconButton::new(
            "refresh-output-devices",
            "󰑐",
            self.tr("settings-refresh-output-devices"),
        )
        .enabled(!self.refreshing_devices)
        .build(
            IconButtonStyle::Surface,
            IconButtonDensity::Regular,
            cx,
            |this, _, cx| {
                this.refresh_devices(cx);
            },
        );
        let selector = self
            .dropdown_button(
                ChoiceSelect::new("output-device-selector", chosen_device),
                self.tr("settings-output-device"),
                Measured::Device,
                cx,
                |this, _, _| {
                    let open = this.dropdown.is_open();
                    if open {
                        this.dropdown.close();
                    } else {
                        let selected = this
                            .model
                            .draft
                            .output_device
                            .as_ref()
                            .and_then(|name| this.devices.iter().position(|device| device == name))
                            .map_or(0, |index| index + 1);
                        let items = std::iter::once(ChoiceItem::new(
                            SettingChoice::Device(0),
                            this.i18n.text("settings-system-default").to_owned(),
                        ))
                        .chain(this.devices.iter().enumerate().map(|(index, device)| {
                            ChoiceItem::new(SettingChoice::Device(index + 1), device.clone())
                        }))
                        .collect();
                        this.open_setting_dropdown(items, selected);
                    }
                },
            )
            .relative()
            .min_w_0()
            .flex_1()
            .child(self.measurement(Measured::Device, cx));
        let device = column()
            .flex_shrink_0()
            .gap_1()
            .child(caption(palette(cx), self.tr("settings-output-device")))
            .child(row().gap_2().items_center().child(selector).child(refresh))
            .children(self.device_refresh_error.as_ref().map(|error| {
                copyable_message(
                    "copy-device-refresh-error",
                    self.tr("shell-copy-message"),
                    error.clone(),
                    cx,
                )
                .text_color(rgb(palette(cx).error))
            }));
        let ffmpeg = self.model.draft.ffmpeg_enabled;
        let remix = self.model.draft.pipewire_auto_mix;
        let playback = settings_card(
            palette(cx),
            self.tr("playback-title"),
            column()
                .gap_2()
                .child(self.pair(Field::Volume, Field::PlayCountThreshold, cx))
                .child(
                    row()
                        .flex_wrap()
                        .gap_3()
                        .child(visual_switch(
                            &self.i18n,
                            "settings-replaygain",
                            "󰓅",
                            self.tr("settings-replaygain"),
                            self.model.draft.replaygain_enabled,
                            cx,
                            |config| config.replaygain_enabled = !config.replaygain_enabled,
                        ))
                        .child(visual_switch(
                            &self.i18n,
                            "settings-replaygain-prevent-clipping",
                            "󰒃",
                            self.tr("settings-replaygain-prevent-clipping"),
                            self.model.draft.replaygain_peak_policy
                                == ReplayGainPeakPolicy::PreventClipping,
                            cx,
                            |config| {
                                config.replaygain_peak_policy = match config.replaygain_peak_policy
                                {
                                    ReplayGainPeakPolicy::Off => {
                                        ReplayGainPeakPolicy::PreventClipping
                                    }
                                    ReplayGainPeakPolicy::PreventClipping => {
                                        ReplayGainPeakPolicy::Off
                                    }
                                }
                            },
                        ))
                        .child(visual_switch(
                            &self.i18n,
                            "settings-confirm-queue-replace",
                            "󰗇",
                            self.tr("settings-confirm-queue-replace"),
                            self.model.draft.confirm_queue_replace,
                            cx,
                            |config| config.confirm_queue_replace = !config.confirm_queue_replace,
                        )),
                ),
        );
        let audio = settings_card(
            palette(cx),
            self.tr("settings-audio"),
            column()
                .gap_2()
                .child(
                    row()
                        .items_start()
                        .flex_wrap()
                        .gap_3()
                        .child(device.flex_1().min_w(rems(260. / 16.)))
                        .child(
                            self.field(Field::MediaReadBufferMib, cx)
                                .flex_1()
                                .min_w(rems(240. / 16.)),
                        ),
                )
                .child(
                    row()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            IconButton::new(
                                "settings-ffmpeg",
                                "\u{f384}",
                                self.i18n.format(
                                    "settings-ffmpeg-status",
                                    &[
                                        (
                                            "state",
                                            self.i18n
                                                .text(if ffmpeg {
                                                    "settings-on"
                                                } else {
                                                    "settings-off"
                                                })
                                                .into(),
                                        ),
                                        (
                                            "detail",
                                            ffmpeg_hint(&self.i18n, &self.ffmpeg_status)
                                                .to_owned()
                                                .into(),
                                        ),
                                    ],
                                ),
                            )
                            .switch(ffmpeg)
                            .build(
                                IconButtonStyle::Surface,
                                IconButtonDensity::Regular,
                                cx,
                                |this, _, cx| {
                                    this.model.draft.ffmpeg_enabled =
                                        !this.model.draft.ffmpeg_enabled;
                                    this.model.edited();
                                    cx.notify();
                                },
                            ),
                        )
                        .child(visual_switch(
                            &self.i18n,
                            "settings-pipewire-auto-mix",
                            "󰃸",
                            self.tr("settings-pipewire-channel-remix"),
                            remix,
                            cx,
                            |config| config.pipewire_auto_mix = !config.pipewire_auto_mix,
                        )),
                ),
        );
        column().gap_3().child(playback).child(audio)
    }

    pub(super) fn basic_settings(&mut self, cx: &mut Context<Self>) -> Div {
        let colors = palette(cx);
        let language = self
            .dropdown_button(
                ChoiceSelect::new(
                    "settings-language",
                    PRESENTATION_LANGUAGES
                        .iter()
                        .find(|(tag, _)| *tag == self.model.draft.ui_language)
                        .map_or_else(
                            || self.tr("settings-language-auto"),
                            |(_, name)| SharedString::from(*name),
                        ),
                )
                .with_hint(self.tr("settings-language-restart")),
                self.tr("settings-language"),
                Measured::Language,
                cx,
                |this, _, _| {
                    let selected = PRESENTATION_LANGUAGES
                        .iter()
                        .position(|(tag, _)| *tag == this.model.draft.ui_language)
                        .map_or(0, |index| index + 1);
                    let items = std::iter::once(this.i18n.text("settings-language-auto"))
                        .chain(PRESENTATION_LANGUAGES.iter().map(|(_, name)| *name))
                        .enumerate()
                        .map(|(index, label)| {
                            ChoiceItem::new(SettingChoice::Language(index), label.to_owned())
                        })
                        .collect();
                    this.open_setting_dropdown(items, selected);
                },
            )
            .relative()
            .child(self.measurement(Measured::Language, cx));
        let theme = self
            .dropdown_button(
                ChoiceSelect::new("settings-theme", self.model.draft.ui_theme.label())
                    .with_hint(self.tr("settings-theme-hint")),
                self.tr("settings-theme"),
                Measured::Theme,
                cx,
                |this, _, _| {
                    let selected = Theme::ALL
                        .iter()
                        .position(|value| *value == this.model.draft.ui_theme)
                        .unwrap_or(0);
                    let items = Theme::ALL
                        .into_iter()
                        .map(|value| ChoiceItem::new(SettingChoice::Theme(value), value.label()))
                        .collect();
                    this.open_setting_dropdown(items, selected);
                },
            )
            .relative()
            .child(self.measurement(Measured::Theme, cx));
        settings_card(
            colors,
            self.tr("settings-appearance-layout"),
            column()
                .gap_2()
                .child(two_column(
                    FormField::new(colors, self.tr("settings-language"), language).into_div(),
                    div(),
                ))
                .child(
                    two_column(
                        FormField::new(colors, self.tr("settings-theme"), theme).into_div(),
                        div().child(input_aligned_control(
                            button(
                                "settings-textures",
                                self.tr("material-menu"),
                                cx,
                                |this, _, cx| {
                                    this.dropdown.close();
                                    cx.emit(SettingsEvent::OpenTextures);
                                },
                            ),
                            cx,
                        )),
                    )
                    .items_end(),
                )
                .child(two_column(
                    self.font_control(cx).min_w(rems(180. / 16.)),
                    self.field(Field::FontSizePt, cx).min_w(rems(180. / 16.)),
                ))
                .child(two_column(
                    self.field(Field::Scale, cx).min_w(rems(180. / 16.)),
                    self.layout_settings(cx),
                )),
        )
    }

    pub(super) fn layout_settings(&mut self, cx: &mut Context<Self>) -> Div {
        column().child(
            Field::LayoutSnapGrid.form(
                palette(cx),
                self,
                row()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.inputs[&Field::LayoutSnapGrid].clone()),
                    )
                    .child(visual_switch(
                        &self.i18n,
                        "settings-layout-snapping",
                        "󰐃",
                        self.tr("settings-layout-snapping"),
                        self.model.draft.layout_snap_enabled,
                        cx,
                        |config| config.layout_snap_enabled = !config.layout_snap_enabled,
                    )),
            ),
        )
    }

    pub(super) fn desktop_settings(&mut self, cx: &mut Context<Self>) -> Div {
        let mpris = self.model.draft.mpris_enabled;
        let tray = self.model.draft.tray_enabled;
        column().child(
            row()
                .flex_wrap()
                .gap_2()
                .child(
                    IconButton::new(
                        "settings-mpris",
                        "󰐹",
                        self.i18n.format(
                            "settings-mpris-status",
                            &[
                                (
                                    "state",
                                    self.i18n
                                        .text(if mpris { "settings-on" } else { "settings-off" })
                                        .into(),
                                ),
                                ("detail", self.mpris_status.to_owned().into()),
                            ],
                        ),
                    )
                    .switch(mpris)
                    .build(
                        IconButtonStyle::Surface,
                        IconButtonDensity::Regular,
                        cx,
                        |this, _, cx| {
                            this.model.draft.mpris_enabled = !this.model.draft.mpris_enabled;
                            this.model.edited();
                            cx.notify();
                        },
                    ),
                )
                .child(visual_switch(
                    &self.i18n,
                    "settings-tray",
                    "",
                    self.tr("settings-system-tray"),
                    tray,
                    cx,
                    |config| config.tray_enabled = !config.tray_enabled,
                )),
        )
    }

    pub(super) fn logging_settings(&mut self, cx: &mut Context<Self>) -> Div {
        let log_level_dropdown = self
            .dropdown_button(
                ChoiceSelect::new(
                    "settings-log-level",
                    SettingChoice::LogLevel(self.model.draft.log_level).label(&self.i18n),
                )
                .with_hint(self.tr("settings-logging-scope")),
                self.tr("settings-log-level"),
                Measured::SettingsLogLevel,
                cx,
                |this, _, _| {
                    let values = [
                        LogLevel::Debug,
                        LogLevel::Info,
                        LogLevel::Warning,
                        LogLevel::Error,
                    ];
                    let selected = values
                        .iter()
                        .position(|value| *value == this.model.draft.log_level)
                        .unwrap_or(0);
                    this.open_setting_dropdown(
                        values
                            .into_iter()
                            .map(|value| {
                                ChoiceItem::new(
                                    SettingChoice::LogLevel(value),
                                    SettingChoice::LogLevel(value).label(&this.i18n),
                                )
                            })
                            .collect(),
                        selected,
                    );
                },
            )
            .relative()
            .child(self.measurement(Measured::SettingsLogLevel, cx));
        settings_card(
            palette(cx),
            self.tr("settings-logging"),
            column()
                .gap_2()
                .child(
                    row()
                        .items_start()
                        .flex_wrap()
                        .gap_3()
                        .child(
                            column()
                                .flex_1()
                                .min_w(rems(180. / 16.))
                                .gap_1()
                                .child(caption(palette(cx), self.tr("settings-log-level")))
                                .child(log_level_dropdown),
                        )
                        .child(
                            self.field(Field::LogMaxFiles, cx)
                                .flex_1()
                                .min_w(rems(180. / 16.)),
                        ),
                )
                .child(row().child(visual_switch(
                    &self.i18n,
                    "settings-log-file",
                    "",
                    self.tr("settings-write-logs-to-disk"),
                    self.model.draft.log_to_file,
                    cx,
                    |config| config.log_to_file = !config.log_to_file,
                )))
                .id("settings-logging-scope-help")
                .tooltip(text_tooltip(self.tr("settings-logging-scope"))),
        )
    }

    pub(super) fn sidebar(&self, cx: &mut Context<Self>) -> Div {
        let mut sidebar = column()
            .gap_1()
            .w(rems(11.))
            .flex_shrink_0()
            .p_2()
            .border_r_1()
            .border_color(rgb(palette(cx).border));
        sidebar = sidebar.child(self.tab_button(
            "nav-library",
            self.tr("shell-panel-library"),
            self.page == SettingsPage::Library,
            cx,
            |settings| settings.page = SettingsPage::Library,
        ));
        sidebar = sidebar.child(self.tab_button(
            "nav-playback-audio",
            self.tr("settings-playback-audio"),
            self.page == SettingsPage::Playback,
            cx,
            |settings| settings.page = SettingsPage::Playback,
        ));
        sidebar = sidebar.child(self.tab_button(
            "nav-interface",
            self.tr("settings-interface"),
            self.page == SettingsPage::Interface,
            cx,
            |settings| settings.page = SettingsPage::Interface,
        ));
        sidebar = sidebar.child(self.tab_button(
            "nav-visualizations",
            self.tr("settings-visualizations"),
            self.page == SettingsPage::Visualizations,
            cx,
            |settings| settings.page = SettingsPage::Visualizations,
        ));
        if self.page == SettingsPage::Visualizations {
            let mut children = column().pl_3().gap_1();
            for page in VisualPage::ALL {
                children = children.child(self.tab_button(
                    page.scroll_id(),
                    self.tr(page.label_id()),
                    self.visual_page == page,
                    cx,
                    move |settings| settings.visual_page = page,
                ));
            }
            sidebar = sidebar.child(children);
        }
        sidebar
    }

    pub(super) fn artwork_settings(&mut self, cx: &mut Context<Self>) -> Div {
        let colors = palette(cx);
        let style = self
            .dropdown_button(
                ChoiceSelect::new(
                    "artwork-style",
                    SettingChoice::ArtworkStyle(self.model.draft.artwork_style).label(&self.i18n),
                ),
                self.tr("settings-style"),
                Measured::ArtworkStyle,
                cx,
                |this, _, _| {
                    let values = ARTWORK_STYLES;
                    let selected = values
                        .iter()
                        .position(|value| *value == this.model.draft.artwork_style)
                        .unwrap_or(0);
                    this.open_setting_dropdown(
                        values
                            .into_iter()
                            .map(|value| {
                                let choice = SettingChoice::ArtworkStyle(value);
                                ChoiceItem::new(choice, choice.label(&this.i18n))
                            })
                            .collect(),
                        selected,
                    );
                },
            )
            .relative()
            .child(self.measurement(Measured::ArtworkStyle, cx));
        let mode = self
            .dropdown_button(
                ChoiceSelect::new(
                    "artwork-mode",
                    SettingChoice::ArtworkMode(self.model.draft.artwork_mode).label(&self.i18n),
                ),
                self.tr("settings-mode"),
                Measured::ArtworkMode,
                cx,
                |this, _, _| {
                    let values = [ArtworkMode::Static, ArtworkMode::Rotating];
                    let selected = values
                        .iter()
                        .position(|value| *value == this.model.draft.artwork_mode)
                        .unwrap_or(0);
                    this.open_setting_dropdown(
                        values
                            .into_iter()
                            .map(|value| {
                                let choice = SettingChoice::ArtworkMode(value);
                                ChoiceItem::new(choice, choice.label(&this.i18n))
                            })
                            .collect(),
                        selected,
                    );
                },
            )
            .relative()
            .child(self.measurement(Measured::ArtworkMode, cx));
        let direction = self
            .dropdown_button(
                ChoiceSelect::new(
                    "artwork-direction",
                    SettingChoice::ArtworkDirection(self.model.draft.artwork_direction)
                        .label(&self.i18n),
                ),
                self.tr("settings-direction"),
                Measured::ArtworkDirection,
                cx,
                |this, _, _| {
                    let values = [
                        ArtworkDirection::Clockwise,
                        ArtworkDirection::Counterclockwise,
                    ];
                    let selected = values
                        .iter()
                        .position(|value| *value == this.model.draft.artwork_direction)
                        .unwrap_or(0);
                    this.open_setting_dropdown(
                        values
                            .into_iter()
                            .map(|value| {
                                let choice = SettingChoice::ArtworkDirection(value);
                                ChoiceItem::new(choice, choice.label(&this.i18n))
                            })
                            .collect(),
                        selected,
                    );
                },
            )
            .relative()
            .child(self.measurement(Measured::ArtworkDirection, cx));
        let rotating = self.model.draft.artwork_mode == ArtworkMode::Rotating;
        column()
            .gap_3()
            .child(section_group(
                colors,
                self.tr(if matches!(self.model.target(), Target::Artwork(_)) {
                    "settings-this-panel"
                } else {
                    "settings-new-panel-defaults"
                }),
                row().child(
                    FormField::new(colors, self.tr("settings-style"), style)
                        .into_div()
                        .w(gpui::relative(0.5))
                        .min_w(rems(180. / 16.))
                        .pr_2(),
                ),
            ))
            .child(section_group(
                colors,
                self.tr("settings-animation"),
                column()
                    .gap_2()
                    .child(two_column(
                        FormField::new(colors, self.tr("settings-mode"), mode)
                            .into_div()
                            .min_w(rems(180. / 16.)),
                        div().min_w(rems(180. / 16.)).child(
                            FormField::new(
                                colors,
                                self.tr("settings-direction"),
                                disabled_control(colors, direction, !rotating),
                            )
                            .into_div()
                            .id("settings-artwork-direction-field"),
                        ),
                    ))
                    .child(two_column(
                        self.field_state(Field::ArtworkPeriodSeconds, cx),
                        div(),
                    )),
            ))
    }

    fn visualizer_display_settings(&mut self, cx: &mut Context<Self>) -> Div {
        let style_label: SharedString =
            visualization_style_label(&self.i18n, self.model.draft.default_visualizer_style).into();
        let style = self
            .dropdown_button(
                ChoiceSelect::new("default-visualizer-style", style_label),
                self.tr("settings-style"),
                Measured::DefaultVisualizerStyle,
                cx,
                |this, _, _| {
                    let values = AUDIO_VISUALIZER_STYLES;
                    let selected = values
                        .iter()
                        .position(|value| *value == this.model.draft.default_visualizer_style)
                        .unwrap_or(0);
                    this.open_setting_dropdown(
                        values
                            .into_iter()
                            .map(|value| {
                                let choice = SettingChoice::DefaultVisualizerStyle(value);
                                ChoiceItem::new(choice, choice.label(&this.i18n))
                            })
                            .collect(),
                        selected,
                    );
                },
            )
            .relative()
            .child(self.measurement(Measured::DefaultVisualizerStyle, cx));
        settings_card(
            palette(cx),
            self.info_label(
                palette(cx),
                self.tr("settings-new-panel-defaults"),
                "settings-visualizer-defaults-help",
            ),
            column()
                .gap_2()
                .child(
                    row().child(
                        FormField::new(palette(cx), self.tr("settings-style"), style)
                            .into_div()
                            .w(gpui::relative(0.5))
                            .min_w(rems(180. / 16.))
                            .pr_2(),
                    ),
                )
                .child(
                    row()
                        .flex_wrap()
                        .gap_2()
                        .when(
                            !matches!(
                                self.model.draft.default_visualizer_style,
                                AudioVisualizerStyle::Waveform | AudioVisualizerStyle::Spectrogram
                            ),
                            |controls| {
                                controls.child(visual_switch(
                                    &self.i18n,
                                    "default-visualizer-reference-lines",
                                    "",
                                    self.tr("shell-reference-lines"),
                                    self.model.draft.default_visualizer_reference_lines,
                                    cx,
                                    |config| {
                                        config.default_visualizer_reference_lines =
                                            !config.default_visualizer_reference_lines
                                    },
                                ))
                            },
                        )
                        .child(visual_switch(
                            &self.i18n,
                            "default-visualizer-labels",
                            "",
                            self.tr("shell-labels"),
                            self.model.draft.default_visualizer_labels,
                            cx,
                            |config| {
                                config.default_visualizer_labels = !config.default_visualizer_labels
                            },
                        )),
                ),
        )
    }

    fn shared_response_settings(&self, cx: &mut Context<Self>) -> Div {
        settings_card(
            palette(cx),
            self.tr("settings-reactive-response"),
            column()
                .gap_2()
                .child(caption(
                    palette(cx),
                    self.tr("settings-reactive-range-scope"),
                ))
                .child(self.single(Field::ReactiveDbRange, cx))
                .child(caption(
                    palette(cx),
                    self.tr("settings-reactive-response-scope"),
                ))
                .child(self.pair(
                    Field::ReactiveSensitivity,
                    Field::ReactiveBloomIntensity,
                    cx,
                )),
        )
    }

    fn visualizer_color_settings(&self, cx: &mut Context<Self>) -> Div {
        settings_card(
            palette(cx),
            self.tr("settings-colors"),
            column()
                .gap_2()
                .child(caption(
                    palette(cx),
                    self.tr("settings-effect-colors-scope"),
                ))
                .child(self.pair(Field::EffectPrimaryColor, Field::EffectSecondaryColor, cx)),
        )
    }

    pub(super) fn visual_settings(&mut self, cx: &mut Context<Settings>) -> Div {
        let title = self.tr(self.visual_page.label_id());
        let scope = div().text_sm().child(title);
        let content = match self.visual_page {
            VisualPage::General => {
                let palette_control = self
                    .dropdown_button(
                        ChoiceSelect::new(
                            "visual-palette",
                            visualization_palette_label(
                                &self.i18n,
                                self.model.draft.visualization_palette,
                            ),
                        )
                        .with_hint(self.tr("settings-appearance-help")),
                        self.tr("settings-color-scheme"),
                        Measured::SettingsStyle,
                        cx,
                        |this, _, _| {
                            let values = [
                                VisualizationPalette::Inferno,
                                VisualizationPalette::Magma,
                                VisualizationPalette::Viridis,
                                VisualizationPalette::Cividis,
                                VisualizationPalette::Grayscale,
                                VisualizationPalette::Deadbeef,
                            ];
                            let selected = values
                                .iter()
                                .position(|value| *value == this.model.draft.visualization_palette)
                                .unwrap_or(0);
                            this.open_setting_dropdown(
                                values
                                    .into_iter()
                                    .map(|value| {
                                        ChoiceItem::new(
                                            SettingChoice::Palette(value),
                                            visualization_palette_label(&this.i18n, value),
                                        )
                                    })
                                    .collect(),
                                selected,
                            );
                        },
                    )
                    .relative()
                    .child(self.measurement(Measured::SettingsStyle, cx));
                let fft = self
                    .dropdown_button(
                        ChoiceSelect::new(
                            "analysis-fft",
                            self.model.draft.analysis_fft_size.to_string(),
                        )
                        .with_hint(self.tr("settings-analysis-help")),
                        self.tr("settings-fft-size-samples"),
                        Measured::SettingsFft,
                        cx,
                        |this, _, _| {
                            let values = [512, 1024, 2048, 4096, 8192, 16384, 32768];
                            let selected = values
                                .iter()
                                .position(|value| *value == this.model.draft.analysis_fft_size)
                                .unwrap_or(0);
                            this.open_setting_dropdown(
                                values
                                    .into_iter()
                                    .map(|value| {
                                        ChoiceItem::new(
                                            SettingChoice::Fft(value),
                                            value.to_string(),
                                        )
                                    })
                                    .collect(),
                                selected,
                            );
                        },
                    )
                    .relative()
                    .child(self.measurement(Measured::SettingsFft, cx));
                let window = self
                    .dropdown_button(
                        ChoiceSelect::new(
                            "analysis-window",
                            SettingChoice::Window(self.model.draft.analysis_window)
                                .label(&self.i18n),
                        )
                        .with_hint(self.tr("settings-analysis-help")),
                        self.tr("settings-fft-window"),
                        Measured::SettingsWindow,
                        cx,
                        |this, _, _| {
                            let values = [
                                AnalysisWindow::Hann,
                                AnalysisWindow::BlackmanHarris,
                                AnalysisWindow::None,
                            ];
                            let selected = values
                                .iter()
                                .position(|value| *value == this.model.draft.analysis_window)
                                .unwrap_or(0);
                            this.open_setting_dropdown(
                                values
                                    .into_iter()
                                    .map(|value| {
                                        ChoiceItem::new(
                                            SettingChoice::Window(value),
                                            SettingChoice::Window(value).label(&this.i18n),
                                        )
                                    })
                                    .collect(),
                                selected,
                            );
                        },
                    )
                    .relative()
                    .child(self.measurement(Measured::SettingsWindow, cx));
                let signal = self
                    .dropdown_button(
                        ChoiceSelect::new(
                            "visualization-signal",
                            SettingChoice::Signal(self.model.draft.visualization_signal)
                                .label(&self.i18n),
                        )
                        .with_hint(self.tr("settings-visualization-signal-hint")),
                        self.tr("settings-visualization-signal"),
                        Measured::SettingsSignal,
                        cx,
                        |this, _, _| {
                            let values = [VisualizationSignal::Before, VisualizationSignal::After];
                            let selected = values
                                .iter()
                                .position(|value| *value == this.model.draft.visualization_signal)
                                .unwrap_or(1);
                            this.open_setting_dropdown(
                                values
                                    .into_iter()
                                    .map(|value| {
                                        ChoiceItem::new(
                                            SettingChoice::Signal(value),
                                            SettingChoice::Signal(value).label(&this.i18n),
                                        )
                                    })
                                    .collect(),
                                selected,
                            );
                        },
                    )
                    .relative()
                    .child(self.measurement(Measured::SettingsSignal, cx));
                column()
                    .gap_3()
                    .child(settings_card(
                        palette(cx),
                        self.tr("settings-appearance"),
                        column()
                            .gap_2()
                            .child(two_column(
                                self.field(Field::VisualizationBackground, cx)
                                    .min_w(rems(180. / 16.)),
                                FormField::new(
                                    palette(cx),
                                    self.tr("settings-color-scheme"),
                                    palette_control,
                                )
                                .into_div()
                                .min_w(rems(180. / 16.)),
                            ))
                            .id("settings-appearance-help")
                            .tooltip(text_tooltip(self.tr("settings-appearance-help")))
                            .child(two_column(
                                self.field(Field::VisualizationDbRange, cx),
                                div(),
                            ))
                            .child(two_column(
                                div().child(
                                    FormField::new(
                                        palette(cx),
                                        self.tr("settings-visualization-signal"),
                                        signal,
                                    )
                                    .into_div()
                                    .min_w(rems(180. / 16.))
                                    .id("settings-visualization-signal-help"),
                                ),
                                self.field(Field::GpuMaterialBudgetMib, cx),
                            ))
                            .child(self.pair(
                                Field::GpuFilterBudgetMib,
                                Field::GpuFilterMaxDepth,
                                cx,
                            ))
                            .child(row().child(visual_switch(
                                &self.i18n,
                                "settings-visualization-disabled",
                                "",
                                self.tr("settings-visualization-disabled"),
                                !self.model.draft.visualization_enabled,
                                cx,
                                |config| {
                                    config.visualization_enabled = !config.visualization_enabled
                                },
                            ))),
                    ))
                    .child(settings_card(
                        palette(cx),
                        self.tr("settings-frequency-analysis"),
                        column()
                            .gap_2()
                            .child(two_column(
                                FormField::new(
                                    palette(cx),
                                    self.tr("settings-fft-size-samples"),
                                    fft,
                                )
                                .into_div()
                                .min_w(rems(180. / 16.)),
                                FormField::new(palette(cx), self.tr("settings-fft-window"), window)
                                    .into_div()
                                    .min_w(rems(180. / 16.)),
                            ))
                            .child(self.single(Field::AnalysisRateHz, cx))
                            .id("settings-analysis-help")
                            .tooltip(text_tooltip(self.tr("settings-analysis-help"))),
                    ))
                    .child(self.visualizer_color_settings(cx))
                    .child(self.shared_response_settings(cx))
                    .child(self.visualizer_display_settings(cx))
            }
            VisualPage::Spectrum => {
                let style = self
                    .dropdown_button(
                        ChoiceSelect::new(
                            "spectrum-style",
                            spectrum_style_label(&self.i18n, self.model.draft.spectrum_style),
                        ),
                        self.tr("settings-style"),
                        Measured::SettingsStyle,
                        cx,
                        |this, _, _| {
                            let values = [
                                SpectrumStyle::Bars,
                                SpectrumStyle::Outline,
                                SpectrumStyle::Led,
                                SpectrumStyle::Line,
                                SpectrumStyle::Solid,
                            ];
                            let selected = values
                                .iter()
                                .position(|value| *value == this.model.draft.spectrum_style)
                                .unwrap_or(0);
                            this.open_setting_dropdown(
                                values
                                    .into_iter()
                                    .map(|value| {
                                        ChoiceItem::new(
                                            SettingChoice::SpectrumStyle(value),
                                            spectrum_style_label(&this.i18n, value),
                                        )
                                    })
                                    .collect(),
                                selected,
                            );
                        },
                    )
                    .relative()
                    .child(self.measurement(Measured::SettingsStyle, cx));
                let mode = SpectrumLayoutMode::from_layout(self.model.draft.spectrum_bar_layout);
                let layout = self
                    .dropdown_button(
                        ChoiceSelect::new("spectrum-bar-layout", self.tr(mode.label_id())),
                        self.tr("settings-spectrum-bar-layout"),
                        Measured::SpectrumLayout,
                        cx,
                        |this, _, _| {
                            let values = [SpectrumLayoutMode::Automatic, SpectrumLayoutMode::Fixed];
                            let mode = SpectrumLayoutMode::from_layout(
                                this.model.draft.spectrum_bar_layout,
                            );
                            this.open_setting_dropdown(
                                values
                                    .into_iter()
                                    .map(|value| {
                                        ChoiceItem::new(
                                            SettingChoice::SpectrumLayout(value),
                                            this.tr(value.label_id()),
                                        )
                                    })
                                    .collect(),
                                usize::from(mode == SpectrumLayoutMode::Fixed),
                            );
                        },
                    )
                    .relative()
                    .child(self.measurement(Measured::SpectrumLayout, cx));
                let layout = disabled_control(
                    palette(cx),
                    layout,
                    self.model.draft.spectrum_style == SpectrumStyle::Solid,
                );
                column()
                    .gap_3()
                    .child(settings_card(
                        palette(cx),
                        self.tr("settings-appearance"),
                        column()
                            .gap_2()
                            .child(two_column(
                                FormField::new(palette(cx), self.tr("settings-style"), style)
                                    .into_div()
                                    .min_w(rems(180. / 16.)),
                                FormField::new(
                                    palette(cx),
                                    self.tr("settings-spectrum-bar-layout"),
                                    layout,
                                )
                                .into_div()
                                .min_w(rems(180. / 16.)),
                            ))
                            .child(two_column(
                                self.spectrum_layout_field_state(cx),
                                self.field_state(Field::SpectrumGap, cx),
                            ))
                            .child(self.single(Field::SpectrumDbRange, cx))
                            .child(row().flex_wrap().child(visual_switch(
                                &self.i18n,
                                "spectrum-interpolate",
                                "",
                                self.tr("settings-frequency-interpolation"),
                                self.model.draft.spectrum_interpolate,
                                cx,
                                |config| config.spectrum_interpolate = !config.spectrum_interpolate,
                            ))),
                    ))
                    .child(settings_card(
                        palette(cx),
                        self.tr("settings-bar-motion"),
                        column()
                            .gap_2()
                            .child(self.pair(Field::SpectrumBarHold, Field::SpectrumBarGravity, cx))
                            .child(self.single(Field::SpectrumSmoothing, cx)),
                    ))
                    .child(settings_card(
                        palette(cx),
                        self.tr("settings-peak-markers"),
                        column()
                            .gap_2()
                            .child(row().child(visual_switch(
                                &self.i18n,
                                "spectrum-peaks",
                                "",
                                self.tr("settings-peak-markers"),
                                self.model.draft.spectrum_peaks,
                                cx,
                                |config| config.spectrum_peaks = !config.spectrum_peaks,
                            )))
                            .child(two_column(
                                self.field_state(Field::SpectrumHold, cx),
                                self.field_state(Field::SpectrumGravity, cx),
                            )),
                    ))
            }
            VisualPage::Spectrogram => column().gap_3().child(settings_card(
                palette(cx),
                self.tr("settings-display"),
                column()
                    .gap_2()
                    .child(self.pair(Field::SpectrogramDbRange, Field::SpectrogramHistory, cx))
                    .child(row().child(visual_switch(
                        &self.i18n,
                        "spectrogram-interpolate",
                        "",
                        self.tr("settings-frequency-interpolation"),
                        self.model.draft.spectrogram_interpolate,
                        cx,
                        |config| config.spectrogram_interpolate = !config.spectrogram_interpolate,
                    ))),
            )),
            VisualPage::BarsRings => column().gap_3().child(settings_card(
                palette(cx),
                self.tr("settings-bars-rings-section"),
                column()
                    .gap_2()
                    .child(self.pair(Field::RadialInnerDiameter, Field::RadialRotationSpeed, cx))
                    .child(self.pair(Field::RadialBarWidth, Field::RadialRingOpacity, cx))
                    .child(row().child(visual_switch(
                        &self.i18n,
                        "audio-visualizer-fade-idle",
                        "",
                        self.tr("settings-fade-when-idle"),
                        self.model.draft.radial_fade_when_idle,
                        cx,
                        |config| config.radial_fade_when_idle = !config.radial_fade_when_idle,
                    )))
                    .id("settings-bars-rings-help")
                    .tooltip(text_tooltip(self.tr("settings-visualizer-bars-rings-help"))),
            )),
            VisualPage::Oscilloscope => column()
                .gap_3()
                .child(settings_card(
                    palette(cx),
                    self.info_label(
                        palette(cx),
                        self.tr("settings-new-panel-defaults"),
                        "settings-oscilloscope-defaults-help",
                    ),
                    row()
                        .child(visual_switch(
                            &self.i18n,
                            "oscilloscope-overlay-channels",
                            "",
                            self.tr("shell-oscilloscope-shared-axes"),
                            self.model.draft.oscilloscope_overlay_channels,
                            cx,
                            |config| {
                                config.oscilloscope_overlay_channels =
                                    !config.oscilloscope_overlay_channels
                            },
                        ))
                        .child(
                            div()
                                .text_sm()
                                .child(self.tr("shell-oscilloscope-shared-axes")),
                        ),
                ))
                .child(settings_card(
                    palette(cx),
                    self.tr("settings-display"),
                    self.pair(Field::OscilloscopeTimeSpanMs, Field::OscilloscopeGain, cx),
                )),
            VisualPage::Waveform => column()
                .gap_3()
                .child(settings_card(
                    palette(cx),
                    self.tr("settings-appearance-interaction"),
                    column()
                        .gap_2()
                        .child(self.pair(Field::WaveformCursorColor, Field::WaveformGlow, cx))
                        .child(row().flex_wrap().gap_2().child(visual_switch(
                            &self.i18n,
                            "waveform-seek",
                            "",
                            self.tr("shell-waveform-seek"),
                            self.model.draft.waveform_seek_enabled,
                            cx,
                            |config| config.waveform_seek_enabled = !config.waveform_seek_enabled,
                        ))),
                ))
                .child(settings_card(
                    palette(cx),
                    self.tr("settings-amplitude-display"),
                    column()
                        .gap_2()
                        .child(self.pair(Field::WaveformRmsGain, Field::WaveformPeakGain, cx))
                        .child(self.single(Field::WaveformPeakGamma, cx))
                        .id("settings-amplitude-help")
                        .tooltip(text_tooltip(self.tr("settings-waveform-amplitude-help"))),
                )),
        };
        column().gap_3().child(scope).child(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext, Entity, InputEvent as _, Render, TestAppContext, VisualTestContext};

    struct RootsWindow(Entity<Settings>);

    impl Render for RootsWindow {
        fn render(&mut self, _: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .w(gpui::px(600.))
                .child(self.0.update(cx, |settings, cx| settings.library_roots(cx)))
        }
    }

    fn click(window: &mut gpui::Window, position: gpui::Point<gpui::Pixels>, cx: &mut gpui::App) {
        window.dispatch_event(
            gpui::MouseDownEvent {
                button: gpui::MouseButton::Left,
                position,
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        window.dispatch_event(
            gpui::MouseUpEvent {
                button: gpui::MouseButton::Left,
                position,
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
    }

    fn positions(
        handle: gpui::AnyWindowHandle,
        count: usize,
        cx: &mut TestAppContext,
    ) -> Vec<gpui::Point<gpui::Pixels>> {
        let mut window = VisualTestContext::from_window(handle, cx);
        (0..count)
            .map(|index| {
                window
                    .debug_bounds(
                        [
                            "settings-root-remove-0",
                            "settings-root-remove-1",
                            "settings-root-remove-2",
                        ][index],
                    )
                    .unwrap()
                    .center()
            })
            .collect()
    }

    #[gpui::test]
    fn retained_root_buttons_remove_only_their_original_paths(cx: &mut TestAppContext) {
        let (directory, _runtime, settings) = super::super::test_support::fixture(cx);
        let roots = ["a", "b", "c"].map(|name| directory.path().join(name));
        let window = cx.add_window({
            let settings = settings.clone();
            move |_, _| RootsWindow(settings)
        });
        let handle = window.into();
        for (count, clicks, remaining) in [
            (2, [1, 1], vec![roots[0].clone()]),
            (3, [1, 1], vec![roots[0].clone(), roots[2].clone()]),
            (3, [0, 1], vec![roots[2].clone()]),
        ] {
            settings.update(cx, |settings, _| {
                settings.page = SettingsPage::Library;
                settings.model.draft.library_roots = roots[..count].to_vec();
            });
            cx.update_window(handle, |_, window, cx| {
                window.set_rem_size(gpui::px(16.));
                window.draw(cx).clear(cx);
            })
            .unwrap();
            let positions = positions(handle, count, cx);
            cx.update_window(handle, |_, window, cx| {
                // Both inputs use the painted frame, even after the first edit.
                for index in clicks {
                    click(window, positions[index], cx);
                }
            })
            .unwrap();
            settings.read_with(cx, |settings, _| {
                assert_eq!(settings.model.draft.library_roots, remaining);
            });
        }
        cx.update_window(handle, |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        let fresh = positions(handle, 1, cx)[0];
        cx.update_window(handle, |_, window, cx| click(window, fresh, cx))
            .unwrap();
        settings.read_with(cx, |settings, _| {
            assert!(settings.model.draft.library_roots.is_empty());
        });
    }

    #[gpui::test]
    fn retained_root_button_cannot_edit_hidden_or_reopened_settings(cx: &mut TestAppContext) {
        let (directory, runtime, settings) = super::super::test_support::fixture(cx);
        let roots = vec![directory.path().join("music")];
        let window = cx.add_window({
            let settings = settings.clone();
            move |_, _| RootsWindow(settings)
        });
        let handle = window.into();
        for transition in ["hidden", "page", "session"] {
            settings.update(cx, |settings, _| {
                settings.active = true;
                settings.page = SettingsPage::Library;
                settings.model.draft.library_roots = roots.clone();
            });
            cx.update_window(handle, |_, window, cx| {
                window.set_rem_size(gpui::px(16.));
                window.draw(cx).clear(cx);
            })
            .unwrap();
            let position = positions(handle, 1, cx)[0];
            cx.update_window(handle, |_, window, cx| {
                settings.update(cx, |settings, _| match transition {
                    "hidden" => settings.active = false,
                    "page" => settings.page = SettingsPage::Interface,
                    "session" => {
                        settings
                            .model
                            .reset(&runtime.handle.editable_config_snapshot());
                        settings.model.draft.library_roots = roots.clone();
                    }
                    _ => unreachable!(),
                });
                click(window, position, cx);
            })
            .unwrap();
            settings.read_with(cx, |settings, _| {
                assert_eq!(settings.model.draft.library_roots, roots);
            });
        }
    }
}
