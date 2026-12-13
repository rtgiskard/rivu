use crate::gui::appearance::fonts;
use gpui::{Div, ElementId, SharedString, Stateful, div, prelude::*, rgb};
use rivu_presentation::track::track_title;
use rivu_ui::{caption, column, lazy_row_tooltip, row, row_tooltip, two_line_text};
use std::{borrow::Cow, fmt::Write};

/// Cached source facts only; formatting never opens media or queries the library.
#[derive(Clone, Copy, Default)]
pub(in crate::gui) struct AudioSpecs<'a> {
    pub codec: &'a str,
    pub sample_rate: u32,
    pub bits_per_sample: Option<u32>,
    pub channels: u16,
    pub bitrate_bps: Option<u64>,
    pub bitrate_exact: bool,
}

impl<'a> From<&'a rivu_protocol::model::LibraryRow> for AudioSpecs<'a> {
    fn from(track: &'a rivu_protocol::model::LibraryRow) -> Self {
        Self {
            codec: &track.codec,
            sample_rate: track.sample_rate,
            bits_per_sample: track.bits_per_sample,
            channels: track.channels,
            bitrate_bps: track.bitrate_bps,
            bitrate_exact: track.bitrate_exact,
        }
    }
}

pub(in crate::gui) fn audio_specs(specs: AudioSpecs<'_>) -> String {
    let mut text = String::new();
    let mut part = |value: &dyn std::fmt::Display| {
        if !text.is_empty() {
            text.push_str(" · ");
        }
        let _ = write!(text, "{value}");
    };
    if !specs.codec.trim().is_empty() {
        part(&specs.codec);
    }
    if specs.sample_rate > 0 {
        part(&format_args!("{} Hz", specs.sample_rate));
    }
    // This field is source PCM/lossless precision, not decoder output width.
    if let Some(bits) = specs.bits_per_sample.filter(|bits| *bits > 0) {
        part(&format_args!("{bits} bit"));
    }
    if specs.channels > 0 {
        part(&format_args!("{} ch", specs.channels));
    }
    if let Some(bitrate) = specs.bitrate_bps.filter(|bitrate| *bitrate > 0) {
        part(&format_args!(
            "{}{:.0} kbps",
            if specs.bitrate_exact { "" } else { "≈" },
            bitrate as f64 / 1000.0,
        ));
    }
    text
}

pub(in crate::gui) struct TrackText<'a> {
    pub title: Cow<'a, str>,
    pub artist: &'a str,
    pub album: Option<&'a str>,
    pub duration: Option<f64>,
    pub audio: AudioSpecs<'a>,
}

impl<'a> From<&'a rivu_protocol::model::LibraryRow> for TrackText<'a> {
    fn from(track: &'a rivu_protocol::model::LibraryRow) -> Self {
        Self {
            title: track_title(&track.title, &track.path, track.cue_number),
            artist: &track.artist,
            album: Some(&track.album),
            duration: track.duration,
            audio: AudioSpecs::from(track),
        }
    }
}

impl<'a> From<&'a rivu_protocol::model::PlaylistEntryRow> for TrackText<'a> {
    fn from(track: &'a rivu_protocol::model::PlaylistEntryRow) -> Self {
        Self {
            title: track_title(&track.title, &track.path, track.cue_number),
            artist: &track.artist,
            album: Some(&track.album),
            duration: track.duration,
            audio: AudioSpecs {
                codec: &track.codec,
                sample_rate: track.sample_rate,
                bits_per_sample: track.bits_per_sample,
                channels: track.channels,
                bitrate_bps: track.bitrate_bps,
                bitrate_exact: track.bitrate_exact,
            },
        }
    }
}

pub(in crate::gui) fn metadata_text(
    theme: &'static rivu_format::palette::Palette,
    id: ElementId,
    text: &str,
    symbol: &'static str,
    missing_label: &str,
) -> Stateful<Div> {
    if text.trim().is_empty() {
        // Caption text is 0.75rem: reserve exactly one em for the symbol.
        div()
            .id(id)
            .w(gpui::rems(0.75))
            .flex_shrink_0()
            .text_center()
            .text_color(rgb(theme.muted))
            .font_family(fonts::SYMBOLS_FAMILY)
            .font_size_scale(1.)
            .tooltip(rivu_ui::text_tooltip(missing_label.to_owned()))
            .child(symbol)
    } else {
        caption(theme, text.to_owned()).id(id).min_w_0().truncate()
    }
}
pub(crate) enum TrackMarker {
    Index(usize),
    Current,
}

