use super::*;
use crate::gui::settings::test_support::{SettingsWindow, fixture, open_window};
use crate::test_support::CoreRuntime;
use rivu_protocol::model::Command;
// gpui::* also imports its test macro; expansion needs Rust's builtin attribute.
use core::prelude::v1::test;

#[track_caller]
fn set_volume(runtime: &CoreRuntime, value: f32) {
    assert!(
        futures::executor::block_on(runtime.handle.request_command(Command::Volume { value }))
            .is_success()
    );
}

fn submit(
    settings: &Entity<Settings>,
    cx: &mut TestAppContext,
) -> (ConfigPatch, SettingsSubmission) {
    settings.update(cx, |this, cx| {
        this.begin_settings_apply(this.parse(cx).unwrap(), cx)
            .unwrap()
    })
}

struct ApplyReceipt {
    submission: SettingsSubmission,
    committed: Arc<Config>,
    result: std::result::Result<(), String>,
}

impl ApplyReceipt {
    fn deliver(self, this: &mut Settings, cx: &mut Context<Settings>) {
        this.complete_settings_apply(self.submission, self.committed, self.result, cx);
    }
}

fn execute(
    runtime: &CoreRuntime,
    (patch, submission): (ConfigPatch, SettingsSubmission),
) -> ApplyReceipt {
    let response = futures::executor::block_on(runtime.handle.apply_settings(patch));
    let result = response.observed_result();
    ApplyReceipt {
        submission,
        committed: runtime.handle.editable_config_snapshot(),
        result,
    }
}

#[track_caller]
fn execute_ok(runtime: &CoreRuntime, pending: (ConfigPatch, SettingsSubmission)) -> ApplyReceipt {
    let receipt = execute(runtime, pending);
    assert!(receipt.result.is_ok());
    receipt
}

#[gpui::test]
fn expanded_sidebar_scrolls_and_clamps_after_collapsing(cx: &mut TestAppContext) {
    let (_directory, _runtime, settings) = fixture(cx);
    settings.update(cx, |this, _| this.page = SettingsPage::Visualizations);
    let window = open_window(cx, &settings);
    cx.update_window(window.into(), |_, window, cx| {
        window.set_rem_size(px(40.));
        window.draw(cx).clear(cx);
    })
    .unwrap();
    let scroll = settings.read_with(cx, |this, _| this.scrolls["settings-sidebar"].clone());
    assert!(scroll.max_offset().y > px(0.));
    scroll.set_offset(gpui::point(px(0.), -scroll.max_offset().y));
    cx.update_window(window.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
    })
    .unwrap();
    assert_eq!(scroll.offset().y, -scroll.max_offset().y);
    settings.update(cx, |this, cx| {
        this.page = SettingsPage::Library;
        cx.notify();
    });
    cx.update_window(window.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
    })
    .unwrap();
    assert_eq!(scroll.max_offset().y, px(0.));
    assert_eq!(scroll.offset().y, px(0.));
}

