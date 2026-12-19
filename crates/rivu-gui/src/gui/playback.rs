//! Playback controls own their Core commands; the window owns pointer arbitration.
use super::{
    appearance::fonts::tabular_numbers,
    feature::FeatureContext,
    interaction::{Dragging, SeekCommit},
};
use crate::projection::GuiSnapshot;
use gpui::{AnyElement, Context, EventEmitter, Pixels, Point, Window, div, prelude::*, rems, rgb};
use rivu_presentation::keyboard::VOLUME_STEP;
use rivu_presentation::time::{display_duration, format_time};
use rivu_presentation::track::{playback_title, playback_title_changed};
use rivu_protocol::model::{Command, PlaybackState, PlaybackStatus, RepeatMode};
use rivu_ui::{
    IconButton, IconButtonDensity, IconButtonGroup, IconButtonStyle, Slider, SliderInput,
    SliderKey, caption, column, row,
};
use std::rc::Rc;

pub(super) enum PlaybackEvent {
    LocateQueue,
    SliderDown {
        dragging: Dragging,
        position: Point<Pixels>,
        alt: bool,
        queue_id: Option<u64>,
    },
    SliderKey {
        slider: Dragging,
        key: SliderKey,
        queue_id: Option<u64>,
    },
    Error(String),
}

pub(super) fn status_key(status: PlaybackStatus) -> &'static str {
    match status {
        PlaybackStatus::Playing => "gl-playing",
        PlaybackStatus::Paused => "gl-paused",
        PlaybackStatus::Stopped => "gl-stopped",
    }
}

pub(super) fn hold_normal_speed<T: 'static>(
    speed: f64,
    hold: fn(&mut T) -> &mut Option<gpui::Task<()>>,
    cx: &mut Context<T>,
) -> Option<gpui::Task<()>> {
    (speed == 1.0).then(|| {
        let timer = cx
            .background_executor()
            .timer(std::time::Duration::from_secs(1));
        cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |this, cx| {
                *hold(this) = None;
                cx.notify();
            });
        })
    })
}

pub(super) fn speed_badge(
    theme: &'static rivu_format::palette::Palette,
    speed: f64,
    cx: &gpui::App,
) -> gpui::Div {
    caption(theme, format!("{speed:.2}×"))
        .font_features(tabular_numbers())
        .text_color(rgb(theme.accent))
        .bg(crate::gui::appearance::material::surface(cx).fill(theme.selected))
        .rounded(rems(0.5))
        .px_2()
        .py_1()
        .whitespace_nowrap()
        .flex_shrink_0()
}

pub(in crate::gui) fn seekable_duration(playback: &PlaybackState) -> Option<f64> {
    (playback.status != PlaybackStatus::Stopped)
        .then_some(playback.duration)
        .flatten()
        .filter(|value| value.is_finite() && *value > 0.)
}

pub(super) fn seek_slider_delta(key: SliderKey) -> f64 {
    use rivu_presentation::keyboard::SEEK_STEP_SECONDS;
    match key {
        SliderKey::Decrease => -SEEK_STEP_SECONDS,
        SliderKey::Increase => SEEK_STEP_SECONDS,
        SliderKey::Start | SliderKey::End => unreachable!("relative seek key required"),
    }
}

fn slider_command(
    slider: Dragging,
    key: SliderKey,
    queue_id: Option<u64>,
    current_queue_id: Option<u64>,
    playback: &PlaybackState,
) -> Option<Command> {
    match slider {
        Dragging::Seek(_) => {
            // Match pointer seeking: an active source, known duration and queue occurrence are required.
            let queue_id = queue_id?;
            if Some(queue_id) != current_queue_id {
                return None;
            }
            let duration = seekable_duration(playback)?;
            Some(match key {
                SliderKey::Start => Command::SeekQueue {
                    queue_id,
                    seconds: 0.,
                },
                SliderKey::End => Command::SeekQueue {
                    queue_id,
                    seconds: duration,
                },
                SliderKey::Decrease | SliderKey::Increase => Command::SeekRelative {
                    queue_id,
                    delta: seek_slider_delta(key),
                },
            })
        }
        Dragging::Volume(_) => Some(match key {
            SliderKey::Start => Command::Volume { value: 0. },
            SliderKey::End => Command::Volume { value: 1. },
            SliderKey::Decrease | SliderKey::Increase => Command::AdjustVolume {
                delta: if key == SliderKey::Increase {
                    VOLUME_STEP
                } else {
                    -VOLUME_STEP
                },
            },
        }),
        Dragging::Split(_) => None,
    }
}