/// Numbered track row shared by album, playlist, and queue views.
pub(crate) fn track_list_row(
    theme: &'static rivu_format::palette::Palette,
    surface: gpui::Stateful<Div>,
    text: TrackText<'_>,
    marker: TrackMarker,
    i18n: &rivu_presentation::i18n::Localizer,
) -> gpui::Stateful<Div> {
    let current = matches!(marker, TrackMarker::Current);
    let title: SharedString = text.title.into_owned().into();
    let mut detail = row()
        .min_w_0()
        .gap_1()
        .text_xs()
        .text_color(rgb(theme.secondary))
        .child(metadata_text(
            theme,
            "track-missing-artist".into(),
            text.artist,
            "󰠃",
            i18n.text("gl-artist-missing"),
        ));
    if let Some(album) = text.album {
        detail = detail.child("·").child(metadata_text(
            theme,
            "track-missing-album".into(),
            album,
            "󰀥",
            i18n.text("gl-album-missing"),
        ));
    }
    let codec = text.audio.codec.to_owned();
    let AudioSpecs {
        sample_rate,
        bits_per_sample,
        channels,
        bitrate_bps,
        bitrate_exact,
        ..
    } = text.audio;
    let text_view = column()
        .id("track-text")
        .flex_1()
        .min_w_0()
        .gap_0()
        .line_height(gpui::relative(1.28))
        .overflow_hidden()
        .text_color(rgb(if current { theme.accent } else { theme.text }))
        .child(div().text_sm().truncate().child(title.clone()))
        .child(detail);
    let text_view = lazy_row_tooltip(text_view, move || {
        (
            title.clone(),
            audio_specs(AudioSpecs {
                codec: &codec,
                sample_rate,
                bits_per_sample,
                channels,
                bitrate_bps,
                bitrate_exact,
            })
            .into(),
        )
    });
    surface
        .child(
            div()
                .w_8()
                .flex_shrink_0()
                .text_xs()
                .whitespace_nowrap()
                .font_features(fonts::tabular_numbers())
                .map(|view| match marker {
                    TrackMarker::Current => view
                        .text_color(rgb(theme.accent))
                        .font_family(fonts::SYMBOLS_FAMILY)
                        .font_size_scale(1.)
                        .child(""),
                    TrackMarker::Index(index) => view
                        .text_color(rgb(theme.secondary))
                        .child((index + 1).to_string()),
                }),
        )
        .child(text_view)
        .child(
            caption(
                theme,
                text.duration
                    .map_or_else(|| "—".to_owned(), rivu_presentation::time::format_time),
            )
            .font_features(fonts::tabular_numbers())
            .w_16()
            .flex_shrink_0()
            .text_right(),
        )
}

/// Standard two-line row text with a full-content hover tooltip.
pub(crate) fn row_text(
    theme: &'static rivu_format::palette::Palette,
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
) -> Stateful<Div> {
    let title = title.into();
    let detail = detail.into();
    let view = two_line_text(theme, title.clone(), detail.clone()).id(id);
    row_tooltip(view, title, detail)
}

/// Favorite icon and selected accent without a selected background.
pub(in crate::gui) fn favorite_button(
    id: impl Into<ElementId>,
    favorite: bool,
    text: impl Fn(&str) -> SharedString,
) -> rivu_ui::IconButton {
    rivu_ui::IconButton::new(
        id,
        if favorite { "󰓎" } else { "󰓐" },
        text(if favorite {
            "gl-unfavorite"
        } else {
            "gl-favorite"
        }),
    )
    .toggled(favorite)
    .selected_fill(false)
}

/// Compact row action that sends a single-track toggle through its owner.
pub(in crate::gui) fn track_favorite_toggle<T: 'static>(
    id: impl Into<ElementId>,
    track_id: i64,
    favorite: bool,
    text: impl Fn(&str) -> SharedString,
    cx: &mut gpui::Context<T>,
    send: fn(&mut T, rivu_protocol::model::Command, &mut gpui::Context<T>),
) -> Stateful<Div> {
    let id = id.into();
    rivu_ui::row_action_region(id.clone()).h_full().child(
        favorite_button(id, favorite, text)
            .surface(crate::gui::appearance::material::surface(cx))
            .build(
                rivu_ui::IconButtonStyle::RowAction,
                rivu_ui::IconButtonDensity::Compact,
                cx,
                move |owner, _, cx| {
                    send(
                        owner,
                        rivu_protocol::model::Command::ToggleFavorite {
                            track_ids: vec![track_id],
                        },
                        cx,
                    );
                },
            ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_fallback_uses_stem_only_for_missing_or_blank_titles() {
        let mut track = rivu_protocol::model::LibraryRow {
            path: "/music/夜曲.live.flac".into(),
            title: " \t\n".into(),
            cue_number: Some(2),
            ..crate::test_support::library_row(1)
        };
        assert_eq!(TrackText::from(&track).title, "夜曲.live · #02");
        track.title = "  A complete title  ".into();
        assert_eq!(TrackText::from(&track).title, track.title);
    }
}