#[gpui::test]
fn dropdown_ignores_modified_keys_and_escape_closes_only_candidates(cx: &mut TestAppContext) {
    use gpui::InputEvent as _;

    let (_directory, _runtime, settings) = fixture(cx);
    let window = open_window(cx, &settings);
    let handle = window.into();
    cx.update_window(handle, |_, window, cx| {
        settings.update(cx, |this, cx| {
            this.page = SettingsPage::Interface;
            this.model.draft.ui_language = "auto".into();
            cx.notify();
        });
        window.draw(cx).clear(cx);
        let position = settings.read(cx).measured.borrow()[&Measured::Language].center();
        window.dispatch_event(
            MouseDownEvent {
                button: MouseButton::Left,
                position,
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        window.dispatch_event(
            MouseUpEvent {
                button: MouseButton::Left,
                position,
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        window.draw(cx).clear(cx);
    })
    .unwrap();
    for key in [
        "ctrl-down",
        "alt-down",
        "shift-down",
        "ctrl-enter",
        "shift-enter",
        "alt-escape",
    ] {
        cx.update_window(handle, |_, window, cx| {
            let keystroke = Keystroke::parse(key).unwrap();
            window.dispatch_event(
                KeyDownEvent {
                    keystroke: keystroke.clone(),
                    is_held: false,
                    prefer_character_input: false,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(KeyUpEvent { keystroke }.to_platform_input(), cx);
        })
        .unwrap();
        settings.update(cx, |this, _| {
            assert!(this.dropdown.is_open());
            assert_eq!(this.dropdown.selected_index(), Some(0));
            assert_eq!(this.model.draft.ui_language, "auto");
            assert!(this.active);
        });
    }
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_event(
            KeyDownEvent {
                keystroke: Keystroke::parse("escape").unwrap(),
                is_held: false,
                prefer_character_input: false,
            }
            .to_platform_input(),
            cx,
        );
    })
    .unwrap();
    settings.update(cx, |this, _| {
        assert!(!this.dropdown.is_open());
        assert!(this.active);
    });
}

#[gpui::test]
fn font_programmatic_fill_normalizes_line_separators_without_opening_candidates(
    cx: &mut TestAppContext,
) {
    let (_directory, _runtime, settings) = fixture(cx);
    let window = open_window(cx, &settings);

    settings.update(cx, |this, cx| {
        this.page = SettingsPage::Interface;
        this.model.draft.ui_font = "Family\u{2028}Name\u{2029}Fallback".into();
        this.fill(cx);
    });
    // Input subscriptions run after the update which sent the change.
    settings.read_with(cx, |this, cx| {
        assert_eq!(this.value(Field::Font, cx), "Family Name Fallback");
        assert!(!this.dropdown.is_open());
    });

    edit_input(&settings, window, Field::Font, "User Font", cx);
    settings.read_with(cx, |this, _| assert!(this.dropdown.is_open()));
}

#[gpui::test]
fn untouched_font_preserves_concurrent_change_and_explicit_edits_win(cx: &mut TestAppContext) {
    let (_directory, _runtime, settings) = fixture(cx);
    let window = open_window(cx, &settings);
    settings.update(cx, |this, cx| {
        let mut baseline = this.model.draft.clone();
        baseline.ui_font = " Family\u{2028}Name ".into();
        this.reset(&Arc::new(baseline), cx);
        this.model.draft.ui_theme = Theme::TokyoNight;
    });
    let (patch, submission) = submit(&settings, cx);
    let mut latest = Config {
        ui_font: "Concurrent".into(),
        ..Config::default()
    };
    patch.apply_to(&mut latest);
    assert_eq!(latest.ui_font, "Concurrent");
    assert_eq!(latest.ui_theme, Theme::TokyoNight);
    edit_input(&settings, window, Field::Font, " Family Name ", cx);
    settings.update(cx, |this, cx| {
        this.complete_settings_apply(submission, Arc::new(latest), Ok(()), cx);
        assert_eq!(this.parse(cx).unwrap().ui_font, "Family Name");
        this.select_font(String::new(), cx);
        assert_eq!(this.parse(cx).unwrap().ui_font, "monospace");
    });
}

#[gpui::test]
fn cancelled_preedit_preserves_original_values_and_follows_apply(cx: &mut TestAppContext) {
    let (_directory, _runtime, settings) = fixture(cx);
    let window = open_window(cx, &settings);
    let start = |cx: &mut TestAppContext, field| {
        cx.update_window(window.into(), |_, window, cx| {
            let input = settings.read(cx).inputs[&field].clone();
            input.update(cx, |input, cx| {
                let end = input.text().encode_utf16().count();
                input.replace_and_mark_text_in_range(Some(0..end), "候", Some(1..1), window, cx);
            });
        })
        .unwrap();
    };
    let cancel = |cx: &mut TestAppContext, field| {
        let input = settings.read_with(cx, |this, _| this.inputs[&field].clone());
        input.update(cx, |input, cx| assert!(input.dismiss_composition(cx)));
    };
    let mut baseline = settings.read_with(cx, |this, _| this.model.draft.clone());
    baseline.ui_font = "Family\u{2028}Name".into();
    baseline.ui_scale = 1.234567;
    let baseline = Arc::new(baseline);
    for before_receipt in [true, false] {
        settings.update(cx, |this, cx| this.reset(&baseline, cx));
        for field in [Field::Font, Field::Scale] {
            start(cx, field);
            cancel(cx, field);
        }
        settings.read_with(cx, |this, cx| {
            assert_eq!(this.parse(cx).unwrap(), *baseline)
        });
        let (patch, submission) = submit(&settings, cx);
        let mut latest = baseline.as_ref().clone();
        latest.ui_font = "monospace".into();
        patch.apply_to(&mut latest);
        assert_eq!(latest.ui_font, "monospace");
        start(cx, Field::Font);
        if before_receipt {
            cancel(cx, Field::Font);
        }
        settings.update(cx, |this, cx| {
            this.complete_settings_apply(submission, Arc::new(latest), Ok(()), cx)
        });
        if !before_receipt {
            settings.read_with(cx, |this, cx| assert_eq!(this.value(Field::Font, cx), "候"));
            cancel(cx, Field::Font);
        }
        settings.read_with(cx, |this, cx| {
            assert_eq!(this.value(Field::Font, cx), "monospace");
            assert_eq!(this.parse(cx).unwrap().ui_font, "monospace");
            if !before_receipt {
                assert_eq!(
                    this.dropdown.item(0).unwrap().label,
                    SharedString::from("monospace")
                );
            }
        });
    }
}
#[gpui::test]
fn disabling_artwork_period_retains_editor_draft_and_reenables_editing(cx: &mut TestAppContext) {
    let (_directory, _runtime, settings) = fixture(cx);
    let window = open_window(cx, &settings);
    cx.update_window(window.into(), |_, window, cx| {
        settings.update(cx, |this, cx| {
            this.set_value(Field::ArtworkPeriodSeconds, "1e", cx);
            let input = this.inputs[&Field::ArtworkPeriodSeconds].clone();
            this.open_setting_dropdown(
                vec![ChoiceItem::new(
                    SettingChoice::ArtworkMode(ArtworkMode::Static),
                    "Static",
                )],
                0,
            );
            this.choose_setting(0, cx);
            input.update(cx, |input, cx| {
                input.replace_text_in_range(Some(0..2), "99", window, cx);
            });
            assert_eq!(this.value(Field::ArtworkPeriodSeconds, cx), "1e");
            assert_eq!(this.inputs[&Field::ArtworkPeriodSeconds], input);
            this.open_setting_dropdown(
                vec![ChoiceItem::new(
                    SettingChoice::ArtworkMode(ArtworkMode::Rotating),
                    "Rotating",
                )],
                0,
            );
            this.choose_setting(0, cx);
            assert_eq!(this.value(Field::ArtworkPeriodSeconds, cx), "1e");
            input.update(cx, |input, cx| {
                input.replace_text_in_range(Some(0..2), "12", window, cx);
            });
            assert_eq!(this.value(Field::ArtworkPeriodSeconds, cx), "12");
        });
    })
    .unwrap();
}

#[gpui::test]
fn disabled_retained_fields_still_validate_global_apply(cx: &mut TestAppContext) {
    let (_directory, _runtime, settings) = fixture(cx);
    settings.update(cx, |this, cx| {
        this.model.draft.artwork_mode = ArtworkMode::Static;
        this.model.draft.spectrum_style = SpectrumStyle::Solid;
        this.model.draft.spectrum_peaks = false;
        this.sync_field_enabled(cx);
        for field in [
            Field::ArtworkPeriodSeconds,
            Field::SpectrumAutoWidth,
            Field::SpectrumGap,
            Field::SpectrumHold,
            Field::SpectrumGravity,
        ] {
            assert!(!field.enabled(&this.model.draft));
            let retained = this.value(field, cx);
            this.set_value(field, "invalid", cx);
            assert!(this.parse(cx).is_err());
            assert_eq!(this.value(field, cx), "invalid");
            this.set_value(field, retained, cx);
        }
        assert!(this.parse(cx).is_ok());
    });
}

// Independent of the production fill and parse mappings. Each ordinary f32
// has a distinct value, so a swapped binding cannot round-trip unnoticed.
macro_rules! precision_fields {
    ($($field:ident => $member:ident: $value:literal),+ $(,)?) => {
        fn precise_config(base: &Config) -> Config {
            Config {
                $($member: $value,)+
                spectrum_style: SpectrumStyle::Bars,
                volume: 0.1234567,
                play_count_threshold_percent: 23.456789123456,
                reactive_db_range: Some(82.34567),
                spectrum_db_range: Some(83.45678),
                spectrogram_db_range: Some(84.56789),
                spectrum_bar_layout: SpectrumBarLayout::Automatic { width: 4.567891 },
                ..base.clone()
            }
        }
        fn assert_numeric_eq(actual: &Config, expected: &Config) {
            $(assert_eq!(actual.$member.to_bits(), expected.$member.to_bits(), stringify!($field));)+
            assert_eq!(actual.volume.to_bits(), expected.volume.to_bits(), "volume");
            assert_eq!(actual.play_count_threshold_percent.to_bits(), expected.play_count_threshold_percent.to_bits(), "threshold");
            for (field, a, b) in [
                (Field::ReactiveDbRange, actual.reactive_db_range, expected.reactive_db_range),
                (Field::SpectrumDbRange, actual.spectrum_db_range, expected.spectrum_db_range),
                (Field::SpectrogramDbRange, actual.spectrogram_db_range, expected.spectrogram_db_range),
            ] {
                assert_eq!(a.map(f32::to_bits), b.map(f32::to_bits), "{field:?}");
            }
            assert_eq!(auto_width(actual).to_bits(), auto_width(expected).to_bits(), "automatic width");
        }
        fn numeric_texts(config: &Config) -> Vec<(Field, String)> {
            vec![
                $((Field::$field, config.$member.to_string()),)+
                (Field::Volume, (config.volume * 100.).to_string()),
                (Field::PlayCountThreshold, config.play_count_threshold_percent.to_string()),
                (Field::ReactiveDbRange, config.reactive_db_range.unwrap().to_string()),
                (Field::SpectrumDbRange, config.spectrum_db_range.unwrap().to_string()),
                (Field::SpectrogramDbRange, config.spectrogram_db_range.unwrap().to_string()),
                (Field::SpectrumAutoWidth, auto_width(config).to_string()),
            ]
        }
    };
}

fn auto_width(config: &Config) -> f32 {
    let SpectrumBarLayout::Automatic { width } = config.spectrum_bar_layout else {
        panic!("precision fixture uses automatic width");
    };
    width
}

precision_fields! {
    Scale => ui_scale: 1.234567,
    VisualizationDbRange => visualization_db_range: 81.23456,
    ReactiveSensitivity => reactive_sensitivity: 1.345678,
    RadialRotationSpeed => radial_rotation_speed: 0.456789,
    RadialBarWidth => radial_bar_width: 0.678912,
    RadialRingOpacity => radial_ring_opacity: 0.789123,
    ReactiveBloomIntensity => reactive_bloom_intensity: 0.487654,
    RadialInnerDiameter => radial_inner_diameter: 0.765432,
    SpectrumGap => spectrum_gap: 2.345678,
    SpectrumGravity => spectrum_peak_gravity: 82.45678,
    SpectrumBarGravity => spectrum_bar_gravity: 41.23456,
    WaveformGlow => waveform_glow: 0.412345,
    WaveformRmsGain => waveform_rms_gain: 1.456789,
    WaveformPeakGain => waveform_peak_gain: 1.567891,
    WaveformPeakGamma => waveform_peak_gamma: 1.678912,
    OscilloscopeTimeSpanMs => oscilloscope_time_span_ms: 21.67891,
    OscilloscopeGain => oscilloscope_gain: 1.789123,
    ArtworkPeriodSeconds => artwork_period_seconds: 23.45678,
}

#[track_caller]
fn commit_precise(runtime: &CoreRuntime) -> (Config, Arc<Config>) {
    let original = runtime.handle.editable_config_snapshot();
    let precise = precise_config(&original);
    let patch = ConfigPatch::between(&original, &precise);
    let result =
        futures::executor::block_on(runtime.handle.apply_settings(patch)).observed_result();
    let committed = runtime.handle.editable_config_snapshot();
    assert!(result.is_ok());
    (precise, committed)
}

fn enable_bars(settings: &Entity<Settings>, cx: &mut TestAppContext) {
    settings.update(cx, |this, cx| {
        this.model.draft.spectrum_style = SpectrumStyle::Bars;
        this.sync_field_enabled(cx);
    });
}

fn edit_input(
    settings: &Entity<Settings>,
    window: WindowHandle<SettingsWindow>,
    field: Field,
    text: &str,
    cx: &mut TestAppContext,
) {
    cx.update_window(window.into(), |_, window, cx| {
        let input = settings.read(cx).inputs[&field].clone();
        input.update(cx, |input, cx| {
            let end = input.text().encode_utf16().count();
            input.replace_text_in_range(Some(0..end), text, window, cx);
        });
    })
    .unwrap();
}

#[gpui::test]
fn rounded_float_displays_preserve_every_original_bit_across_apply_and_unrelated_edits(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, settings) = fixture(cx);
    let window = open_window(cx, &settings);
    let (precise, committed) = commit_precise(&runtime);
    settings.update(cx, |this, cx| {
        this.reset(&committed, cx);
        assert_numeric_eq(&this.parse(cx).unwrap(), &precise);
    });
    for unrelated_edit in [false, true] {
        if unrelated_edit {
            edit_input(&settings, window, Field::ScanMaxDepth, "7", cx);
        }
        let receipt = execute_ok(&runtime, submit(&settings, cx));
        assert_numeric_eq(&receipt.committed, &precise);
        settings.update(cx, |this, cx| {
            receipt.deliver(this, cx);
            assert_numeric_eq(&this.parse(cx).unwrap(), &precise);
        });
    }
}

#[gpui::test]
fn genuine_float_edits_accept_high_precision_without_formatting_while_typing(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, settings) = fixture(cx);
    let window = open_window(cx, &settings);
    let mut expected = precise_config(&runtime.handle.editable_config_snapshot());
    enable_bars(&settings, cx);
    for (field, text) in numeric_texts(&expected) {
        edit_input(&settings, window, field, &text, cx);
        settings.update(cx, |this, cx| {
            assert_eq!(this.value(field, cx), text);
        });
    }
    // Volume's explicit percentage is converted exactly as entered, not
    // substituted with the original fractional config value.
    expected.volume = (expected.volume * 100.) / 100.;
    settings.update(cx, |this, cx| {
        assert_numeric_eq(&this.parse(cx).unwrap(), &expected);
    });
    let receipt = execute_ok(&runtime, submit(&settings, cx));
    assert_numeric_eq(&receipt.committed, &expected);
    settings.update(cx, |this, cx| {
        receipt.deliver(this, cx);
        assert_numeric_eq(&this.parse(cx).unwrap(), &expected);
    });
}

#[gpui::test]
fn retyping_rounded_values_is_explicit_and_optional_clear_stays_inherited(cx: &mut TestAppContext) {
    let (_directory, runtime, settings) = fixture(cx);
    let window = open_window(cx, &settings);
    let (precise, committed) = commit_precise(&runtime);
    let precise = Arc::new(precise);
    settings.update(cx, |this, cx| this.reset(&committed, cx));
    edit_input(&settings, window, Field::Scale, "1.23", cx);
    edit_input(&settings, window, Field::Volume, "12", cx);
    for field in [
        Field::ReactiveDbRange,
        Field::SpectrumDbRange,
        Field::SpectrogramDbRange,
    ] {
        edit_input(&settings, window, field, "", cx);
    }
    settings.update(cx, |this, cx| {
        let parsed = this.parse(cx).unwrap();
        assert_eq!(parsed.ui_scale.to_bits(), 1.23_f32.to_bits());
        assert_eq!(parsed.volume.to_bits(), 0.12_f32.to_bits());
        assert_eq!(parsed.reactive_db_range, None);
        assert_eq!(parsed.spectrum_db_range, None);
        assert_eq!(parsed.spectrogram_db_range, None);
    });
    let receipt = execute_ok(&runtime, submit(&settings, cx));
    assert_eq!(receipt.committed.reactive_db_range, None);
    assert_eq!(receipt.committed.spectrum_db_range, None);
    assert_eq!(receipt.committed.spectrogram_db_range, None);
    settings.update(cx, |this, cx| {
        receipt.deliver(this, cx);
        assert!(this.value(Field::SpectrumDbRange, cx).is_empty());
        assert_eq!(this.parse(cx).unwrap().spectrum_db_range, None);
        // Programmatic fills are not edits, even after earlier user input.
        this.reset(&precise, cx);
    });
    settings.update(cx, |this, cx| {
        assert_numeric_eq(&this.parse(cx).unwrap(), &precise);
    });
}

#[gpui::test]
fn numeric_edits_during_apply_survive_completion_including_same_text_replacement(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, settings) = fixture(cx);
    let window = open_window(cx, &settings);
    let (_, committed) = commit_precise(&runtime);
    settings.update(cx, |this, cx| this.reset(&committed, cx));
    let receipt = execute_ok(&runtime, submit(&settings, cx));
    edit_input(&settings, window, Field::Scale, "1.23", cx);
    edit_input(&settings, window, Field::WaveformPeakGamma, "1e", cx);
    edit_input(&settings, window, Field::SpectrumDbRange, "", cx);
    settings.update(cx, |this, cx| {
        receipt.deliver(this, cx);
        assert_eq!(this.value(Field::Scale, cx), "1.23");
        assert_eq!(this.value(Field::WaveformPeakGamma, cx), "1e");
        assert!(this.value(Field::SpectrumDbRange, cx).is_empty());
        assert!(this.parse(cx).is_err());
    });
    edit_input(&settings, window, Field::WaveformPeakGamma, "1.876543", cx);
    let receipt = execute_ok(&runtime, submit(&settings, cx));
    assert_eq!(receipt.committed.ui_scale.to_bits(), 1.23_f32.to_bits());
    assert_eq!(
        receipt.committed.waveform_peak_gamma.to_bits(),
        1.876543_f32.to_bits()
    );
    assert_eq!(receipt.committed.spectrum_db_range, None);
    settings.update(cx, |this, cx| {
        receipt.deliver(this, cx);
        assert_eq!(this.parse(cx).unwrap(), *this.model.baseline());
    });
}

#[gpui::test]
fn numeric_fill_preserves_negative_zero_in_the_draft(cx: &mut TestAppContext) {
    let (_directory, _runtime, settings) = fixture(cx);
    settings.update(cx, |this, cx| {
        this.model.draft.radial_rotation_speed = -0.0;
        this.fill(cx);
        assert_eq!(
            this.parse(cx).unwrap().radial_rotation_speed.to_bits(),
            (-0.0_f32).to_bits()
        );
    });
}

#[gpui::test]
fn artwork_panel_apply_preserves_untouched_period_and_accepts_explicit_rounded_value(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, settings) = fixture(cx);
    let window = open_window(cx, &settings);
    let periods = Rc::new(RefCell::new(Vec::new()));
    let _subscription = cx.update(|cx| {
        let periods = periods.clone();
        cx.subscribe(&settings, move |_, event, _| {
            if let SettingsEvent::ApplyArtwork { options, .. } = event {
                periods.borrow_mut().push(options.period_seconds.to_bits());
            }
        })
    });
    let mut options = ArtworkOptions::from(runtime.handle.config_snapshot().as_ref());
    options.mode = ArtworkMode::Rotating;
    options.period_seconds = 23.45678;
    cx.update_window(window.into(), |_, window, cx| {
        settings.update(cx, |this, cx| this.open_artwork(42, options, window, cx));
    })
    .unwrap();
    settings.update(cx, |this, cx| this.apply_settings(cx));
    assert_eq!(*periods.borrow(), vec![options.period_seconds.to_bits()]);
    settings.update(cx, |this, cx| {
        this.complete_panel_apply(this.model.session(), Ok(()), cx);
    });
    edit_input(&settings, window, Field::ArtworkPeriodSeconds, "23.46", cx);
    settings.update(cx, |this, cx| this.apply_settings(cx));
    assert_eq!(periods.borrow()[1], 23.46_f32.to_bits());
}