/// Pointer volume is absolute: keep one command in flight and only its latest successor.
#[derive(Default)]
struct VolumeIntent {
    in_flight: Option<f32>,
    superseded: bool,
    next: Option<f32>,
    waiting: Option<futures::future::AbortHandle>,
}

impl VolumeIntent {
    /// Returns the value to send now; later values wait as one replaceable target.
    fn request(&mut self, value: f32) -> Option<f32> {
        match self.in_flight {
            None => {
                self.in_flight = Some(value);
                Some(value)
            }
            Some(sent) => {
                self.next = (self.superseded || value != sent).then_some(value);
                None
            }
        }
    }

    /// Completion of the in-flight command releases the latest waiting target.
    fn finish(&mut self) -> Option<f32> {
        self.waiting = None;
        self.in_flight = self.next.take();
        self.superseded = false;
        self.in_flight
    }

    /// A relative key intent must not be overwritten by an older unsent pointer value.
    fn discard_next(&mut self) {
        if let Some(waiting) = self.waiting.take() {
            waiting.abort();
        }
        self.next = None;
        self.superseded = self.in_flight.is_some();
    }

    fn target(&self) -> Option<f32> {
        self.next.or(self.in_flight.filter(|_| !self.superseded))
    }
}

pub(super) struct Playback {
    context: FeatureContext,
    state: Rc<GuiSnapshot>,
    title: Option<gpui::SharedString>,
    speed_hold: Option<gpui::Task<()>>,
    seek_preview: Option<f64>,
    dragging: Option<Dragging>,
    volume: VolumeIntent,
    output_details: Option<u64>,
    output_scope: rivu_ui::FocusScope,
    output_return_focus: Option<gpui::FocusHandle>,
}

impl EventEmitter<PlaybackEvent> for Playback {}

impl Playback {
    pub(super) fn new(context: FeatureContext, cx: &mut Context<Self>) -> Self {
        let state = context.snapshot();
        let title = state
            .current_track()
            .map(|track| playback_title(track).into_owned().into());
        Self {
            context,
            state,
            title,
            speed_hold: None,
            seek_preview: None,
            dragging: None,
            volume: VolumeIntent::default(),
            output_details: None,
            output_scope: rivu_ui::FocusScope::new(cx),
            output_return_focus: None,
        }
    }

    pub(super) fn reconcile(&mut self, state: Rc<GuiSnapshot>, cx: &mut Context<Self>) {
        if Rc::ptr_eq(&self.state, &state) {
            return;
        }
        let title_changed = match (self.state.current_track(), state.current_track()) {
            (Some(old), Some(new)) => playback_title_changed(old, new),
            (None, None) => false,
            _ => true,
        };
        if title_changed {
            self.title = state
                .current_track()
                .map(|track| playback_title(track).into_owned().into());
        }
        let track_changed = match (self.state.current_track(), state.current_track()) {
            (Some(old), Some(new)) => {
                old.id != new.id
                    || title_changed
                    || old.artist != new.artist
                    || old.album != new.album
                    || old.duration != new.duration
                    || old.favorite != new.favorite
            }
            (None, None) => false,
            _ => true,
        };
        let changed = self.state.playback != state.playback
            || self.state.queue.current_id != state.queue.current_id
            || self.state.queue.current_position != state.queue.current_position
            || self.state.queue.total != state.queue.total
            || track_changed;
        if self.state.playback.speed != state.playback.speed {
            self.speed_hold =
                hold_normal_speed(state.playback.speed, |this| &mut this.speed_hold, cx);
        }
        self.state = state;
        if changed {
            cx.notify();
        }
    }

    pub(super) fn set_interaction(
        &mut self,
        seek_preview: Option<f64>,
        dragging: Option<Dragging>,
        cx: &mut Context<Self>,
    ) {
        // Split drags have no playback visual state. Keep their lifecycle in the window.
        let dragging = dragging.filter(|dragging| !matches!(dragging, Dragging::Split(_)));
        let same_drag = match (self.dragging, dragging) {
            (None, None) => true,
            (Some(Dragging::Seek(old)), Some(Dragging::Seek(new)))
            | (Some(Dragging::Volume(old)), Some(Dragging::Volume(new))) => old == new,
            _ => false,
        };
        if self.seek_preview == seek_preview && same_drag {
            return;
        }
        self.seek_preview = seek_preview;
        self.dragging = dragging;
        cx.notify();
    }