#[gpui::test]
fn successful_settings_apply_rebases_untouched_controls_and_keeps_later_edits(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, settings) = fixture(cx);
    let window = open_window(cx, &settings);
    settings.update(cx, |this, cx| {
        this.model.draft.ui_theme = Theme::TokyoNightDay;
        this.set_value(Field::ScanMaxDepth, "7", cx);
    });
    let pending = submit(&settings, cx);
    set_volume(&runtime, 0.2);
    let receipt = execute_ok(&runtime, pending);
    // Hold the completion while a user leaves invalid text and changes a switch.
    cx.update_window(window.into(), |_, window, cx| {
        settings.update(cx, |this, cx| {
            this.set_value(Field::ScanMaxDepth, "1e", cx);
            let input = this.inputs[&Field::ScanMaxDepth].clone();
            input.update(cx, |input, cx| {
                input.replace_text_in_range(Some(0..1), "1", window, cx);
            });
            this.model.draft.visualization_enabled = false;
            this.model.draft.ui_theme = Theme::TokyoNight;
            receipt.deliver(this, cx);
            assert_eq!(this.model.baseline().scan_max_depth, 7);
            assert_eq!(this.model.baseline().volume, 0.2);
            assert_eq!(this.model.baseline().ui_theme, Theme::TokyoNightDay);
            assert_eq!(this.model.draft.ui_theme, Theme::TokyoNight);
            assert_eq!(this.value(Field::Volume, cx), "20");
            assert_eq!(this.value(Field::ScanMaxDepth, cx), "1e");
            input.update(cx, |input, cx| {
                assert_eq!(
                    input.selected_text_range(false, window, cx).unwrap().range,
                    1..1
                );
            });
            assert!(!this.model.draft.visualization_enabled);
            assert!(this.parse(cx).is_err());
            this.set_value(Field::ScanMaxDepth, "9", cx);
        });
    })
    .unwrap();
    let pending = submit(&settings, cx);
    set_volume(&runtime, 0.3);
    let receipt = execute_ok(&runtime, pending);
    settings.update(cx, |this, cx| {
        receipt.deliver(this, cx);
        let visible = this.parse(cx).unwrap();
        assert_eq!(visible.scan_max_depth, 9);
        assert_eq!(visible.volume, 0.3);
        assert!(!visible.visualization_enabled);
        assert_eq!(visible.ui_theme, Theme::TokyoNight);
        assert_eq!(visible, *this.model.baseline());
    });
}

#[gpui::test]
fn root_paths_preserve_semicolons_and_trailing_spaces_across_apply(cx: &mut TestAppContext) {
    let (directory, runtime, settings) = fixture(cx);
    let roots = vec![
        directory.path().join("music;live"),
        directory.path().join("music "),
    ];
    for root in &roots {
        std::fs::create_dir(root).unwrap();
    }
    settings.update(cx, |this, cx| {
        this.model.draft.library_roots = roots.clone();
        assert_eq!(this.parse(cx).unwrap().library_roots, roots);
    });
    let receipt = execute_ok(&runtime, submit(&settings, cx));
    assert_eq!(receipt.committed.library_roots, roots);
    settings.update(cx, |this, cx| {
        receipt.deliver(this, cx);
        assert_eq!(this.parse(cx).unwrap().library_roots, roots);
    });
    assert_eq!(
        Config::load_fixture(&directory.path().join("config.toml"))
            .unwrap()
            .library_roots,
        roots,
    );
}

#[gpui::test]
fn unedited_roots_rebase_external_changes_and_keep_pending_list_edits(cx: &mut TestAppContext) {
    let (directory, runtime, settings) = fixture(cx);
    let external = directory.path().join("external; ");
    let later = directory.path().join("later ");
    std::fs::create_dir(&external).unwrap();
    std::fs::create_dir(&later).unwrap();
    settings.update(cx, |this, cx| {
        this.set_value(Field::ScanMaxDepth, "7", cx);
    });
    let pending = submit(&settings, cx);
    runtime
        .handle
        .update_config(rivu_protocol::model::ConfigMutation::AddLibraryRoot(
            external.clone(),
        ))
        .unwrap();
    let receipt = execute_ok(&runtime, pending);
    assert_eq!(receipt.committed.library_roots, vec![external.clone()]);
    settings.update(cx, |this, cx| {
        receipt.deliver(this, cx);
        assert_eq!(
            this.parse(cx).unwrap().library_roots,
            vec![external.clone()]
        );
    });
    let receipt = execute_ok(&runtime, submit(&settings, cx));
    settings.update(cx, |this, cx| {
        this.model.draft.library_roots.clear();
        this.model.draft.library_roots.push(later.clone());
        receipt.deliver(this, cx);
        assert_eq!(this.model.baseline().library_roots, vec![external]);
        assert_eq!(this.parse(cx).unwrap().library_roots, vec![later]);
    });
}