    pub(super) fn commit_seek(&mut self, seek: SeekCommit, cx: &mut Context<Self>) {
        self.send(
            Command::SeekQueue {
                queue_id: seek.queue_id,
                seconds: seek.seconds,
            },
            cx,
        );
    }

    pub(super) fn set_volume(&mut self, value: f32, cx: &mut Context<Self>) {
        if self.volume.target().map_or_else(
            || !self.volume.superseded && self.state.playback.volume == value,
            |target| target == value,
        ) {
            return;
        }
        if let Some(value) = self.volume.request(value) {
            self.dispatch_volume(value, cx);
        }
        cx.notify();
    }

    fn displayed_volume(&self) -> f32 {
        self.volume.target().unwrap_or(self.state.playback.volume)
    }

    fn dispatch_volume(&mut self, value: f32, cx: &mut Context<Self>) {
        use futures::future::{AbortHandle, Abortable, Either};

        let handle = self.context.handle();
        let delivery = match handle.enqueue_command(Command::Volume { value }) {
            Ok(receipt) => Either::Left(async move { Some(receipt.await) }),
            Err(_) => {
                let handle = handle.clone();
                let (abort, registration) = AbortHandle::new_pair();
                self.volume.waiting = Some(abort);
                Either::Right(async move {
                    Abortable::new(
                        handle.request_command(Command::Volume { value }),
                        registration,
                    )
                    .await
                    .ok()
                })
            }
        };
        cx.spawn(async move |this, cx| {
            let delivery = delivery.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(Err(error)) = delivery.map(|delivery| delivery.observed_result()) {
                    cx.emit(PlaybackEvent::Error(error));
                }
                if let Some(next) = this.volume.finish() {
                    this.dispatch_volume(next, cx);
                }
                this.reconcile(this.context.snapshot(), cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn slider_key(
        &mut self,
        slider: Dragging,
        key: SliderKey,
        queue_id: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        self.reconcile(self.context.snapshot(), cx);
        if let Some(command) = slider_command(
            slider,
            key,
            queue_id,
            self.state.queue.current_id,
            &self.state.playback,
        ) {
            self.send(command, cx);
        }
    }

    pub(super) fn send(&mut self, command: Command, cx: &mut Context<Self>) {
        let volume = matches!(
            &command,
            Command::AdjustVolume { .. } | Command::Volume { .. }
        );
        match self.context.handle().send(command) {
            Ok(()) if volume => self.volume.discard_next(),
            Ok(()) => {}
            Err(error) => cx.emit(PlaybackEvent::Error(format!("{error:#}"))),
        }
        cx.notify();
    }

    pub(super) fn render_panel(
        &mut self,
        panel_id: u64,
        seek_measurement: AnyElement,
        volume_measurement: AnyElement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = rivu_ui::theme::palette(cx);
        let track = self.state.current_track();
        let title = self
            .title
            .clone()
            .unwrap_or_else(|| self.context.tr("gl-choose-track"));
        let artist = track.map(|track| track.artist.clone()).unwrap_or_default();
        let album = track.map(|track| track.album.clone()).unwrap_or_default();
        let status = self.context.tr(status_key(self.state.playback.status));
        let duration = display_duration(
            self.state.playback.duration,
            track.and_then(|track| track.duration),
        );
        let preview_position = self.seek_preview.unwrap_or(self.state.playback.position);
        let progress = duration
            .filter(|duration| *duration > 0.)
            .map_or(0., |duration| (preview_position / duration) as f32);
        let seek_enabled = self.state.queue.current_id.is_some()
            && seekable_duration(&self.state.playback).is_some();
        let queue_id = self.state.queue.current_id;
        let seek = Slider::new(
            ("seek", panel_id),
            progress,
            self.context.tr("gl-seek-position"),
        )
        .disabled(!seek_enabled)
        .dragging(matches!(self.dragging, Some(Dragging::Seek(id)) if id == panel_id))
        .render(cx, move |_, input, _, cx| {
            cx.emit(Self::slider_event(
                Dragging::Seek(panel_id),
                input,
                queue_id,
            ));
        })
        .child(seek_measurement);
        let volume_focus = window
            .use_keyed_state(("volume-focus", panel_id), cx, |_, cx| cx.focus_handle())
            .read(cx)
            .clone();
        let volume_dragging = matches!(self.dragging, Some(Dragging::Volume(id)) if id == panel_id);
        let displayed_volume = self.displayed_volume();
        let show_volume_value = volume_dragging
            || (volume_focus.is_focused(window) && window.last_input_was_keyboard());
        let volume = Slider::new(
            ("volume", panel_id),
            displayed_volume,
            self.context.tr("gl-volume-level"),
        )
        .dragging(volume_dragging)
        .render(cx, move |_, input, _, cx| {
            cx.emit(Self::slider_event(Dragging::Volume(panel_id), input, None));
        })
        .track_focus(&volume_focus)
        .child(volume_measurement)
        .when(show_volume_value, |view| {
            view.child(gpui::deferred(
                gpui::anchored()
                    .anchor(gpui::Anchor::BottomLeft)
                    .offset(gpui::point(gpui::px(0.), gpui::px(-4.)))
                    .snap_to_window_with_margin(gpui::px(4.))
                    .child(
                        rivu_ui::tooltip_surface(window, cx, 8.)
                            .whitespace_nowrap()
                            .child(format!("{:.0}%", displayed_volume * 100.)),
                    ),
            ))
        });
        let repeat_label = self.context.tr(match self.state.playback.repeat {
            RepeatMode::Off => "gl-repeat-off",
            RepeatMode::All => "gl-repeat-all",
            RepeatMode::One => "gl-repeat-one",
        });
        let navigation = rivu_presentation::navigation::Navigation::availability(
            &self.state.queue,
            &self.state.playback,
        );
        let controls = row()
            .gap_2()
            .flex_shrink_0()
            .justify_center()
            .child(
                IconButton::new(
                    ("shuffle", panel_id),
                    "󰒟",
                    self.context.tr(if self.state.playback.shuffle {
                        "gl-shuffle-on"
                    } else {
                        "gl-shuffle-off"
                    }),
                )
                .surface(crate::gui::appearance::material::surface(cx))
                .toggled(self.state.playback.shuffle)
                .build(
                    IconButtonStyle::Quiet,
                    IconButtonDensity::Regular,
                    cx,
                    |this, _, cx| this.send(Command::ToggleShuffle, cx),
                )
                .aspect_square()
                .rounded_full(),
            )
            .child(
                IconButtonGroup::new(IconButtonStyle::Quiet, IconButtonDensity::Regular)
                    .surface(crate::gui::appearance::material::surface(cx))
                    .button_with(
                        IconButton::new(
                            ("previous", panel_id),
                            "󰒮",
                            self.context.tr("gl-previous-track"),
                        )
                        .enabled(navigation.previous),
                        cx,
                        |this, _, cx| this.send(Command::Previous, cx),
                        |button| {
                            button
                                .min_w(rems(2.))
                                .min_h(rems(2.))
                                .text_lg()
                                .aspect_square()
                                .rounded_full()
                        },
                    )
                    .button_with(
                        IconButton::new(
                            ("toggle", panel_id),
                            if self.state.playback.status == PlaybackStatus::Playing {
                                "󰏤"
                            } else {
                                ""
                            },
                            format!(
                                "{} · {}",
                                status,
                                self.context.tr(
                                    if self.state.playback.status == PlaybackStatus::Playing {
                                        "gl-pause"
                                    } else {
                                        "gl-play"
                                    },
                                ),
                            ),
                        ),
                        cx,
                        |this, _, cx| this.send(Command::Toggle, cx),
                        |button| {
                            button
                                .min_w(rems(2.5))
                                .min_h(rems(2.5))
                                .text_xl()
                                .bg(rgb(theme.accent))
                                .text_color(rgb(theme.on_accent))
                                .group_hover("control", |style| style.bg(rgb(theme.accent_hover)))
                                .focus(|style| style.border_color(rgb(theme.text)))
                                .aspect_square()
                                .rounded_full()
                        },
                    )
                    .button_with(
                        IconButton::new(("next", panel_id), "󰒭", self.context.tr("gl-next-track"))
                            .enabled(navigation.next),
                        cx,
                        |this, _, cx| this.send(Command::Next, cx),
                        |button| {
                            button
                                .min_w(rems(2.))
                                .min_h(rems(2.))
                                .text_lg()
                                .aspect_square()
                                .rounded_full()
                        },
                    )
                    .into_div(),
            )
            .child(
                IconButton::new(
                    ("repeat", panel_id),
                    if self.state.playback.repeat == RepeatMode::One {
                        "󰑘"
                    } else {
                        "󰑖"
                    },
                    repeat_label.clone(),
                )
                .surface(crate::gui::appearance::material::surface(cx))
                .selected(self.state.playback.repeat != RepeatMode::Off)
                .build_with(
                    IconButtonStyle::Quiet,
                    IconButtonDensity::Regular,
                    cx,
                    |this, _, cx| this.send(Command::CycleRepeat, cx),
                    |button| {
                        button
                            .aspect_square()
                            .rounded_full()
                            .aria_value(repeat_label)
                    },
                ),
            )
            .when(
                self.state.playback.speed != 1.0 || self.speed_hold.is_some(),
                |view| {
                    view.child(
                        speed_badge(theme, self.state.playback.speed, cx)
                            .id(("playback-speed", panel_id))
                            .tooltip(rivu_ui::text_tooltip(self.context.tr("gl-playback-speed"))),
                    )
                },
            );
        let volume_control = row()
            .id(("volume-control", panel_id))
            .gap_1()
            .w(gpui::rems(9.))
            .max_w(gpui::relative(1.))
            .flex_shrink_0()
            .child(
                div()
                    .id(("volume-label", panel_id))
                    .flex_shrink_0()
                    .text_lg()
                    .text_color(rgb(theme.muted))
                    .font_family(super::appearance::fonts::SYMBOLS_FAMILY)
                    .font_size_scale(1.)
                    .child("󰕾"),
            )
            .child(div().flex_1().min_w_0().child(volume))
            .when(!show_volume_value, |control| {
                control.tooltip(rivu_ui::text_tooltip(format!(
                    "{:.0}%",
                    displayed_volume * 100.
                )))
            });
        let scroll = self
            .context
            .scroll
            .borrow_mut()
            .content(("transport", panel_id));
        let icon_scale = rivu_ui::theme::font_size_scale(cx);
        let missing_metadata = |view: gpui::Stateful<gpui::Div>| {
            view.size(gpui::rems(icon_scale))
                .flex()
                .items_center()
                .justify_center()
                .text_size(gpui::rems(1.))
                .font_size_scale(icon_scale)
                .line_height(gpui::relative(1.))
                .text_color(rgb(theme.muted).alpha(0.6))
        };
        let output_popup = self.output_popup(panel_id, window, cx);
        column()
            .id(("transport-panel", panel_id))
            .size_full()
            .min_w_0()
            .min_h_0()
            .gap_1()
            .overflow_y_scroll()
            .track_scroll(&scroll)
            .child(rivu_ui::panel_heading_row(
                div()
                    .min_w_0()
                    .text_xl()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .truncate()
                    .child(title),
                rivu_ui::panel_header_actions()
                    .child(
                        div()
                            .relative()
                            .child(
                                IconButton::new(
                                    ("audio-output-details", panel_id),
                                    "󰋽",
                                    self.context.tr("audio-output"),
                                )
                                .surface(crate::gui::appearance::material::surface(cx))
                                .build_with(
                                    IconButtonStyle::Bare,
                                    IconButtonDensity::Compact,
                                    cx,
                                    move |this, window, cx| {
                                        if this.output_details == Some(panel_id) {
                                            this.close_output_details(window, cx);
                                        } else {
                                            this.output_return_focus = window.focused(cx);
                                            this.output_details = Some(panel_id);
                                            this.output_scope.focus(window, cx);
                                            cx.notify();
                                        }
                                    },
                                    |control| {
                                        control
                                            .p_0()
                                            .min_w_0()
                                            .min_h_0()
                                            .text_color(rgb(theme.muted).alpha(0.4))
                                            .group_hover("control", |style| {
                                                style
                                                    .bg(gpui::transparent_black())
                                                    .text_color(rgb(theme.text))
                                            })
                                            .focus_visible(|style| {
                                                style.text_color(rgb(theme.text))
                                            })
                                    },
                                ),
                            )
                            .when_some(output_popup, |view, popup| view.child(popup)),
                    )
                    .child(
                        IconButton::new(
                            ("playback-locate", panel_id),
                            "",
                            self.context.tr("gl-locate-playing-entry"),
                        )
                        .surface(crate::gui::appearance::material::surface(cx))
                        .enabled(self.state.queue.current_id.is_some())
                        .build_with(
                            IconButtonStyle::Bare,
                            IconButtonDensity::Compact,
                            cx,
                            |this, _, cx| {
                                if this.state.queue.current_id.is_some() {
                                    cx.emit(PlaybackEvent::LocateQueue);
                                }
                            },
                            |control| {
                                control
                                    .p_0()
                                    .min_w_0()
                                    .min_h_0()
                                    .text_color(rgb(theme.muted).alpha(0.4))
                                    .when(self.state.queue.current_id.is_some(), |control| {
                                        control
                                            .group_hover("control", |style| {
                                                style
                                                    .bg(gpui::transparent_black())
                                                    .text_color(rgb(theme.text))
                                            })
                                            .focus_visible(|style| {
                                                style.text_color(rgb(theme.text))
                                            })
                                    })
                            },
                        ),
                    ),
            ))
            .child(
                row()
                    .gap_1()
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .when_some(track, |view, track| {
                        let track_id = track.id;
                        let favorite = track.favorite;
                        view.child(
                            super::components::track::favorite_button(
                                ("playback-favorite", panel_id),
                                favorite,
                                |key| self.context.tr(key),
                            )
                            .surface(crate::gui::appearance::material::surface(cx))
                            .build_with(
                                IconButtonStyle::Bare,
                                IconButtonDensity::Compact,
                                cx,
                                move |this, _, cx| {
                                    this.send(
                                        Command::ToggleFavorite {
                                            track_ids: vec![track_id],
                                        },
                                        cx,
                                    );
                                },
                                |control| {
                                    control
                                        .p_0()
                                        .min_w_0()
                                        .min_h_0()
                                        .focus_visible(|style| {
                                            style.text_color(rgb(if favorite {
                                                theme.accent
                                            } else {
                                                theme.secondary
                                            }))
                                        })
                                        .group_hover("control", |style| {
                                            style.text_color(rgb(if favorite {
                                                theme.accent
                                            } else {
                                                theme.secondary
                                            }))
                                        })
                                },
                            ),
                        )
                    })
                    .child(
                        row()
                            .items_center()
                            .gap_1()
                            .text_sm()
                            .line_height(gpui::relative(1.25))
                            .flex_1()
                            .min_w_0()
                            .child(
                                super::components::track::metadata_text(
                                    theme,
                                    ("playback-artist", panel_id).into(),
                                    &artist,
                                    "󰠃",
                                    self.context.i18n.text("gl-artist-missing"),
                                )
                                .text_sm()
                                .when(!artist.trim().is_empty(), |view| {
                                    view.text_color(rgb(theme.text))
                                })
                                .when(artist.trim().is_empty(), missing_metadata),
                            )
                            .child(caption(theme, "·").text_sm().flex_shrink_0())
                            .child(
                                super::components::track::metadata_text(
                                    theme,
                                    ("playback-album", panel_id).into(),
                                    &album,
                                    "󰀥",
                                    self.context.i18n.text("gl-album-missing"),
                                )
                                .text_sm()
                                .when(!album.trim().is_empty(), |view| {
                                    view.text_color(rgb(theme.secondary))
                                })
                                .when(album.trim().is_empty(), missing_metadata),
                            ),
                    )
                    .child(
                        caption(
                            theme,
                            format!(
                                "{} / {}",
                                format_time(preview_position),
                                duration.map_or("—".into(), format_time)
                            ),
                        )
                        .font_features(tabular_numbers())
                        .whitespace_nowrap()
                        .flex_shrink_0(),
                    ),
            )
            .child(seek)
            .child(
                row()
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .id(("transport-controls", panel_id))
                    .overflow_x_scroll()
                    .justify_between()
                    .child(controls)
                    .child(volume_control),
            )
            .into_any_element()
    }

    fn close_output_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.output_details = None;
        if let Some(focus) = self.output_return_focus.take() {
            focus.focus(window, cx);
        }
        cx.notify();
    }

    fn output_popup(
        &self,
        panel_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.output_details != Some(panel_id) {
            return None;
        }
        let theme = rivu_ui::theme::palette(cx);
        let inset = window.rem_size();
        let mut details = column().gap_2().flex_shrink_0().child(
            row()
                .justify_between()
                .flex_shrink_0()
                .border_b_1()
                .border_color(rgb(theme.border))
                .pb_2()
                .child(caption(theme, self.context.tr("audio-output")))
                .child(
                    row()
                        .gap_1()
                        .child(
                            IconButton::new(
                                ("audio-output-copy", panel_id),
                                "⧉",
                                self.context.tr("audio-output-copy"),
                            )
                            .build(
                                IconButtonStyle::Bare,
                                IconButtonDensity::Compact,
                                cx,
                                |this, _, cx| {
                                    let text = rivu_presentation::audio_output::output_text(
                                        this.state.playback.audio_output.as_deref(),
                                        &this.context.i18n,
                                    );
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                                },
                            ),
                        )
                        .child(
                            IconButton::new(
                                ("audio-output-close", panel_id),
                                "×",
                                self.context.tr("audio-output-close"),
                            )
                            .build(
                                IconButtonStyle::Bare,
                                IconButtonDensity::Compact,
                                cx,
                                |this, window, cx| this.close_output_details(window, cx),
                            ),
                        ),
                ),
        );
        if let Some(state) = self.state.playback.audio_output.as_deref() {
            let section = |title, body: gpui::Div| {
                column()
                    .gap_1()
                    .min_w_0()
                    .child(
                        div()
                            .id(title)
                            .role(gpui::Role::Heading)
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(theme.text))
                            .child(self.context.tr(title)),
                    )
                    .child(body.pl(rems(1.)))
            };
            let facts = || column().min_w_0().gap_1();
            let mut output = facts();
            let mut pipewire = facts();
            let mut levels = facts();
            let mut buffer = facts();
            let mut conversion = String::new();
            rivu_presentation::audio_output::visit_output_fields(
                state,
                &self.context.i18n,
                |key, value| {
                    // The shared formatter emits conversion before quality.
                    if key == "audio-stream-rate-conversion" {
                        conversion = value;
                        return;
                    }
                    let value = if key == "audio-stream-resample-quality" {
                        conversion.push_str(" · ");
                        conversion.push_str(&value);
                        std::mem::take(&mut conversion)
                    } else {
                        value
                    };
                    let label = match key {
                        "audio-graph-clock" => "audio-popup-graph-clock",
                        "audio-stream-resample-quality" => "audio-popup-resample-quality",
                        "audio-remix" => "audio-popup-remix",
                        "audio-underruns" => "audio-popup-underruns-segment",
                        "audio-session-underruns" => "audio-popup-underruns-session",
                        _ => key,
                    };
                    let field = column()
                        .min_w_0()
                        .gap_0p5()
                        .line_height(gpui::relative(1.25))
                        .child(caption(theme, self.context.tr(label)).whitespace_normal())
                        .child(
                            div()
                                .min_w_0()
                                .pl(rems(1.))
                                .text_sm()
                                .whitespace_normal()
                                .child(value),
                        );
                    let group = match key {
                        "audio-graph-clock" | "audio-stream-resample-quality" | "audio-remix" => {
                            &mut pipewire
                        }
                        "audio-processing"
                        | "audio-master-gain"
                        | "audio-replaygain"
                        | "audio-source-loudness"
                        | "audio-peaks"
                        | "audio-overs" => &mut levels,
                        "audio-buffer"
                        | "audio-wait"
                        | "audio-underruns"
                        | "audio-session-underruns"
                        | "audio-last-underrun" => &mut buffer,
                        _ => &mut output,
                    };
                    group.extend([field.into_any_element()]);
                },
            );
            details = details
                .child(section("audio-popup-output", output))
                .child(section("audio-popup-pipewire", pipewire))
                .child(section("audio-popup-levels", levels))
                .child(section("audio-popup-buffer", buffer));
            details = details.child(
                caption(theme, self.context.tr("audio-output-note"))
                    .text_xs()
                    .whitespace_normal()
                    .flex_shrink_0(),
            );
        } else {
            details = details.child(caption(theme, self.context.tr("audio-output-empty")));
        }
        let scroll = self
            .context
            .scroll
            .borrow_mut()
            .content(("audio-output", panel_id));
        let popup = self.output_scope.surface(
            rivu_ui::Popover::surface(cx, ("audio-output-popup", panel_id))
                .role(gpui::Role::Dialog)
                .flex()
                .flex_col()
                .w(rems(34.))
                .max_w((window.viewport_size().width - inset).max(gpui::px(0.)))
                .max_h((window.viewport_size().height - inset).max(gpui::px(0.)))
                .p_3()
                .rounded_md()
                .overflow_y_scroll()
                .track_scroll(&scroll)
                .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_output_details(window, cx);
                        cx.stop_propagation();
                    }
                }))
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.output_details = None;
                    this.output_return_focus = None;
                    cx.notify();
                    cx.stop_propagation();
                }))
                .child(details),
        );
        Some(
            gpui::deferred(
                gpui::anchored()
                    .anchor(gpui::Anchor::BottomRight)
                    .snap_to_window_with_margin(gpui::px(4.))
                    .child(popup),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }

    fn slider_event(
        dragging: Dragging,
        input: SliderInput,
        queue_id: Option<u64>,
    ) -> PlaybackEvent {
        match input {
            SliderInput::PointerDown { position, alt } => PlaybackEvent::SliderDown {
                dragging,
                position,
                alt,
                queue_id,
            },
            SliderInput::Key(key) => PlaybackEvent::SliderKey {
                slider: dragging,
                key,
                queue_id,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_volume_keeps_one_command_in_flight_and_delivers_the_latest_target() {
        let mut intent = VolumeIntent::default();
        assert_eq!(intent.request(0.2), Some(0.2));
        for value in [0.3, 0.4, 0.5] {
            assert_eq!(intent.request(value), None);
        }
        assert_eq!(intent.target(), Some(0.5));
        // Only the latest waiting value follows the acknowledged command.
        assert_eq!(intent.finish(), Some(0.5));
        assert_eq!(intent.finish(), None);
        assert_eq!(intent.target(), None);

        // Returning to the in-flight value leaves nothing extra to send.
        assert_eq!(intent.request(0.6), Some(0.6));
        assert_eq!(intent.request(0.7), None);
        assert_eq!(intent.request(0.6), None);
        assert_eq!(intent.finish(), None);

        // A key intent supersedes an unsent pointer value, not the active command.
        assert_eq!(intent.request(0.1), Some(0.1));
        assert_eq!(intent.request(0.9), None);
        intent.discard_next();
        assert_eq!(intent.target(), None);
        assert_eq!(intent.request(0.1), None);
        assert_eq!(intent.finish(), Some(0.1));
        assert_eq!(intent.finish(), None);
    }

    #[test]
    fn seek_keys_target_only_the_rendered_queue_occurrence_with_a_playable_duration() {
        let mut state = PlaybackState {
            status: PlaybackStatus::Playing,
            position: 12.,
            duration: Some(42.),
            ..Default::default()
        };
        let command = |key, rendered, current, state: &PlaybackState| {
            let PlaybackEvent::SliderKey {
                slider,
                key,
                queue_id,
            } = Playback::slider_event(Dragging::Seek(3), SliderInput::Key(key), rendered)
            else {
                panic!("seek key event");
            };
            slider_command(slider, key, queue_id, current, state)
        };
        for (key, expected) in [
            (
                SliderKey::Start,
                Command::SeekQueue {
                    queue_id: 10,
                    seconds: 0.,
                },
            ),
            (
                SliderKey::End,
                Command::SeekQueue {
                    queue_id: 10,
                    seconds: 42.,
                },
            ),
            (
                SliderKey::Decrease,
                Command::SeekRelative {
                    queue_id: 10,
                    delta: -5.,
                },
            ),
            (
                SliderKey::Increase,
                Command::SeekRelative {
                    queue_id: 10,
                    delta: 5.,
                },
            ),
        ] {
            // Occurrences, not track IDs: a repeated copy of the same song is new.
            for (rendered, current) in [(None, Some(10)), (Some(10), Some(11)), (Some(10), None)] {
                assert!(command(key, rendered, current, &state).is_none());
            }
            for duration in [
                None,
                Some(0.),
                Some(-1.),
                Some(f64::INFINITY),
                Some(f64::NAN),
            ] {
                state.duration = duration;
                assert!(command(key, Some(10), Some(10), &state).is_none());
            }
            state.duration = Some(42.);
            state.status = PlaybackStatus::Stopped;
            assert!(command(key, Some(10), Some(10), &state).is_none());
            for status in [PlaybackStatus::Paused, PlaybackStatus::Playing] {
                state.status = status;
                let actual = command(key, Some(10), Some(10), &state).unwrap();
                // `Command` has no `PartialEq`; its derived `Debug` spells every field.
                assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
            }
        }
    }

    #[test]
    fn volume_keys_remain_available_without_a_playable_format_or_queue() {
        let state = PlaybackState {
            duration: None,
            volume: 0.5,
            ..Default::default()
        };
        for (key, expected) in [
            (SliderKey::Start, Command::Volume { value: 0. }),
            (SliderKey::End, Command::Volume { value: 1. }),
            (SliderKey::Decrease, Command::AdjustVolume { delta: -0.05 }),
            (SliderKey::Increase, Command::AdjustVolume { delta: 0.05 }),
        ] {
            let actual = slider_command(Dragging::Volume(3), key, None, None, &state).unwrap();
            match (actual, expected) {
                (Command::Volume { value }, Command::Volume { value: expected }) => {
                    assert_eq!(value, expected);
                }
                (Command::AdjustVolume { delta }, Command::AdjustVolume { delta: expected }) => {
                    assert_eq!(delta, expected);
                }
                _ => panic!("volume command"),
            }
        }
    }
}