#[gpui::test]
fn failed_settings_apply_retains_edits_and_baseline_for_retry(cx: &mut TestAppContext) {
    let (directory, runtime, settings) = fixture(cx);
    let window = open_window(cx, &settings);
    let baseline_theme = runtime.handle.config_snapshot().ui_theme;
    let path = directory.path().join("config.toml");
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    settings.update(cx, |this, cx| {
        this.model.draft.ui_theme = Theme::TokyoNightDay;
        this.set_value(Field::ScanMaxDepth, "7", cx);
    });
    edit_input(&settings, window, Field::Scale, "1.345678", cx);
    let receipt = execute(&runtime, submit(&settings, cx));
    assert!(receipt.result.is_err());
    edit_input(&settings, window, Field::Scale, "1.456789", cx);
    settings.update(cx, |this, cx| {
        this.set_value(Field::ScanMaxDepth, "9", cx);
        this.model.draft.visualization_enabled = false;
        receipt.deliver(this, cx);
        assert_eq!(
            this.model.baseline().scan_max_depth,
            rivu_format::config::DEFAULT_SCAN_MAX_DEPTH
        );
        assert_eq!(this.value(Field::ScanMaxDepth, cx), "9");
        assert!(!this.model.draft.visualization_enabled);
        assert_eq!(this.model.baseline().ui_theme, baseline_theme);
        assert_eq!(this.model.draft.ui_theme, Theme::TokyoNightDay);
        assert!(!this.model.applying());
        assert!(matches!(this.model.feedback(), Some(Err(_))));
        assert_eq!(
            this.parse(cx).unwrap().ui_scale.to_bits(),
            1.456789_f32.to_bits()
        );
    });
    std::fs::remove_dir(&path).unwrap();
    let receipt = execute_ok(&runtime, submit(&settings, cx));
    settings.update(cx, |this, cx| {
        receipt.deliver(this, cx);
        assert_eq!(this.model.baseline().scan_max_depth, 9);
        assert_eq!(
            this.model.baseline().ui_scale.to_bits(),
            1.456789_f32.to_bits()
        );
        assert!(!this.model.baseline().visualization_enabled);
        assert_eq!(this.model.baseline().ui_theme, Theme::TokyoNightDay);
        assert_eq!(this.parse(cx).unwrap(), *this.model.baseline());
    });
}

#[gpui::test]
fn pending_global_apply_blocks_cancel_until_completion(cx: &mut TestAppContext) {
    let (_directory, runtime, settings) = fixture(cx);
    settings.update(cx, |this, cx| {
        this.set_value(Field::ScanMaxDepth, "7", cx);
    });
    let pending = submit(&settings, cx);
    settings.update(cx, |this, cx| {
        let session = this.model.session();
        this.set_value(Field::ScanMaxDepth, "9", cx);
        this.cancel(cx);
        assert!(this.active);
        assert!(this.model.applying());
        assert_eq!(this.model.session(), session);
        assert_eq!(this.value(Field::ScanMaxDepth, cx), "9");
    });
    let receipt = execute_ok(&runtime, pending);
    settings.update(cx, |this, cx| {
        receipt.deliver(this, cx);
        assert_eq!(this.value(Field::ScanMaxDepth, cx), "9");
        this.cancel(cx);
        assert!(!this.active);
        assert_eq!(this.handle.config_snapshot().scan_max_depth, 7);
    });
}

#[gpui::test]
fn pending_panel_apply_blocks_cancel_until_success_or_failure(cx: &mut TestAppContext) {
    let (_directory, _runtime, settings) = fixture(cx);
    for result in [Ok(()), Err("save failed".to_owned())] {
        settings.update(cx, |this, cx| {
            let config = this.handle.editable_config_snapshot();
            this.model
                .reset_artwork(&config, 22, ArtworkOptions::from(config.as_ref()));
            this.active = true;
            let Some(PanelApply::Artwork { session, .. }) =
                this.model.begin_panel_apply(Some(17.0))
            else {
                panic!("expected panel apply");
            };
            this.model.draft.artwork_period_seconds = 19.0;
            this.cancel(cx);
            assert!(this.active);
            assert!(this.model.applying());
            assert_eq!(this.model.session(), session);
            assert_eq!(this.model.target(), Target::Artwork(22));
            this.complete_panel_apply(session, result, cx);
            assert!(!this.model.applying());
            assert_eq!(this.model.draft.artwork_period_seconds, 19.0);
            this.cancel(cx);
            assert!(!this.active);
            assert_eq!(this.model.target(), Target::Global);
            assert_ne!(this.model.session(), session);
        });
    }
}

#[gpui::test]
fn cancel_leaves_controls_alone_and_both_open_paths_reload(cx: &mut TestAppContext) {
    let (_directory, runtime, settings) = fixture(cx);
    let window = open_window(cx, &settings);
    for (volume, percent, artwork) in [(0.2, "20", false), (0.3, "30", true)] {
        settings.update(cx, |this, cx| {
            this.model.draft.volume = 0.9;
            this.set_value(Field::Volume, "unfinished", cx);
            this.open_setting_dropdown(
                vec![ChoiceItem::new(SettingChoice::CustomFont, "Custom")],
                0,
            );
            let session = this.model.session();
            this.maintain_artwork_cache(false, cx);
            this.cancel(cx);
            assert!(!this.active);
            assert_ne!(this.model.session(), session);
            assert!(!this.dropdown.is_open());
            assert!(this.artwork_cache_busy.is_some());
            assert_eq!(this.value(Field::Volume, cx), "unfinished");
        });
        futures::executor::block_on(
            runtime
                .handle
                .request_command(Command::Volume { value: volume }),
        )
        .observed_result()
        .unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            settings.update(cx, |this, cx| {
                if artwork {
                    let options = ArtworkOptions {
                        period_seconds: 23.0,
                        ..ArtworkOptions::from(this.handle.config_snapshot().as_ref())
                    };
                    this.open_artwork(42, options, window, cx);
                    assert_eq!(this.model.target(), Target::Artwork(42));
                    assert_eq!(this.value(Field::ArtworkPeriodSeconds, cx), "23");
                } else {
                    this.open(window, cx);
                    assert_eq!(this.model.target(), Target::Global);
                }
                assert!(this.active);
                assert_eq!(this.model.baseline().volume, volume);
                assert_eq!(this.value(Field::Volume, cx), percent);
            });
        })
        .unwrap();
        cx.run_until_parked();
        settings.read_with(cx, |this, _| {
            assert!(this.artwork_cache_busy.is_none());
            assert!(this.artwork_cache_report.is_none());
            assert!(this.artwork_cache_error.is_none());
        });
    }
}

#[gpui::test]
fn settings_completion_cannot_modify_a_reopened_edit_session(cx: &mut TestAppContext) {
    let (_directory, runtime, settings) = fixture(cx);
    settings.update(cx, |this, cx| this.set_value(Field::ScanMaxDepth, "7", cx));
    let old = execute_ok(&runtime, submit(&settings, cx));
    settings.update(cx, |this, cx| {
        // Explicitly replace the session to exercise stale completion protection;
        // user cancellation cannot close a session with an in-flight apply.
        let reopened = this.handle.editable_config_snapshot();
        this.reset(&reopened, cx);
        this.active = true;
        this.set_value(Field::ScanMaxDepth, "9", cx);
    });
    let pending = submit(&settings, cx);
    settings.update(cx, |this, cx| {
        old.deliver(this, cx);
        assert!(this.model.applying());
        assert!(this.model.feedback().is_none());
        assert_eq!(this.model.baseline().scan_max_depth, 7);
        assert_eq!(this.value(Field::ScanMaxDepth, cx), "9");
    });
    let receipt = execute_ok(&runtime, pending);
    settings.update(cx, |this, cx| {
        receipt.deliver(this, cx);
        assert!(!this.model.applying());
        assert_eq!(this.parse(cx).unwrap().scan_max_depth, 9);
    });
}

#[gpui::test]
fn scan_min_duration_accepts_only_u32_seconds_and_applies(cx: &mut TestAppContext) {
    let (_directory, runtime, settings) = fixture(cx);
    settings.update(cx, |this, cx| {
        for value in ["-1", "1.5", "4294967296", ""] {
            this.set_value(Field::ScanMinDurationSeconds, value, cx);
            assert!(this.parse(cx).is_err(), "accepted {value}");
        }
        this.set_value(Field::ScanMinDurationSeconds, u32::MAX.to_string(), cx);
        assert_eq!(this.parse(cx).unwrap().scan_min_duration_seconds, u32::MAX);
    });
    for seconds in [30, 0] {
        settings.update(cx, |this, cx| {
            this.set_value(Field::ScanMinDurationSeconds, seconds.to_string(), cx);
        });
        let receipt = execute_ok(&runtime, submit(&settings, cx));
        assert_eq!(receipt.committed.scan_min_duration_seconds, seconds);
        settings.update(cx, |this, cx| {
            receipt.deliver(this, cx);
            assert_eq!(this.parse(cx).unwrap().scan_min_duration_seconds, seconds);
        });
    }
}

#[gpui::test]
fn shared_animation_fps_validates_routes_and_applies(cx: &mut TestAppContext) {
    let (_directory, runtime, settings) = fixture(cx);
    settings.update(cx, |this, cx| {
        this.page = SettingsPage::Visualizations;
        this.reveal_field(Field::AnimationFps);
        assert!(matches!(this.page, SettingsPage::Interface));
        this.model.draft.artwork_mode = ArtworkMode::Static;
        assert!(this.field_enabled(Field::AnimationFps, cx));
        for value in ["-1", "1.5", "241", "65536", ""] {
            this.set_value(Field::AnimationFps, value, cx);
            assert!(this.parse(cx).is_err(), "accepted {value}");
        }
        for fps in [240, 1, 0] {
            this.set_value(Field::AnimationFps, fps.to_string(), cx);
            assert_eq!(this.parse(cx).unwrap().animation_fps, fps);
        }
    });
    let receipt = execute_ok(&runtime, submit(&settings, cx));
    assert_eq!(receipt.committed.animation_fps, 0);
    settings.update(cx, |this, cx| {
        receipt.deliver(this, cx);
        assert_eq!(this.value(Field::AnimationFps, cx), "0");
    });
}

#[gpui::test]
fn successful_feedback_clears_on_text_edits_and_later_apply_edits(cx: &mut TestAppContext) {
    let (_directory, runtime, settings) = fixture(cx);
    let window = open_window(cx, &settings);
    let receipt = execute(&runtime, submit(&settings, cx));
    settings.update(cx, |this, cx| {
        receipt.deliver(this, cx);
        assert_eq!(this.model.feedback(), &Some(Ok(())));
    });
    edit_input(&settings, window, Field::ScanMaxDepth, "7", cx);
    settings.read_with(cx, |this, _| assert!(this.model.feedback().is_none()));
    let receipt = execute(&runtime, submit(&settings, cx));
    edit_input(&settings, window, Field::Scale, "1e", cx);
    settings.update(cx, |this, cx| {
        receipt.deliver(this, cx);
        assert!(this.model.feedback().is_none());
        assert_eq!(this.value(Field::Scale, cx), "1e");
    });
}

#[track_caller]
fn assert_field_issue(this: &Settings, field: Field, cx: &App) {
    let error = this.parse(cx).unwrap_err();
    assert_eq!(error.downcast_ref::<FieldIssue>().unwrap().field, field);
}

#[gpui::test]
fn invalid_disabled_drafts_route_to_owner_and_reset_only_that_field(cx: &mut TestAppContext) {
    let (_directory, _runtime, settings) = fixture(cx);
    settings.update(cx, |this, cx| {
        this.model.draft.spectrum_style = SpectrumStyle::Solid;
        this.sync_field_enabled(cx);
        this.set_value(Field::SpectrumAutoWidth, "invalid", cx);
        this.set_value(Field::Font, "custom-font", cx);
        this.page = SettingsPage::Playback;
        this.apply_settings(cx);
        assert!(this.page == SettingsPage::Visualizations);
        assert_eq!(this.visual_page, VisualPage::Spectrum);
        assert_eq!(this.value(Field::SpectrumAutoWidth, cx), "invalid");
        this.restore_field_text(Field::SpectrumAutoWidth, cx);
        assert_eq!(this.value(Field::Font, cx), "custom-font");
        assert!(this.parse(cx).is_ok());
        this.set_value(Field::ArtworkPeriodSeconds, "0", cx);
        assert_field_issue(this, Field::ArtworkPeriodSeconds, cx);
        this.restore_field_text(Field::ArtworkPeriodSeconds, cx);
        assert!(this.parse(cx).is_ok());
    });
}

#[gpui::test]
fn spectrum_layout_parses_only_active_value_and_validates_boundaries(cx: &mut TestAppContext) {
    let (_directory, _runtime, settings) = fixture(cx);
    settings.update(cx, |this, cx| {
        this.set_value(Field::SpectrumFixedCount, "invalid inactive count", cx);
        for text in ["1", "20", "3.1234567"] {
            this.set_value(Field::SpectrumAutoWidth, text, cx);
            assert_eq!(
                this.parse(cx).unwrap().spectrum_bar_layout,
                SpectrumBarLayout::Automatic {
                    width: text.parse().unwrap()
                }
            );
        }
        for text in ["", "1e", "NaN", "inf", "0", "20.01"] {
            this.set_value(Field::SpectrumAutoWidth, text, cx);
            assert_field_issue(this, Field::SpectrumAutoWidth, cx);
        }
        this.restore_field_text(Field::SpectrumAutoWidth, cx);
        this.select_spectrum_layout(SpectrumLayoutMode::Fixed, cx);
        this.set_value(Field::SpectrumAutoWidth, "invalid inactive width", cx);
        for text in ["1", "64", "512"] {
            this.set_value(Field::SpectrumFixedCount, text, cx);
            assert_eq!(
                this.parse(cx).unwrap().spectrum_bar_layout,
                SpectrumBarLayout::Fixed {
                    count: text.parse().unwrap()
                }
            );
        }
        for text in ["", "0", "513", "1.5", "-1"] {
            this.set_value(Field::SpectrumFixedCount, text, cx);
            assert_field_issue(this, Field::SpectrumFixedCount, cx);
        }
    });
}

#[gpui::test]
fn spectrum_mode_switch_rejects_invalid_edits_and_same_mode_keeps_precision(
    cx: &mut TestAppContext,
) {
    let (_directory, _runtime, settings) = fixture(cx);
    enable_bars(&settings, cx);
    let window = open_window(cx, &settings);
    edit_input(&settings, window, Field::SpectrumAutoWidth, "1e", cx);
    settings.update(cx, |this, cx| {
        this.open_setting_dropdown(
            vec![ChoiceItem::new(
                SettingChoice::SpectrumLayout(SpectrumLayoutMode::Fixed),
                "Fixed count",
            )],
            0,
        );
        this.choose_setting(0, cx);
        assert_eq!(this.spectrum_layout_field(), Field::SpectrumAutoWidth);
        assert_eq!(this.value(Field::SpectrumAutoWidth, cx), "1e");
        assert!(this.layout_switch_error.is_some());
        this.select_spectrum_layout(SpectrumLayoutMode::Automatic, cx);
        assert_eq!(this.value(Field::SpectrumAutoWidth, cx), "1e");
    });
    edit_input(&settings, window, Field::SpectrumAutoWidth, "3.1234567", cx);
    settings.update(cx, |this, cx| {
        this.select_spectrum_layout(SpectrumLayoutMode::Automatic, cx);
        assert_eq!(this.value(Field::SpectrumAutoWidth, cx), "3.1234567");
        let SpectrumBarLayout::Automatic { width } = this.parse(cx).unwrap().spectrum_bar_layout
        else {
            panic!("automatic layout");
        };
        assert_eq!(width.to_bits(), 3.1234567_f32.to_bits());
        this.select_spectrum_layout(SpectrumLayoutMode::Fixed, cx);
        let fixed_text = this.value(Field::SpectrumFixedCount, cx);
        this.set_value(Field::SpectrumFixedCount, "0", cx);
        this.select_spectrum_layout(SpectrumLayoutMode::Automatic, cx);
        assert_eq!(this.spectrum_layout_field(), Field::SpectrumFixedCount);
        assert_eq!(this.value(Field::SpectrumFixedCount, cx), "0");
        this.restore_field_text(Field::SpectrumFixedCount, cx);
        assert_eq!(this.value(Field::SpectrumFixedCount, cx), fixed_text);
    });
}

#[gpui::test]
fn spectrum_mode_switch_during_apply_preserves_new_mode_and_later_partial_text(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, settings) = fixture(cx);
    enable_bars(&settings, cx);
    let window = open_window(cx, &settings);
    edit_input(&settings, window, Field::SpectrumAutoWidth, "4.567891", cx);
    let receipt = execute(&runtime, submit(&settings, cx));
    settings.update(cx, |this, cx| {
        this.select_spectrum_layout(SpectrumLayoutMode::Fixed, cx);
    });
    edit_input(&settings, window, Field::SpectrumFixedCount, "127", cx);
    settings.update(cx, |this, cx| {
        receipt.deliver(this, cx);
        assert_eq!(
            this.model.baseline().spectrum_bar_layout,
            SpectrumBarLayout::Automatic { width: 4.567891 }
        );
        assert_eq!(
            this.parse(cx).unwrap().spectrum_bar_layout,
            SpectrumBarLayout::Fixed { count: 127 }
        );
        assert!(this.model.feedback().is_none());
    });
    let receipt = execute(&runtime, submit(&settings, cx));
    settings.update(cx, |this, cx| {
        this.select_spectrum_layout(SpectrumLayoutMode::Automatic, cx);
    });
    edit_input(&settings, window, Field::SpectrumAutoWidth, "1e", cx);
    settings.update(cx, |this, cx| {
        this.select_spectrum_layout(SpectrumLayoutMode::Fixed, cx);
        assert!(this.layout_switch_error.is_some());
        let pending_layout = this.model.draft.spectrum_bar_layout;
        receipt.deliver(this, cx);
        assert_eq!(
            this.model.baseline().spectrum_bar_layout,
            SpectrumBarLayout::Fixed { count: 127 }
        );
        assert_eq!(this.model.draft.spectrum_bar_layout, pending_layout);
        assert_eq!(this.value(Field::SpectrumAutoWidth, cx), "1e");
        assert!(this.parse(cx).is_err());
        assert!(this.layout_switch_error.is_some());
        this.restore_field_text(Field::SpectrumAutoWidth, cx);
        assert!(this.layout_switch_error.is_none());
        assert_eq!(this.parse(cx).unwrap().spectrum_bar_layout, pending_layout);
    });
    let receipt = execute(&runtime, submit(&settings, cx));
    settings.update(cx, |this, cx| {
        receipt.deliver(this, cx);
        assert_eq!(this.model.feedback(), &Some(Ok(())));
    });
}

#[gpui::test]
fn spectrum_switch_back_fences_identical_text_and_discard_fences_completion(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, settings) = fixture(cx);
    let mut receipt = execute(&runtime, submit(&settings, cx));
    settings.update(cx, |this, cx| {
        this.select_spectrum_layout(SpectrumLayoutMode::Fixed, cx);
        this.select_spectrum_layout(SpectrumLayoutMode::Automatic, cx);
        let pending_layout = this.parse(cx).unwrap().spectrum_bar_layout;
        Arc::make_mut(&mut receipt.committed).spectrum_bar_layout =
            SpectrumBarLayout::Fixed { count: 99 };
        receipt.deliver(this, cx);
        assert_eq!(
            this.model.baseline().spectrum_bar_layout,
            SpectrumBarLayout::Fixed { count: 99 }
        );
        assert_eq!(this.parse(cx).unwrap().spectrum_bar_layout, pending_layout);
    });
    let receipt = execute(&runtime, submit(&settings, cx));
    settings.update(cx, |this, cx| {
        this.reset(&receipt.committed, cx);
        this.select_spectrum_layout(SpectrumLayoutMode::Fixed, cx);
        let pending_layout = this.parse(cx).unwrap().spectrum_bar_layout;
        receipt.deliver(this, cx);
        assert_eq!(this.parse(cx).unwrap().spectrum_bar_layout, pending_layout);
    });
}

#[gpui::test]
fn normalized_numeric_input_preserves_apply_success_feedback(cx: &mut TestAppContext) {
    let (_directory, runtime, settings) = fixture(cx);
    let window = open_window(cx, &settings);
    edit_input(&settings, window, Field::ScanMaxDepth, "0012", cx);
    let receipt = execute_ok(&runtime, submit(&settings, cx));
    settings.update(cx, |this, cx| {
        receipt.deliver(this, cx);
        assert_eq!(this.value(Field::ScanMaxDepth, cx), "12");
        assert_eq!(this.model.feedback(), &Some(Ok(())));
    });
}
