use super::test_support::{click, draw};
use super::*;
use crate::test_support::CoreRuntime;
use core::prelude::v1::test;

const PANEL: u64 = 7;

fn test_format(sample_rate: u32, channels: usize) -> EqualizerFormat {
    EqualizerFormat {
        track_id: 99,
        generation: 0,
        sample_rate,
        channels,
    }
}

#[gpui::test]
fn offline_midi_snapshot_allows_eq_edits_without_fabricating_response(cx: &mut TestAppContext) {
    let (_directory, _runtime, owner, editor, _handle) = fixture_with_owner(cx);
    let mut track = rivu_protocol::test_support::artwork_track("source.mid".into());
    track.sample_rate = 0;
    track.channels = 0;
    let mut client = rivu_protocol::model::ClientSnapshot {
        current_track: Some(Arc::new(track)),
        source_generation: 42,
        ..Default::default()
    };
    client.configuration.config =
        owner.read_with(cx, |owner, _| Arc::clone(&owner.state.system.config));
    let snapshot = GuiSnapshot::from_client(&client, Default::default(), client.system.revision);
    let format = snapshot.equalizer_format().unwrap();
    assert_eq!(format.track_id, client.current_track.as_ref().unwrap().id);
    assert_eq!(format.generation, 42);
    assert_eq!(format.known_sample_rate(), None);
    owner.update(cx, |owner, cx| owner.reconcile(Rc::new(snapshot), cx));
    let epoch = editor.read_with(cx, |editor, _| {
        let key = EqField::Band(0, BandField::FrequencyHz);
        assert!(editor.field_input_enabled(&key));
        let mut config = editor.config.clone();
        let count = config.bands.len() + 1;
        editor
            .field_edit(&EqField::BandCount, &count.to_string())
            .unwrap()
            .apply_config(&mut config, Some(0))
            .unwrap();
        assert_eq!(config.bands.len(), count);
        assert!((20.0..=20_000.0).contains(&config.bands.last().unwrap().frequency_hz));
        editor
            .field_edit(&key, "1200")
            .unwrap()
            .apply_config(&mut config, Some(0))
            .unwrap();
        assert_eq!(config.bands[0].frequency_hz, 1200.);
        assert!(editor.response.is_empty());
        assert_eq!(editor.response_computations, 0);
        assert!(editor.response_error.is_none());
        editor.input_epoch
    });
    client.source_generation += 1;
    owner.update(cx, |owner, cx| {
        owner.reconcile(
            Rc::new(GuiSnapshot::from_client(
                &client,
                Default::default(),
                client.system.revision,
            )),
            cx,
        );
    });
    let epoch = editor.read_with(cx, |editor, _| {
        assert_ne!(editor.input_epoch, epoch);
        assert!(editor.response.is_empty());
        editor.input_epoch
    });
    Arc::make_mut(client.current_track.as_mut().unwrap()).id += 1;
    owner.update(cx, |owner, cx| {
        owner.reconcile(
            Rc::new(GuiSnapshot::from_client(
                &client,
                Default::default(),
                client.system.revision,
            )),
            cx,
        );
    });
    editor.read_with(cx, |editor, _| {
        assert_ne!(editor.input_epoch, epoch);
        assert!(editor.response.is_empty());
        assert_eq!(editor.response_computations, 0);
    });
}

#[gpui::test]
fn midi_eq_uses_current_decoded_rate_and_channels(cx: &mut TestAppContext) {
    use rivu_protocol::model::{
        AudioOutputState, AudioSourceFormat, AudioStreamFormat, PlaybackStatus, ReplayGainStatus,
    };

    let (_directory, _runtime, owner, editor, handle) = fixture_with_owner(cx);
    let mut state = owner.read_with(cx, |owner, _| (*owner.state).clone());
    let mut track = rivu_protocol::test_support::artwork_track("source.mid".into());
    track.sample_rate = 0;
    track.channels = 0;
    let track = Arc::new(track);
    state.current_track = Some(Arc::clone(&track));
    state.source_generation = 42;
    state.playback.status = PlaybackStatus::Paused;
    state.playback.audio_output = Some(Arc::new(AudioOutputState {
        source_generation: 41,
        segment: 1,
        active: true,
        source: Arc::new(AudioSourceFormat {
            codec: "MIDI".into(),
            sample_rate: 48_000,
            bits_per_sample: None,
            channels: vec!["FL".into(), "FR".into()],
            processed: false,
        }),
        stream: Arc::new(AudioStreamFormat {
            sample_rate: 96_000,
            sample_format: "F32".into(),
            channels: vec!["Mono".into()],
        }),
        graph_processing: false,
        monitor_eq: true,
        master_gain_db: None,
        source_loudness_lufs: None,
        replaygain: ReplayGainStatus {
            enabled: false,
            peak_policy: rivu_format::config::ReplayGainPeakPolicy::Off,
            requested_gain_db: None,
            applied_gain_db: 0.0,
            source_peak: None,
            processed_source: false,
        },
        sink: None,
        remix_allowed: false,
        stream_resample_quality: None,
        graph_rate: None,
        quantum_frames: None,
        device_rate: None,
        device_format: None,
        metrics: Default::default(),
        session_underruns: 0,
        session_missing_seconds: 0.0,
    }));
    owner.update(cx, |owner, cx| owner.reconcile(Rc::new(state.clone()), cx));
    assert!(editor.read_with(cx, |editor, _| editor.response.is_empty()));

    Arc::make_mut(state.playback.audio_output.as_mut().unwrap()).source_generation = 42;
    owner.update(cx, |owner, cx| owner.reconcile(Rc::new(state.clone()), cx));
    let computations = editor.read_with(cx, |editor, _| {
        assert_eq!(editor.maximum_frequency, 48_000. * 0.499);
        assert!(!editor.response.is_empty());
        assert!(Arc::ptr_eq(
            editor.state.current_track.as_ref().unwrap(),
            &track
        ));
        editor.response_computations
    });
    draw(cx, handle);
    assert!(
        VisualTestContext::from_window(handle, cx)
            .debug_bounds("eq-response-channel-7")
            .is_some()
    );

    Arc::make_mut(state.playback.audio_output.as_mut().unwrap()).segment += 1;
    owner.update(cx, |owner, cx| owner.reconcile(Rc::new(state.clone()), cx));
    assert_eq!(
        editor.read_with(cx, |editor, _| editor.response_computations),
        computations
    );

    state.playback.status = PlaybackStatus::Stopped;
    owner.update(cx, |owner, cx| owner.reconcile(Rc::new(state), cx));
    assert!(editor.read_with(cx, |editor, _| editor.response.is_empty()));
    draw(cx, handle);
    assert!(
        VisualTestContext::from_window(handle, cx)
            .debug_bounds("eq-response-channel-7")
            .is_none()
    );
}

#[gpui::test]
fn eq_switch_locks_only_eq_edits_while_master_bypass_preserves_editability(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, owner, editor, handle) = fixture_with_owner(cx);
    let original = runtime.handle.config_snapshot().equalizer.clone();
    assert!(
        futures::executor::block_on(
            runtime
                .handle
                .request_command(Command::ProcessingBypass { bypassed: true })
        )
        .is_success()
    );
    owner.update(cx, |owner, cx| {
        owner.reconcile(owner.context.snapshot(), cx);
        owner.command_active = true;
    });
    draw(cx, handle);
    editor.read_with(cx, |editor, cx| {
        assert_eq!(editor.config, original);
        assert!(!editor.input_locked());
        assert!(!editor.reset_locked(cx));
    });
    click(cx, handle, "eq-enable-7");
    owner.read_with(cx, |owner, _| {
        assert!(matches!(
            owner.commands.front().unwrap().command,
            Command::EqualizerEdit {
                expected_revision: _,
                edit: EqualizerEdit::Enabled(false)
            }
        ));
    });
    acknowledge_front(cx, &runtime, &owner, true);
    draw(cx, handle);
    editor.update(cx, |editor, cx| {
        assert!(editor.input_locked());
        assert!(editor.reset_locked(cx));
        editor.eq(EqualizerEdit::PreampDb(3.5), cx);
    });
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
    let mut expected = original;
    expected.enabled = false;
    assert_eq!(runtime.handle.config_snapshot().equalizer, expected);
    assert!(runtime.handle.config_snapshot().processing_bypassed);

    click(cx, handle, "eq-enable-7");
    acknowledge_front(cx, &runtime, &owner, true);
    draw(cx, handle);
    editor.update(cx, |editor, cx| editor.eq(EqualizerEdit::PreampDb(3.5), cx));
    acknowledge_front(cx, &runtime, &owner, true);
    assert_eq!(runtime.handle.config_snapshot().equalizer.preamp_db, 3.5);
    assert!(runtime.handle.config_snapshot().processing_bypassed);
}

#[gpui::test]
fn off_curve_bands_keep_real_frequencies_and_boundary_overlap_cycling(cx: &mut TestAppContext) {
    let (_directory, runtime, owner, editor, handle) = fixture_with_owner(cx);
    let config = EqualizerConfig {
        enabled: true,
        bands: [1., 10., 96_000.]
            .into_iter()
            .map(|frequency_hz| EqBand {
                frequency_hz,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    assert!(
        futures::executor::block_on(runtime.handle.request_command(Command::EqualizerEdit {
            expected_revision: runtime.handle.gui_snapshot().revisions.configuration,
            edit: EqualizerEdit::Replace {
                config: config.clone()
            },
        }))
        .is_success()
    );
    owner.update(cx, |owner, cx| {
        owner.command_active = true;
        owner.reconcile(owner.context.snapshot(), cx);
    });
    draw(cx, handle);
    assert!(
        VisualTestContext::from_window(handle, cx)
            .debug_bounds("eq-frequency-boundary-7")
            .is_some()
    );
    editor.read_with(cx, |editor, _| {
        assert_eq!(editor.frequency_x(1.), 0.);
        assert_eq!(editor.frequency_x(10.), 0.);
        assert_eq!(editor.frequency_x(96_000.), 1.);
    });
    click(cx, handle, "eq-node-7-0");
    assert_eq!(editor.read_with(cx, |editor, _| editor.band), 1);
    click(cx, handle, "eq-node-7-1");
    assert_eq!(editor.read_with(cx, |editor, _| editor.band), 0);
    click(cx, handle, "eq-node-7-2");
    editor.read_with(cx, |editor, cx| {
        assert_eq!(editor.band, 2);
        assert_eq!(
            editor.fields[&EqField::Band(2, BandField::FrequencyHz)]
                .input
                .read(cx)
                .text(),
            "96000"
        );
    });
    assert_eq!(
        runtime.handle.gui_snapshot().system.config.equalizer,
        config
    );
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
}

#[test]
fn band_slider_mapping_round_trips_and_clamps_supported_parameters() {
    for range in [
        (1., 1.497, true),
        (1., 96_000., true),
        (1., 23_952., true),
        (-24., 24., false),
        (0.1, 20., true),
        (0.1, 1., false),
    ] {
        for fraction in [0., 0.25, 0.5, 0.75, 1.] {
            let value = slider_number(fraction, range, false);
            assert!((slider_fraction(value, range) - fraction).abs() < 1e-6);
            assert!((range.0..=range.1).contains(&value));
        }
        assert_eq!(slider_number(-1., range, false), range.0);
        assert!((slider_number(2., range, false) - range.1).abs() < 1e-8);
    }
    assert_eq!(slider_number(0.5, (1., 4., false), true), 3.);
}

#[gpui::test]
fn frequency_controls_distinguish_unknown_and_low_stream_rates(cx: &mut TestAppContext) {
    for rate in [None, Some(0), Some(1), Some(2), Some(3), Some(48_001)] {
        let (_directory, _runtime, owner, editor, handle) = fixture_with_owner(cx);
        editor.update(cx, |editor, cx| {
            editor.format = rate.map(|sample_rate| EqualizerFormat {
                track_id: 99,
                generation: 0,
                sample_rate,
                channels: 2,
            });
            editor.sync_fields(cx);
            editor.update_response(cx);
            cx.notify();
        });
        draw(cx, handle);
        let input = editor.read_with(cx, |editor, _| {
            editor.fields[&EqField::Band(0, BandField::FrequencyHz)]
                .input
                .clone()
        });
        if matches!(rate, Some(1..=2)) {
            assert!(
                VisualTestContext::from_window(handle, cx)
                    .debug_bounds("eq-slider-band.0.frequency_hz")
                    .is_none()
            );
            assert!(
                VisualTestContext::from_window(handle, cx)
                    .debug_bounds("eq-node-7-0")
                    .is_none()
            );
            enter_number(cx, handle, &input, "1");
            press(cx, handle, "enter");
            click(cx, handle, "eq-step-band.0.frequency_hz-more");
            assert_eq!(
                input.read_with(cx, |input, _| input.text().to_owned()),
                "80"
            );
            editor.read_with(cx, |editor, _| {
                assert_eq!(
                    editor.response_error.as_deref(),
                    Some(editor.context.i18n.text("processing-response-unknown"))
                );
                assert!(editor.field_edit(&EqField::BandCount, "4").is_err());
                assert!(editor.field_edit(&EqField::BandCount, "2").is_ok());
            });
        } else {
            let maximum = rate
                .filter(|rate| *rate > 0)
                .map_or(96_000., |rate| f64::from(rate) * 0.499);
            editor.read_with(cx, |editor, _| {
                let key = EqField::Band(0, BandField::FrequencyHz);
                assert_eq!(editor.band_numeric_range(&key), Some((1., maximum, true)));
                let endpoint = editor.preview_number_text(&key, maximum);
                assert_eq!(endpoint.parse::<f64>().unwrap(), maximum);
                assert!(editor.field_edit(&key, &endpoint).is_ok());
            });
            if rate == Some(3) {
                editor.read_with(cx, |editor, _| {
                    assert!(editor.field_edit(&EqField::BandCount, "4").is_err());
                    assert!(editor.field_edit(&EqField::BandCount, "2").is_ok());
                });
            }
            if rate.is_some_and(|rate| rate > 0) {
                let node = VisualTestContext::from_window(handle, cx)
                    .debug_bounds("eq-node-7-0")
                    .unwrap();
                assert!(f32::from(node.origin.x).is_finite());
                assert!(f32::from(node.origin.y).is_finite());
            } else {
                assert!(editor.read_with(cx, |editor, _| editor.response.is_empty()));
            }
        }
        assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
    }
}

#[gpui::test]
fn low_rate_curve_pointer_keeps_preview_in_the_supported_frequency_interval(
    cx: &mut TestAppContext,
) {
    let (_directory, _runtime, owner, editor, handle) = fixture_with_owner(cx);
    owner.update(cx, |owner, _| {
        owner.command_active = true;
    });
    editor.update(cx, |editor, cx| {
        editor.format = Some(test_format(3, 2));
        editor.sync_fields(cx);
        editor.update_response(cx);
        cx.notify();
    });
    draw(cx, handle);
    let position = VisualTestContext::from_window(handle, cx)
        .debug_bounds("eq-node-7-0")
        .unwrap()
        .center();
    dispatch_pointer_event(
        cx,
        handle,
        MouseDownEvent {
            button: MouseButton::Left,
            position,
            ..Default::default()
        },
    );
    dispatch_pointer_event(
        cx,
        handle,
        MouseMoveEvent {
            position: position + point(px(-100.), px(0.)),
            pressed_button: Some(MouseButton::Left),
            ..Default::default()
        },
    );
    cx.update_window(handle, |_, window, cx| window.simulate_next_frame(cx))
        .unwrap();
    editor.read_with(cx, |editor, cx| {
        let frequency = editor.fields[&EqField::Band(0, BandField::FrequencyHz)]
            .input
            .read(cx)
            .text()
            .parse::<f64>()
            .unwrap();
        assert!((1.0..=1.497).contains(&frequency));
        assert!(editor.frequency_x(frequency).is_finite());
    });
    press(cx, handle, "escape");
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
}

#[gpui::test]
fn retired_slider_events_cannot_edit_a_replacement_or_hidden_band(cx: &mut TestAppContext) {
    for transition in [
        "remove", "remap", "select", "hide", "layout", "reopen", "block", "revision", "geometry",
        "kind",
    ] {
        let (_directory, runtime, owner, editor, handle) = fixture_with_owner(cx);
        owner.update(cx, |owner, _| {
            owner.command_active = true;
        });
        if transition == "remap" {
            click(cx, handle, "eq-node-7-2");
        }
        let selector = if transition == "remap" {
            "eq-slider-band.2.gain_db"
        } else {
            "eq-slider-band.0.gain_db"
        };
        let position = VisualTestContext::from_window(handle, cx)
            .debug_bounds(selector)
            .unwrap()
            .center();
        let (retired_slider, retired_step) = editor.read_with(cx, |editor, _| {
            let key = EqField::Band(editor.band, BandField::GainDb);
            (
                EqualizerEditor::slider_action(
                    editor.field_control(key),
                    editor.fields[&key].slider_bounds.clone(),
                ),
                EqualizerEditor::step_action(editor.field_control(key), 0.5),
            )
        });
        // Invoke the exact production callbacks with their painted identity.
        // Native key dispatch draws a dirty window synchronously, replacing
        // listeners before delivery; those would be fresh, not retired events.
        cx.update_window(handle, |_, window, cx| {
            match transition {
                "remove" | "remap" | "kind" => {
                    let edit = if transition == "kind" {
                        EqualizerEdit::BandField {
                            index: 0,
                            field: EqBandEdit::Kind(FilterKind::LowPass),
                        }
                    } else {
                        EqualizerEdit::RemoveBand { index: 0 }
                    };
                    assert!(
                        futures::executor::block_on(runtime.handle.request_command(
                            Command::EqualizerEdit {
                                expected_revision:
                                    runtime.handle.gui_snapshot().revisions.configuration,
                                edit
                            }
                        ))
                        .is_success()
                    );
                    owner.update(cx, |owner, cx| {
                        owner.reconcile(owner.context.snapshot(), cx)
                    });
                }
                "select" => editor.update(cx, |editor, cx| editor.focus_graph_band(1, window, cx)),
                "hide" => owner.update(cx, |owner, cx| {
                    owner.deactivate_equalizer_panel(PANEL, window, cx)
                }),
                "layout" | "reopen" => owner.update(cx, |owner, cx| {
                    if transition == "reopen" {
                        owner.sync_panels(&Default::default(), false, cx);
                    }
                    let state = Rc::clone(&owner.state);
                    let rebound = owner.equalizer_editor(
                        PANEL + 1,
                        EqTarget::Monitor,
                        &state.system.config.equalizer,
                        window,
                        cx,
                    );
                    assert_eq!(rebound.entity_id(), editor.entity_id());
                    assert_eq!(owner.equalizer_editors.editors.len(), 1);
                }),
                "block" | "revision" => editor.update(cx, |editor, cx| {
                    let mut state = Rc::clone(&editor.state);
                    if transition == "revision" {
                        Arc::make_mut(&mut Rc::make_mut(&mut state).system.config)
                            .processing_graph
                            .revision += 1;
                    }
                    let config = editor.config.clone();
                    editor.reconcile(
                        state,
                        &config,
                        EqAvailability {
                            blocked: transition == "block",
                            pending: 0,
                            format: editor.format,
                            collecting_revision: None,
                        },
                        editor.geometry_epoch,
                        cx,
                    );
                }),
                "geometry" => editor.update(cx, |editor, _| editor.geometry_epoch += 1),
                _ => unreachable!(),
            }
            let before = editor
                .read(cx)
                .fields
                .iter()
                .map(|(key, field)| (*key, field.input.read(cx).text().to_owned()))
                .collect::<HashMap<_, _>>();
            editor.update(cx, |editor, cx| {
                for key in [SliderKey::Increase, SliderKey::End] {
                    retired_slider(editor, SliderInput::Key(key), window, cx);
                }
                retired_slider(
                    editor,
                    SliderInput::PointerDown {
                        position,
                        alt: false,
                    },
                    window,
                    cx,
                );
                retired_step(editor, window, cx);
                assert!(editor.field_drag.is_none());
                assert_eq!(editor.pointer_count.get(), 0);
            });
            let after = editor
                .read(cx)
                .fields
                .iter()
                .map(|(key, field)| (*key, field.input.read(cx).text().to_owned()))
                .collect::<HashMap<_, _>>();
            assert_eq!(before, after, "retired slider after {transition}");
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            owner.read_with(cx, |owner, _| owner.commands.is_empty()),
            "retired slider after {transition}"
        );
        // Reopen/reconcile the current projection, then prove that newly
        // painted native slider and step events still edit and submit.
        cx.update_window(handle, |_, window, cx| {
            owner.update(cx, |owner, cx| {
                owner.pending = 0;
                owner.reconcile(owner.context.snapshot(), cx);
                let config = owner.state.system.config.equalizer.clone();
                assert_eq!(
                    owner.equalizer_editor(PANEL, EqTarget::Monitor, &config, window, cx),
                    editor
                );
            });
            editor.update(cx, |editor, cx| editor.focus_graph_band(0, window, cx));
        })
        .unwrap();
        draw(cx, handle);
        click(cx, handle, "eq-slider-band.0.frequency_hz");
        if !matches!(transition, "remap" | "reopen") {
            assert_eq!(
                owner.read_with(cx, |owner, _| owner.commands.len()),
                1,
                "fresh pointer submission after {transition}"
            );
            continue;
        }
        acknowledge_front(cx, &runtime, &owner, true);
        draw(cx, handle);
        press(cx, handle, "end");
        editor.read_with(cx, |editor, cx| {
            assert_eq!(
                editor.fields[&EqField::Band(0, BandField::FrequencyHz)]
                    .input
                    .read(cx)
                    .text(),
                "96000",
                "fresh slider after {transition}"
            );
        });
        acknowledge_front(cx, &runtime, &owner, true);
        draw(cx, handle);
        click(cx, handle, "eq-step-band.0.frequency_hz-less");
        editor.read_with(cx, |editor, cx| {
            assert_eq!(
                editor.fields[&EqField::Band(0, BandField::FrequencyHz)]
                    .input
                    .read(cx)
                    .text(),
                "95999",
                "fresh step after {transition}"
            );
        });
        acknowledge_front(cx, &runtime, &owner, true);
        assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
        assert_eq!(
            runtime.handle.gui_snapshot().system.config.equalizer.bands[0].frequency_hz,
            95_999.,
            "fresh frequency must reach Core after {transition}"
        );
    }
}

#[gpui::test]
fn numeric_display_does_not_quantize_untouched_configuration_or_user_text(cx: &mut TestAppContext) {
    let (_directory, runtime, owner, editor, handle) = fixture_with_owner(cx);
    owner.update(cx, |owner, _| owner.command_active = true);
    let input = editor.read_with(cx, |editor, _| {
        assert_eq!(editor.config.bands[0].q, std::f64::consts::FRAC_1_SQRT_2);
        editor.fields[&EqField::Band(0, BandField::Q)].input.clone()
    });
    editor.update(cx, |editor, cx| {
        editor.submit_field(&EqField::Band(0, BandField::Q), cx)
    });
    draw(cx, handle);
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
    let text = "0.8123456789";
    enter_number(cx, handle, &input, text);
    assert_eq!(
        input.read_with(cx, |input, _| input.text().to_owned()),
        text
    );
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
    press(cx, handle, "enter");
    owner.read_with(cx, |owner, _| {
        assert!(matches!(&owner.commands.front().unwrap().command,
            Command::EqualizerEdit { edit: EqualizerEdit::BandField { index: 0, field: EqBandEdit::Q(value) }, .. } if *value == 0.8123456789));
    });
    acknowledge_front(cx, &runtime, &owner, true);
    editor.read_with(cx, |editor, cx| {
        assert!(!editor.fields[&EqField::Band(0, BandField::Q)].dirty);
        assert_eq!(
            editor.fields[&EqField::Band(0, BandField::Q)]
                .input
                .read(cx)
                .text(),
            text
        );
        assert_eq!(editor.config.bands[0].q, 0.8123456789);
    });
}

#[gpui::test]
fn band_numbers_validate_and_submit_only_on_enter(cx: &mut TestAppContext) {
    let (_directory, _runtime, owner, editor, handle) = fixture_with_owner(cx);
    owner.update(cx, |owner, _| owner.command_active = true);
    let input = editor.read_with(cx, |editor, _| {
        editor.fields[&EqField::Band(0, BandField::Q)].input.clone()
    });
    for (text, expected) in [("-", 0), ("21", 0), ("1e", 0), ("2.5", 1)] {
        enter_number(cx, handle, &input, text);
        assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
        press(cx, handle, "enter");
        assert_eq!(
            owner.read_with(cx, |owner, _| owner.commands.len()),
            expected
        );
    }
    owner.read_with(cx, |owner, _| {
        assert!(matches!(&owner.commands.front().unwrap().command,
            Command::EqualizerEdit { edit: EqualizerEdit::BandField { index: 0, field: EqBandEdit::Q(value) }, .. } if *value == 2.5));
    });
}

#[gpui::test]
fn graph_drag_links_numeric_preview_and_cancellation_restores_committed_text(
    cx: &mut TestAppContext,
) {
    use gpui::InputEvent as _;
    let (_directory, _runtime, owner, editor, handle) = fixture_with_owner(cx);
    use crate::gui::layout::{Layout, Node, Panel};
    let mut panels = crate::gui::workspace::WorkspacePanels::default();
    let layout = Layout {
        root: Some(Node::Tabs {
            id: 1,
            panels: vec![Panel {
                id: PANEL,
                kind: "audio_processing".into(),
                show_tab_bar: true,
                audio_visualizer: None,
                artwork: None,
            }],
            active: PANEL,
        }),
        next_id: PANEL + 1,
        locked: false,
    };
    panels.reconcile(&layout);
    owner.update(cx, |owner, cx| owner.sync_panels(&panels, true, cx));
    owner.update(cx, |owner, _| owner.command_active = true);
    let position = VisualTestContext::from_window(handle, cx)
        .debug_bounds("eq-node-7-0")
        .unwrap()
        .center();
    cx.update_window(handle, |_, window, cx| {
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
            MouseMoveEvent {
                position: position + point(px(40.), px(-18.)),
                pressed_button: Some(MouseButton::Left),
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        window.simulate_next_frame(cx);
        editor.update(cx, |editor, cx| {
            let drag = editor.drag.as_ref().unwrap();
            assert!(drag.moved);
            let frequency = editor.fields[&EqField::Band(0, BandField::FrequencyHz)]
                .input
                .read(cx)
                .text()
                .parse::<f64>()
                .unwrap();
            let gain = editor.fields[&EqField::Band(0, BandField::GainDb)]
                .input
                .read(cx)
                .text()
                .parse::<f64>()
                .unwrap();
            assert!((frequency - drag.frequency).abs() <= 0.05);
            assert!((gain - drag.gain).abs() <= 0.005);
        });
        // Unchanged demand preserves the gesture; hiding the same layout
        // still cancels it even though the structural revision is unchanged.
        owner.update(cx, |owner, cx| owner.sync_panels(&panels, true, cx));
        assert!(editor.read_with(cx, |editor, _| editor.drag.is_some()));
        owner.update(cx, |owner, cx| owner.sync_panels(&panels, false, cx));
        editor.read_with(cx, |editor, _| {
            assert!(!editor.active);
            assert!(editor.drag.is_none());
            assert_eq!(editor.pointer_count.get(), 0);
        });
        // Clean inputs retire while hidden and are rebuilt from committed
        // values when the panel is rendered again.
        owner.update(cx, |owner, cx| {
            owner.sync_panels(&panels, true, cx);
            let _ = owner.equalizer_view(PANEL, window, cx);
        });
        editor.update(cx, |editor, cx| {
            assert!(editor.drag.is_none());
            for key in [
                &EqField::Band(0, BandField::FrequencyHz),
                &EqField::Band(0, BandField::GainDb),
            ] {
                assert_eq!(
                    editor.fields[key].input.read(cx).text(),
                    editor.fields[key].committed
                );
            }
            assert_eq!(editor.pointer_count.get(), 0);
        });
        // Named layouts may reuse numeric IDs: the published layout revision
        // still retires native identities without replacing the target draft owner.
        let previous_epoch = editor.read(cx).native_epoch;
        panels.reconcile(&layout);
        owner.update(cx, |owner, cx| {
            owner.sync_panels(&panels, true, cx);
            assert!(!editor.read(cx).active);
            assert_ne!(editor.read(cx).native_epoch, previous_epoch);
            let state = Rc::clone(&owner.state);
            let current = owner.equalizer_editor(
                PANEL,
                EqTarget::Monitor,
                &state.system.config.equalizer,
                window,
                cx,
            );
            assert_eq!(current.entity_id(), editor.entity_id());
            assert_eq!(owner.equalizer_editors.editors.len(), 1);
        });
    })
    .unwrap();
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
}

#[gpui::test]
fn slider_geometry_changes_cancel_capture_without_committing(cx: &mut TestAppContext) {
    use gpui::InputEvent as _;
    let (_directory, _runtime, owner, editor, handle) = fixture_with_owner(cx);
    owner.update(cx, |owner, _| owner.command_active = true);
    let position = VisualTestContext::from_window(handle, cx)
        .debug_bounds("eq-slider-band.0.gain_db")
        .unwrap()
        .center();
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_event(
            MouseDownEvent {
                button: MouseButton::Left,
                position,
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        editor.update(cx, |editor, cx| {
            assert!(editor.field_drag.is_some());
            editor.geometry_epoch = editor.geometry_epoch.wrapping_add(1);
            editor.move_field_slider(position + point(px(40.), px(0.)), window, cx);
            assert!(editor.field_drag.is_none());
            assert_eq!(editor.pointer_count.get(), 0);
            let field = &editor.fields[&EqField::Band(0, BandField::GainDb)];
            assert_eq!(field.input.read(cx).text(), field.committed);
        });
    })
    .unwrap();
    draw(cx, handle);
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
}

#[gpui::test]
fn slider_escape_discards_preview_and_late_release(cx: &mut TestAppContext) {
    let (_directory, _runtime, owner, editor, handle) = fixture_with_owner(cx);
    owner.update(cx, |owner, _| owner.command_active = true);
    let bounds = VisualTestContext::from_window(handle, cx)
        .debug_bounds("eq-slider-band.0.gain_db")
        .unwrap();
    let position = slider_point(bounds, 0.75);
    dispatch_pointer_event(
        cx,
        handle,
        MouseDownEvent {
            button: MouseButton::Left,
            position,
            ..Default::default()
        },
    );
    cx.update_window(handle, |_, window, cx| window.simulate_next_frame(cx))
        .unwrap();
    let key = EqField::Band(0, BandField::GainDb);
    editor.read_with(cx, |editor, cx| {
        assert_eq!(editor.fields[&key].input.read(cx).text(), "12");
    });
    press(cx, handle, "escape");
    dispatch_pointer_event(
        cx,
        handle,
        MouseUpEvent {
            button: MouseButton::Left,
            position,
            ..Default::default()
        },
    );
    editor.read_with(cx, |editor, cx| {
        assert!(editor.field_drag.is_none());
        assert_eq!(editor.fields[&key].input.read(cx).text(), "-8");
    });
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
}

// Keep dispatch paused, execute the actual queued command in Core, then
// deliver its real ack through the production reconciliation/identity guards.
fn acknowledge_front(
    cx: &mut TestAppContext,
    runtime: &CoreRuntime,
    owner: &Entity<AudioProcessing>,
    success: bool,
) {
    let submission = owner.update(cx, |owner, _| owner.commands.pop_front().unwrap());
    let graph_command = matches!(&submission.command, Command::ProcessingGraphEdit { .. });
    let ack = futures::executor::block_on(runtime.handle.request_command(submission.command));
    assert_eq!(ack.is_success(), success, "{:?}", ack.error());
    owner.update(cx, |owner, cx| {
        owner.pending = owner.pending.saturating_sub(1);
        owner.finish_equalizer_command(success);
        owner.reconcile(owner.context.snapshot(), cx);
        if graph_command {
            owner.graph_ack(ack.status(), true, cx);
        }
        if let Some(field) = submission.equalizer_field {
            owner.finish_equalizer_field(field, success, cx);
        }
        owner.finish_released_equalizer_position(cx);
        owner.reconcile(owner.context.snapshot(), cx);
    });
    cx.run_until_parked();
}

fn enter_number(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    input: &Entity<Input>,
    text: &str,
) {
    use gpui::EntityInputHandler as _;
    cx.update_window(handle, |_, window, cx| {
        input.update(cx, |input, cx| {
            input.focus_and_select_all(window, cx);
            input.replace_text_in_range(None, text, window, cx);
        });
    })
    .unwrap();
    draw(cx, handle);
}

#[gpui::test]
fn stale_monitor_edit_rejection_keeps_numeric_draft(cx: &mut TestAppContext) {
    let (_directory, runtime, owner, editor, handle) = fixture_with_owner(cx);
    owner.update(cx, |owner, _| owner.command_active = true);
    let input = editor.read_with(cx, |editor, _| {
        editor.fields[&EqField::Band(0, BandField::Q)].input.clone()
    });
    enter_number(cx, handle, &input, "2.5");
    press(cx, handle, "enter");
    assert_eq!(owner.read_with(cx, |owner, _| owner.commands.len()), 1);
    let ack = futures::executor::block_on(runtime.handle.request_command(Command::EqualizerEdit {
        expected_revision: runtime.handle.gui_snapshot().revisions.configuration,
        edit: EqualizerEdit::BandField {
            index: 0,
            field: EqBandEdit::GainDb(4.0),
        },
    }));
    assert!(ack.is_success());
    acknowledge_front(cx, &runtime, &owner, false);
    editor.read_with(cx, |editor, cx| {
        let field = &editor.fields[&EqField::Band(0, BandField::Q)];
        assert!(field.dirty);
        assert_eq!(field.input.read(cx).text(), "2.5");
    });
    assert_eq!(
        runtime.handle.config_snapshot().equalizer.bands[0].gain_db,
        4.0
    );
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
}

#[gpui::test]
fn successful_old_ack_does_not_overwrite_or_submit_new_numeric_text(cx: &mut TestAppContext) {
    let (_directory, runtime, owner, editor, handle) = fixture_with_owner(cx);
    owner.update(cx, |owner, _| owner.command_active = true);
    let key = EqField::Band(0, BandField::Q);
    let input = editor.read_with(cx, |editor, _| editor.fields[&key].input.clone());
    enter_number(cx, handle, &input, "1.1");
    press(cx, handle, "enter");
    enter_number(cx, handle, &input, "3.3");
    acknowledge_front(cx, &runtime, &owner, true);
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
    editor.read_with(cx, |editor, cx| {
        assert_eq!(editor.config.bands[0].q, 1.1);
        assert_eq!(input.read(cx).text(), "3.3");
        assert!(editor.fields[&key].dirty);
    });
    press(cx, handle, "enter");
    acknowledge_front(cx, &runtime, &owner, true);
    editor.read_with(cx, |editor, _| {
        assert_eq!(editor.config.bands[0].q, 3.3);
        assert!(!editor.fields[&key].dirty);
    });
}

#[gpui::test]
fn late_numeric_ack_displays_latest_core_value_but_preserves_matching_precision(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, owner, editor, handle) = fixture_with_owner(cx);
    owner.update(cx, |owner, _| owner.command_active = true);
    let input = editor.read_with(cx, |editor, _| {
        editor.fields[&EqField::Band(0, BandField::Q)].input.clone()
    });
    for (text, external, authoritative) in [
        ("0.8123456789", EqBandEdit::Q(0.923456789), 0.923456789),
        ("0.8345678901", EqBandEdit::GainDb(1.25), 0.8345678901),
        ("0.845678901200", EqBandEdit::Q(0.8456789012), 0.8456789012),
        ("0.923456789", EqBandEdit::Q(0.923499999), 0.923499999),
    ] {
        enter_number(cx, handle, &input, text);
        press(cx, handle, "enter");
        let issued = owner.update(cx, |owner, _| owner.commands.pop_front().unwrap());
        assert!(
            futures::executor::block_on(runtime.handle.request_command(issued.command))
                .is_success()
        );
        // Core accepts the local number, then another client updates Core
        // before this editor receives its successful local acknowledgement.
        assert!(
            futures::executor::block_on(runtime.handle.request_command(Command::EqualizerEdit {
                expected_revision: runtime.handle.gui_snapshot().revisions.configuration,
                edit: EqualizerEdit::BandField {
                    index: 0,
                    field: external
                },
            }))
            .is_success()
        );
        owner.update(cx, |owner, cx| {
            owner.reconcile(owner.context.snapshot(), cx);
        });
        cx.run_until_parked();
        draw(cx, handle);
        editor.read_with(cx, |editor, cx| {
            assert!(editor.fields[&EqField::Band(0, BandField::Q)].dirty);
            assert_eq!(input.read(cx).text(), text);
            assert_eq!(editor.config.bands[0].q, authoritative);
        });
        owner.update(cx, |owner, cx| {
            owner.pending = owner.pending.saturating_sub(1);
            owner.finish_equalizer_command(true);
            owner.finish_equalizer_field(issued.equalizer_field.unwrap(), true, cx);
            owner.reconcile(owner.context.snapshot(), cx);
        });
        cx.run_until_parked();
        draw(cx, handle);
        editor.read_with(cx, |editor, cx| {
            assert!(!editor.fields[&EqField::Band(0, BandField::Q)].dirty);
            if text.parse::<f64>().unwrap() == authoritative {
                assert_eq!(input.read(cx).text(), text);
            } else {
                assert_ne!(input.read(cx).text(), text);
            }
            assert_eq!(editor.config.bands[0].q, authoritative);
        });
        assert_eq!(
            runtime.handle.gui_snapshot().system.config.equalizer.bands[0].q,
            authoritative
        );
        assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
    }
}

fn select_node_target(
    cx: &mut TestAppContext,
    runtime: &CoreRuntime,
    owner: &Entity<AudioProcessing>,
    editor: &Entity<EqualizerEditor>,
) -> u64 {
    let snapshot = runtime.handle.gui_snapshot();
    let id = snapshot.system.config.processing_graph.next_id;
    assert!(
        futures::executor::block_on(
            runtime
                .handle
                .request_command(Command::ProcessingGraphEdit {
                    expected_revision: snapshot.system.config.processing_graph.revision,
                    edit: Box::new(GraphEdit::Add {
                        kind: GraphNodeKind::Equalizer {
                            config: snapshot.system.config.equalizer.clone(),
                            implementation: Default::default(),
                        },
                        position: [120., 120.],
                    }),
                })
        )
        .is_success()
    );
    owner.update(cx, |owner, cx| {
        owner.reconcile(owner.context.snapshot(), cx);
        let state = Rc::clone(&owner.state);
        let target = EqTarget::Node(id);
        let config = target_config(&state, target).unwrap();
        editor.update(cx, |editor, cx| {
            editor.target = target;
            editor.reconcile(
                Rc::clone(&state),
                config,
                EqAvailability {
                    blocked: false,
                    pending: 0,
                    format: state.equalizer_format(),
                    collecting_revision: None,
                },
                owner.geometry_epoch,
                cx,
            );
        });
        owner.equalizer_editors.editors.remove(&EqTarget::Monitor);
        owner
            .equalizer_editors
            .editors
            .insert(target, editor.clone());
        owner.equalizer_editors.active = Some((PANEL, target));
        owner.command_active = true;
    });
    id
}

#[gpui::test]
fn node_reset_restores_default_implementation_and_retires_inspector_drafts(
    cx: &mut TestAppContext,
) {
    use super::super::graph_editor::{GraphField, NodeField};
    use rivu_format::config::processing_graph::EqImplementation;
    let (_directory, runtime, owner, editor, handle) = fixture_with_owner(cx);
    let id = select_node_target(cx, &runtime, &owner, &editor);
    let snapshot = runtime.handle.gui_snapshot();
    assert!(
        futures::executor::block_on(
            runtime
                .handle
                .request_command(Command::ProcessingGraphEdit {
                    expected_revision: snapshot.system.config.processing_graph.revision,
                    edit: Box::new(GraphEdit::Replace {
                        id,
                        kind: GraphNodeKind::Equalizer {
                            config: snapshot.system.config.equalizer.clone(),
                            implementation: EqImplementation::LinearPhase { taps: 4097 },
                        },
                    }),
                })
        )
        .is_success()
    );
    let before = runtime
        .handle
        .gui_snapshot()
        .system
        .config
        .processing_graph
        .clone();
    let node = before.nodes.iter().find(|node| node.id == id).unwrap();
    let implementation = FieldKey::Graph(NodeField::new(node, GraphField::Implementation));
    let taps = FieldKey::Graph(NodeField::new(node, GraphField::Taps));
    owner.update(cx, |owner, cx| {
        owner.reconcile(owner.context.snapshot(), cx);
        owner.field(implementation, "Implementation", "linear_phase".into(), cx);
        owner.field(taps, "Taps", "4097".into(), cx);
        owner.stage_graph_text(implementation, "iir".into(), cx);
        owner.stage_graph_text(taps, "8193".into(), cx);
        owner.reconcile(owner.context.snapshot(), cx);
    });
    draw(cx, handle);
    editor.read_with(cx, |editor, cx| {
        assert!(editor.blocked);
        assert!(!editor.reset_locked(cx));
    });
    click(cx, handle, "eq-reset-7");
    owner.read_with(cx, |owner, _| {
        assert!(!owner.fields[&implementation].dirty);
        assert!(!owner.fields[&taps].dirty);
        assert!(matches!(&owner.commands.front().unwrap().command,
            Command::ProcessingGraphEdit { edit, .. }
                if matches!(edit.as_ref(), GraphEdit::Replace {
                    id: target,
                    kind: GraphNodeKind::Equalizer {
                        implementation: EqImplementation::Iir, ..
                    },
                } if *target == id)));
    });
    acknowledge_front(cx, &runtime, &owner, true);
    let after = runtime.handle.gui_snapshot();
    let mut expected = before;
    expected.revision += 1;
    expected
        .nodes
        .iter_mut()
        .find(|node| node.id == id)
        .unwrap()
        .kind = GraphNodeKind::Equalizer {
        config: EqualizerConfig {
            enabled: true,
            ..Default::default()
        },
        implementation: EqImplementation::Iir,
    };
    assert_eq!(after.system.config.processing_graph, expected);
    assert_eq!(
        after.system.config.equalizer,
        snapshot.system.config.equalizer
    );
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
}

#[gpui::test]
fn fir_node_plots_realized_kernel_and_refreshes_when_only_taps_change(cx: &mut TestAppContext) {
    let (_directory, runtime, owner, editor, handle) = fixture_with_owner(cx);
    let id = select_node_target(cx, &runtime, &owner, &editor);
    let notch = EqualizerConfig {
        enabled: true,
        bands: vec![EqBand {
            kind: FilterKind::Notch,
            frequency_hz: 1_000.,
            q: 8.,
            ..Default::default()
        }],
        ..Default::default()
    };
    let replace = |implementation, cx: &mut TestAppContext| {
        let revision = runtime
            .handle
            .gui_snapshot()
            .system
            .config
            .processing_graph
            .revision;
        assert!(
            futures::executor::block_on(runtime.handle.request_command(
                Command::ProcessingGraphEdit {
                    expected_revision: revision,
                    edit: Box::new(GraphEdit::Replace {
                        id,
                        kind: GraphNodeKind::Equalizer {
                            config: notch.clone(),
                            implementation,
                        },
                    }),
                }
            ))
            .is_success()
        );
        // The headless fixture has no stream; pin the plotting format and
        // let the editor's own reconcile decide whether to recompute.
        let state = runtime.handle.gui_snapshot();
        editor.update(cx, |editor, cx| {
            editor.format = Some(test_format(48_000, 1));
            let config = target_config(&state, editor.target).unwrap().clone();
            editor.reconcile(
                Rc::new(state),
                &config,
                EqAvailability {
                    blocked: false,
                    pending: 0,
                    format: editor.format,
                    collecting_revision: None,
                },
                editor.geometry_epoch,
                cx,
            );
        });
    };
    let assert_realized = |taps, cx: &mut TestAppContext| {
        cx.run_until_parked();
        editor.read_with(cx, |editor, _| {
            assert!(editor.realized_current && editor.realized_task.is_none());
            let mut expected = vec![0.; editor.frequencies.len()];
            rivu_dsp::equalizer::fir::FirEqualizer::sample_response_db(
                &notch,
                48_000,
                1,
                0,
                taps,
                &editor.frequencies,
                &mut expected,
            )
            .unwrap();
            assert_eq!(editor.realized.as_slice(), expected);
        });
    };
    replace(EqImplementation::LinearPhase { taps: 257 }, cx);
    editor.update(cx, |editor, cx| editor.update_response(cx));
    assert_realized(257, cx);
    draw(cx, handle);
    let (target_samples, target_computations, short_samples) = editor.read_with(cx, |editor, _| {
        (
            Arc::clone(&editor.response),
            editor.response_computations,
            Arc::clone(&editor.realized),
        )
    });
    // Supersede a tap-only request before its result can publish on the UI thread.
    replace(EqImplementation::LinearPhase { taps: 513 }, cx);
    replace(EqImplementation::LinearPhase { taps: 8_193 }, cx);
    editor.read_with(cx, |editor, _| {
        assert!(editor.realized_task.is_some() && !editor.realized_current);
        assert!(editor.fir_deviation_caption().is_none());
        assert!(Arc::ptr_eq(&short_samples, &editor.realized));
        assert!(Arc::ptr_eq(&target_samples, &editor.response));
        assert_eq!(editor.response_computations, target_computations);
    });
    assert_realized(8_193, cx);
    draw(cx, handle);
    let mut window = VisualTestContext::from_window(handle, cx);
    let graph = window.debug_bounds("eq-graph-7").unwrap();
    let caption = window.debug_bounds("eq-fir-caption-7").unwrap();
    assert!(graph.contains(&caption.origin) && graph.contains(&caption.bottom_right()));
    assert!(
        caption.bottom() + px(4.) >= graph.bottom(),
        "{caption:?} in {graph:?}"
    );
    // IIR clears the displayed FIR curve and cancels any queued publication.
    replace(EqImplementation::LinearPhase { taps: 257 }, cx);
    replace(EqImplementation::Iir, cx);
    cx.run_until_parked();
    editor.read_with(cx, |editor, _| {
        assert!(editor.realized.is_empty() && editor.realized_task.is_none());
        assert!(!editor.realized_current);
        assert!(Arc::ptr_eq(&target_samples, &editor.response));
        assert_eq!(editor.response_computations, target_computations);
    });
}

#[gpui::test]
fn accepted_node_revision_rebases_latest_draft_but_external_revision_never_replays_it(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, owner, editor, handle) = fixture_with_owner(cx);
    let id = select_node_target(cx, &runtime, &owner, &editor);
    draw(cx, handle);
    let input = editor.read_with(cx, |editor, _| {
        editor.fields[&EqField::Band(0, BandField::Q)].input.clone()
    });
    enter_number(cx, handle, &input, "1.2");
    press(cx, handle, "enter");
    // The real parent reconciles while the graph command is still in flight.
    // Its serialization lock must not disable collection of newer native text.
    owner.update(cx, |owner, cx| {
        owner.reconcile(owner.context.snapshot(), cx)
    });
    draw(cx, handle);
    enter_number(cx, handle, &input, "2.3");
    acknowledge_front(cx, &runtime, &owner, true);
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
    editor.read_with(cx, |editor, _| {
        assert_eq!(
            editor.fields[&EqField::Band(0, BandField::Q)].draft_revision,
            Some(2)
        );
    });
    enter_number(cx, handle, &input, "3.4");
    assert!(
        futures::executor::block_on(
            runtime
                .handle
                .request_command(Command::ProcessingGraphEdit {
                    expected_revision: 2,
                    edit: Box::new(GraphEdit::Move {
                        id,
                        position: [200., 180.]
                    }),
                })
        )
        .is_success()
    );
    owner.update(cx, |owner, cx| {
        owner.reconcile(owner.context.snapshot(), cx)
    });
    press(cx, handle, "enter");
    draw(cx, handle);
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
    editor.read_with(cx, |editor, cx| {
        assert!(editor.fields[&EqField::Band(0, BandField::Q)].dirty);
        assert_eq!(
            editor.fields[&EqField::Band(0, BandField::Q)]
                .input
                .read(cx)
                .text(),
            "3.4"
        );
        assert_eq!(
            editor.fields[&EqField::Band(0, BandField::Q)].draft_revision,
            Some(2)
        );
        assert_eq!(editor.revision, 3);
        assert!(editor.error.is_some());
        assert_eq!(editor.config.bands[0].q, 1.2);
    });
    owner.update(cx, |owner, cx| owner.discard_node_equalizer_drafts(id, cx));
    editor.read_with(cx, |editor, cx| {
        assert!(!editor.fields[&EqField::Band(0, BandField::Q)].dirty);
        assert_eq!(
            editor.fields[&EqField::Band(0, BandField::Q)]
                .input
                .read(cx)
                .text(),
            "1.2"
        );
        assert!(editor.error.is_none());
    });
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
    enter_number(cx, handle, &input, "4.5");
    press(cx, handle, "enter");
    acknowledge_front(cx, &runtime, &owner, true);
    editor.read_with(cx, |editor, _| assert_eq!(editor.config.bands[0].q, 4.5));
}

fn dispatch_pointer_event(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    event: impl gpui::InputEvent,
) {
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_event(event.to_platform_input(), cx);
    })
    .unwrap();
}

fn slider_point(bounds: Bounds<Pixels>, fraction: f32) -> Point<Pixels> {
    point(
        bounds.origin.x + bounds.size.width * fraction,
        bounds.center().y,
    )
}

#[gpui::test]
fn node_revision_invalidates_slider_release_before_editor_reconcile(cx: &mut TestAppContext) {
    let (_directory, runtime, owner, editor, handle) = fixture_with_owner(cx);
    let id = select_node_target(cx, &runtime, &owner, &editor);
    draw(cx, handle);
    let bounds = VisualTestContext::from_window(handle, cx)
        .debug_bounds("eq-slider-band.0.gain_db")
        .unwrap();
    dispatch_pointer_event(
        cx,
        handle,
        MouseDownEvent {
            button: MouseButton::Left,
            position: slider_point(bounds, 0.25),
            ..Default::default()
        },
    );
    draw(cx, handle);
    assert!(
        futures::executor::block_on(
            runtime
                .handle
                .request_command(Command::ProcessingGraphEdit {
                    expected_revision: 1,
                    edit: Box::new(GraphEdit::Move {
                        id,
                        position: [200., 180.]
                    }),
                })
        )
        .is_success()
    );
    // Release can see the authoritative snapshot before the view reconciles.
    dispatch_pointer_event(
        cx,
        handle,
        MouseUpEvent {
            button: MouseButton::Left,
            position: slider_point(bounds, 0.9),
            ..Default::default()
        },
    );
    draw(cx, handle);
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
    editor.read_with(cx, |editor, cx| {
        let field = &editor.fields[&EqField::Band(0, BandField::GainDb)];
        assert!(!field.dirty);
        assert_eq!(field.input.read(cx).text(), field.committed);
        assert!(editor.field_drag.is_none());
        assert_eq!(editor.pointer_count.get(), 0);
    });
}

struct ParentInspectorWindow {
    owner: Entity<AudioProcessing>,
    _subscription: Subscription,
}

impl Render for ParentInspectorWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.owner
            .update(cx, |owner, cx| owner.render_panel(PANEL, window, cx))
    }
}

#[gpui::test]
fn parent_inspector_slider_previews_then_commits_only_the_release_value(cx: &mut TestAppContext) {
    let (_directory, runtime, owner, editor) = editor_fixture(cx);
    let id = select_node_target(cx, &runtime, &owner, &editor);
    let window = cx.open_window(size(px(1200.), px(1200.)), {
        let owner = owner.clone();
        move |_, cx| ParentInspectorWindow {
            _subscription: cx.observe(&owner, |_, _, cx| cx.notify()),
            owner,
        }
    });
    let handle = window.into();
    cx.update_window(handle, |_, window, _| window.activate_window())
        .unwrap();
    draw(cx, handle);
    // The production panel measures the workbench before showing its inspector.
    draw(cx, handle);
    let node_position = owner.read_with(cx, |owner, _| {
        let bounds = owner.graph_editor.bounds.get().unwrap().0;
        bounds.origin + point(px(24. + 120. + 200.), px(24. + 120. + 16.))
    });
    dispatch_pointer_event(
        cx,
        handle,
        MouseDownEvent {
            button: MouseButton::Left,
            position: node_position,
            ..Default::default()
        },
    );
    dispatch_pointer_event(
        cx,
        handle,
        MouseUpEvent {
            button: MouseButton::Left,
            position: node_position,
            ..Default::default()
        },
    );
    draw(cx, handle);
    let bounds = VisualTestContext::from_window(handle, cx)
        .debug_bounds("eq-slider-band.0.gain_db")
        .unwrap();
    dispatch_pointer_event(
        cx,
        handle,
        MouseDownEvent {
            button: MouseButton::Left,
            position: slider_point(bounds, 0.25),
            ..Default::default()
        },
    );
    draw(cx, handle);
    assert_eq!(
        VisualTestContext::from_window(handle, cx)
            .debug_bounds("eq-slider-band.0.gain_db")
            .unwrap(),
        bounds
    );
    for fraction in [0.5, 0.6, 0.75] {
        dispatch_pointer_event(
            cx,
            handle,
            MouseMoveEvent {
                position: slider_point(bounds, fraction),
                pressed_button: Some(MouseButton::Left),
                ..Default::default()
            },
        );
    }
    assert!(editor.read_with(cx, |editor, _| editor.response_frame_pending));
    cx.update_window(handle, |_, window, cx| window.simulate_next_frame(cx))
        .unwrap();
    editor.read_with(cx, |editor, cx| {
        assert!(editor.field_drag.is_some());
        assert_eq!(
            editor.fields[&EqField::Band(0, BandField::GainDb)]
                .input
                .read(cx)
                .text(),
            "12"
        );
    });
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
    let state = runtime.handle.gui_snapshot();
    assert_eq!(
        target_config(&state, EqTarget::Node(id)).unwrap().bands[0].gain_db,
        -8.
    );
    dispatch_pointer_event(
        cx,
        handle,
        MouseMoveEvent {
            position: slider_point(bounds, 0.8),
            pressed_button: Some(MouseButton::Left),
            ..Default::default()
        },
    );
    assert!(editor.read_with(cx, |editor, _| editor.response_frame_pending));
    dispatch_pointer_event(
        cx,
        handle,
        MouseUpEvent {
            button: MouseButton::Left,
            position: slider_point(bounds, 0.9),
            ..Default::default()
        },
    );
    draw(cx, handle);
    assert_eq!(owner.read_with(cx, |owner, _| owner.commands.len()), 1);
    acknowledge_front(cx, &runtime, &owner, true);
    assert!(editor.read_with(cx, |editor, _| editor.field_drag.is_none()));
    let state = runtime.handle.gui_snapshot();
    assert!(
        (target_config(&state, EqTarget::Node(id)).unwrap().bands[0].gain_db - 19.2).abs() < 0.01
    );
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
}

#[gpui::test]
fn graph_response_frames_coalesce_and_retire_with_their_drag(cx: &mut TestAppContext) {
    for transition in ["cancel", "hide", "replace", "restart"] {
        let (_directory, _runtime, owner, editor, handle) = fixture_with_owner(cx);
        owner.update(cx, |owner, _| owner.command_active = true);
        editor.update(cx, |editor, cx| {
            // Supply the headless fixture's plotting format; pointer fences
            // still use its real, unchanged no-stream snapshot.
            editor.format = Some(test_format(48_000, 2));
            editor.update_response(cx);
            editor.update_response(cx);
            cx.notify();
        });
        draw(cx, handle);
        let position = VisualTestContext::from_window(handle, cx)
            .debug_bounds("eq-node-7-0")
            .unwrap()
            .center();
        dispatch_pointer_event(
            cx,
            handle,
            MouseDownEvent {
                button: MouseButton::Left,
                position,
                ..Default::default()
            },
        );
        let computations = editor.read_with(cx, |editor, _| editor.response_computations);
        for step in 1..=8 {
            dispatch_pointer_event(
                cx,
                handle,
                MouseMoveEvent {
                    position: position + point(px(step as f32 * 5.), px(-18.)),
                    pressed_button: Some(MouseButton::Left),
                    ..Default::default()
                },
            );
        }
        editor.read_with(cx, |editor, _| {
            assert!(editor.response_frame_pending);
            assert_eq!(editor.response_computations, computations);
        });
        cx.update_window(handle, |_, window, cx| window.simulate_next_frame(cx))
            .unwrap();
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.response_computations, computations + 1);
            assert!(!editor.response_frame_pending);
            let drag = editor.drag.as_ref().unwrap();
            let mut preview = editor.config.clone();
            preview.bands[drag.band].frequency_hz = drag.frequency;
            preview.bands[drag.band].gain_db = drag.gain;
            let mut expected = vec![0.; editor.frequencies.len()];
            preview
                .sample_response_db(48_000, 2, 0, &editor.frequencies, &mut expected)
                .unwrap();
            assert_eq!(*editor.response, expected);
        });
        draw(cx, handle);
        dispatch_pointer_event(
            cx,
            handle,
            MouseMoveEvent {
                position: position + point(px(55.), px(-25.)),
                pressed_button: Some(MouseButton::Left),
                ..Default::default()
            },
        );
        assert!(editor.read_with(cx, |editor, _| editor.response_frame_pending));
        match transition {
            "hide" => editor.update(cx, |editor, cx| editor.deactivate(cx)),
            "replace" => {
                let mut config = editor.read_with(cx, |editor, _| editor.config.clone());
                config.preamp_db = 2.;
                reconcile_config(cx, &editor, &config, 0);
            }
            _ => editor.update(cx, |editor, cx| editor.cancel_pointer(cx)),
        }
        let computations = editor.read_with(cx, |editor, _| editor.response_computations);
        if transition == "restart" {
            dispatch_pointer_event(
                cx,
                handle,
                MouseDownEvent {
                    button: MouseButton::Left,
                    position,
                    ..Default::default()
                },
            );
            dispatch_pointer_event(
                cx,
                handle,
                MouseMoveEvent {
                    position: position + point(px(15.), px(-8.)),
                    pressed_button: Some(MouseButton::Left),
                    ..Default::default()
                },
            );
            assert!(editor.read_with(cx, |editor, _| editor.response_frame_pending));
        }
        let response = editor.read_with(cx, |editor, _| Arc::clone(&editor.response));
        cx.update_window(handle, |_, window, cx| window.simulate_next_frame(cx))
            .unwrap();
        editor.read_with(cx, |editor, _| {
            assert!(!editor.response_frame_pending);
            if transition == "restart" {
                assert_eq!(editor.response_computations, computations + 1);
                assert!(editor.drag.is_some());
            } else {
                assert_eq!(editor.response_computations, computations);
                assert!(Arc::ptr_eq(&response, &editor.response));
                assert!(editor.drag.is_none());
                assert_eq!(editor.pointer_count.get(), 0);
            }
        });
        assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
    }
}

#[gpui::test]
fn graph_release_commits_once_without_overwriting_dirty_numeric_text(cx: &mut TestAppContext) {
    use gpui::InputEvent as _;
    let (_directory, runtime, owner, editor, handle) = fixture_with_owner(cx);
    owner.update(cx, |owner, _| owner.command_active = true);
    let input = editor.read_with(cx, |editor, _| {
        editor.fields[&EqField::Band(0, BandField::GainDb)]
            .input
            .clone()
    });
    enter_number(cx, handle, &input, "-");
    let position = VisualTestContext::from_window(handle, cx)
        .debug_bounds("eq-node-7-0")
        .unwrap()
        .center();
    let end = position + point(px(40.), px(-18.));
    let release = end + point(px(0.), px(-7.));
    let mut expected_gain = 0.;
    cx.update_window(handle, |_, window, cx| {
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
            MouseMoveEvent {
                position: end,
                pressed_button: Some(MouseButton::Left),
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        assert_eq!(
            editor.read(cx).fields[&EqField::Band(0, BandField::GainDb)]
                .input
                .read(cx)
                .text(),
            "-"
        );
        assert!(owner.read(cx).commands.is_empty());
        expected_gain = editor.read(cx).config.bands[0].gain_db
            - ((release.y - position.y) / editor.read(cx).drag.as_ref().unwrap().bounds.size.height)
                as f64
                * 48.;
        window.dispatch_event(
            MouseUpEvent {
                button: MouseButton::Left,
                position: release,
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        window.dispatch_event(
            MouseUpEvent {
                button: MouseButton::Left,
                position: release,
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        let response = Arc::clone(&editor.read(cx).response);
        window.simulate_next_frame(cx);
        assert!(Arc::ptr_eq(&response, &editor.read(cx).response));
    })
    .unwrap();
    draw(cx, handle);
    assert_eq!(owner.read_with(cx, |owner, _| owner.commands.len()), 1);
    let released_center = VisualTestContext::from_window(handle, cx)
        .debug_bounds("eq-node-7-0")
        .unwrap()
        .center();
    assert!((released_center.y - release.y).abs() < px(1.));
    assert_eq!(
        editor.read_with(cx, |editor, _| editor.config.bands[0].gain_db),
        -8.
    );
    acknowledge_front(cx, &runtime, &owner, true);
    draw(cx, handle);
    assert_eq!(
        VisualTestContext::from_window(handle, cx)
            .debug_bounds("eq-node-7-0")
            .unwrap()
            .center(),
        released_center
    );
    editor.read_with(cx, |editor, cx| {
        assert!(editor.drag.is_none());
        assert!(editor.released_band.is_none());
        assert_eq!(editor.pointer_count.get(), 0);
        assert_eq!(
            editor.fields[&EqField::Band(0, BandField::GainDb)]
                .input
                .read(cx)
                .text(),
            "-"
        );
        assert!(editor.fields[&EqField::Band(0, BandField::GainDb)].dirty);
        assert_ne!(editor.config.bands[0].frequency_hz, 80.);
        assert_eq!(editor.config.bands[0].gain_db, expected_gain);
    });
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
}

#[gpui::test]
fn reset_restores_successfully_loaded_preset_after_parameter_edits(cx: &mut TestAppContext) {
    let (_directory, runtime, owner, _editor, _handle) = fixture_with_owner(cx);
    let preset = owner.read_with(cx, |owner, _| {
        owner.context.snapshot().system.config.equalizer_presets[1].clone()
    });
    let load = Command::EqualizerEdit {
        expected_revision: owner.read_with(cx, |owner, _| {
            owner.context.snapshot().revisions.configuration
        }),
        edit: EqualizerEdit::LoadPreset { name: preset.name },
    };
    owner.update(cx, |owner, _| owner.begin_equalizer_command(&load));
    assert!(futures::executor::block_on(runtime.handle.request_command(load)).is_success());
    owner.update(cx, |owner, _| owner.finish_equalizer_command(true));
    let edit = Command::EqualizerEdit {
        expected_revision: owner.read_with(cx, |owner, _| {
            owner.context.snapshot().revisions.configuration
        }),
        edit: EqualizerEdit::PreampDb(3.),
    };
    assert!(futures::executor::block_on(runtime.handle.request_command(edit)).is_success());
    owner.update(cx, |owner, cx| {
        owner.reconcile(owner.context.snapshot(), cx);
        owner.command_active = true;
        let state = owner.context.snapshot();
        assert!(state.system.config.equalizer.enabled);
        owner.reset_target_equalizer(EqTarget::Monitor, 0, state.equalizer_format(), cx);
        let command = owner.commands.pop_front().unwrap().command;
        assert!(matches!(command, Command::EqualizerEdit {
            edit: EqualizerEdit::Replace { config }, ..
        } if config == EqualizerConfig { enabled: true, ..preset.config }));
    });
}

#[gpui::test]
fn reset_waits_for_issued_command_and_clears_parameter_intents_before_late_ack(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, owner, editor, handle) = fixture_with_owner(cx);
    owner.update(cx, |parent, _| parent.command_active = true);
    let gain = editor.read_with(cx, |editor, _| {
        editor.fields[&EqField::Band(0, BandField::GainDb)]
            .input
            .clone()
    });
    let q = editor.read_with(cx, |editor, _| {
        editor.fields[&EqField::Band(0, BandField::Q)].input.clone()
    });
    enter_number(cx, handle, &gain, "1");
    press(cx, handle, "enter");
    enter_number(cx, handle, &gain, "2");
    enter_number(cx, handle, &q, "-");
    owner.update(cx, |owner, cx| {
        owner.reset_target_equalizer(EqTarget::Monitor, 0, None, cx);
        assert_eq!(
            owner.commands.len(),
            1,
            "the issued command cannot be replaced by Reset"
        );
    });
    editor.read_with(cx, |editor, _| {
        assert!(editor.fields[&EqField::Band(0, BandField::GainDb)].dirty)
    });
    let issued = owner.update(cx, |owner, _| owner.commands.pop_front().unwrap());
    assert!(
        futures::executor::block_on(runtime.handle.request_command(issued.command)).is_success()
    );
    owner.update(cx, |owner, cx| {
        owner.pending = 0;
        owner.reconcile(owner.context.snapshot(), cx);
        // Accept idle Reset before the old field ack is delivered. Already
        // issued Core work is preserved; all unsent parameter intent is retired.
        owner.reset_target_equalizer(EqTarget::Monitor, 0, None, cx);
        owner.finish_equalizer_field(issued.equalizer_field.unwrap(), true, cx);
    });
    draw(cx, handle);
    owner.read_with(cx, |owner, _| {
        assert_eq!(owner.commands.len(), 1);
        assert!(matches!(
            &owner.commands.front().unwrap().command,
            Command::EqualizerEdit { edit: EqualizerEdit::Replace { config }, .. }
                if config == &(EqualizerConfig { enabled: true, ..Default::default() })
        ));
    });
    editor.read_with(cx, |editor, _| {
        assert!(!editor.fields[&EqField::Band(0, BandField::GainDb)].dirty);
        assert!(!editor.fields[&EqField::Band(0, BandField::Q)].dirty);
    });
    acknowledge_front(cx, &runtime, &owner, true);
    editor.read_with(cx, |editor, _| {
        assert_eq!(
            editor.config,
            EqualizerConfig {
                enabled: true,
                ..Default::default()
            }
        );
        assert!(editor.fields.values().all(|field| !field.dirty));
        assert!(editor.fields.keys().all(|key| key.band_index().is_none()));
    });
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
}

#[gpui::test]
fn vertical_curve_drag_preserves_exact_frequency_and_ignored_axis_release_is_noop(
    cx: &mut TestAppContext,
) {
    use gpui::InputEvent as _;
    let (_directory, runtime, owner, editor, handle) = fixture_with_owner(cx);
    owner.update(cx, |owner, _| owner.command_active = true);
    for kind in [FilterKind::Peak, FilterKind::LowPass] {
        let mut band = editor.read_with(cx, |editor, _| editor.config.bands[0].clone());
        band.frequency_hz = 333.333_333_333;
        band.kind = kind;
        assert!(
            futures::executor::block_on(runtime.handle.request_command(Command::EqualizerEdit {
                expected_revision: runtime.handle.gui_snapshot().revisions.configuration,
                edit: EqualizerEdit::Band { index: 0, band },
            }))
            .is_success()
        );
        owner.update(cx, |owner, cx| {
            owner.reconcile(owner.context.snapshot(), cx)
        });
        draw(cx, handle);
        let position = VisualTestContext::from_window(handle, cx)
            .debug_bounds("eq-node-7-0")
            .unwrap()
            .center();
        let end = position + point(px(0.), px(-18.));
        cx.update_window(handle, |_, window, cx| {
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
                MouseMoveEvent {
                    position: end,
                    pressed_button: Some(MouseButton::Left),
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
            assert_eq!(
                editor.read(cx).drag.as_ref().unwrap().frequency,
                333.333_333_333
            );
            window.dispatch_event(
                MouseUpEvent {
                    button: MouseButton::Left,
                    position: end,
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        draw(cx, handle);
        if kind == FilterKind::Peak {
            assert_eq!(owner.read_with(cx, |owner, _| owner.commands.len()), 1);
            acknowledge_front(cx, &runtime, &owner, true);
        } else {
            assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
        }
        assert_eq!(
            runtime.handle.gui_snapshot().system.config.equalizer.bands[0].frequency_hz,
            333.333_333_333
        );
    }
}

struct EditorWindow(Entity<EqualizerEditor>);

impl Render for EditorWindow {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.0.clone())
    }
}

fn editor_fixture(
    cx: &mut TestAppContext,
) -> (
    tempfile::TempDir,
    CoreRuntime,
    Entity<AudioProcessing>,
    Entity<EqualizerEditor>,
) {
    cx.update(Input::init);
    let mut config = crate::gui::audio_processing::test_support::config();
    config.equalizer.enabled = true;
    config.equalizer.bands = [(80., -8.), (800., 0.), (8_000., 8.)]
        .into_iter()
        .enumerate()
        .map(|(index, (frequency_hz, gain_db))| EqBand {
            frequency_hz,
            gain_db,
            enabled: index != 1,
            ..Default::default()
        })
        .collect();
    let (directory, runtime, processing) =
        crate::gui::audio_processing::test_support::owner(cx, config);
    let owner = processing.downgrade();
    let editor = processing.update(cx, |parent, cx| {
        let editor = cx.new(|cx| {
            EqualizerEditor::new(
                owner,
                EqTarget::Monitor,
                PANEL,
                parent,
                &parent.state.system.config.equalizer,
                cx,
            )
        });
        parent
            .equalizer_editors
            .editors
            .insert(EqTarget::Monitor, editor.clone());
        parent.equalizer_editors.active = Some((PANEL, EqTarget::Monitor));
        editor
    });
    assert!(editor.read_with(cx, |editor, _| editor.format.is_none()));
    (directory, runtime, processing, editor)
}

fn fixture_with_owner(
    cx: &mut TestAppContext,
) -> (
    tempfile::TempDir,
    CoreRuntime,
    Entity<AudioProcessing>,
    Entity<EqualizerEditor>,
    AnyWindowHandle,
) {
    let (directory, runtime, processing, editor) = editor_fixture(cx);
    let window = cx.open_window(size(px(1200.), px(900.)), {
        let editor = editor.clone();
        move |_, _| EditorWindow(editor)
    });
    let handle = window.into();
    cx.update_window(handle, |_, window, _| window.activate_window())
        .unwrap();
    draw(cx, handle);
    (directory, runtime, processing, editor, handle)
}

fn fixture(
    cx: &mut TestAppContext,
) -> (
    tempfile::TempDir,
    CoreRuntime,
    Entity<EqualizerEditor>,
    AnyWindowHandle,
) {
    let (directory, runtime, processing, editor, handle) = fixture_with_owner(cx);
    // Existing control tests reconcile snapshots explicitly instead of
    // starting native command workers.
    drop(processing);
    assert!(editor.read_with(cx, |editor, _| editor.owner.upgrade().is_none()));
    (directory, runtime, editor, handle)
}

struct PresetWindow {
    owner: Entity<AudioProcessing>,
    scope: rivu_ui::FocusScope,
    outside_clicks: Rc<Cell<usize>>,
    panel: Rc<Cell<u64>>,
    _subscription: Subscription,
}

impl Render for PresetWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = self.owner.update(cx, |owner, cx| {
            owner.preset_view(self.panel.get(), window, cx)
        });
        self.scope
            .surface(div().id("preset-test").size_full())
            .child(
                panel
                    .id("preset-controls")
                    .debug_selector(|| "preset-controls".to_owned()),
            )
            .child(
                rivu_ui::button("preset-outside", "Outside action", cx, |this, _, _| {
                    this.outside_clicks.set(this.outside_clicks.get() + 1);
                })
                .debug_selector(|| "preset-outside".to_owned())
                .mt_32(),
            )
    }
}

fn preset_window(
    cx: &mut TestAppContext,
    owner: &Entity<AudioProcessing>,
) -> (
    AnyWindowHandle,
    rivu_ui::FocusScope,
    Rc<Cell<usize>>,
    Rc<Cell<u64>>,
) {
    let scope = cx.update(rivu_ui::FocusScope::new);
    let outside_clicks = Rc::new(Cell::new(0));
    let panel = Rc::new(Cell::new(7));
    let window = cx.open_window(size(px(800.), px(600.)), {
        let owner = owner.clone();
        let scope = scope.clone();
        let outside_clicks = outside_clicks.clone();
        let panel = panel.clone();
        move |_, cx| PresetWindow {
            _subscription: cx.observe(&owner, |_, _, cx| cx.notify()),
            owner,
            scope,
            outside_clicks,
            panel,
        }
    });
    (window.into(), scope, outside_clicks, panel)
}

#[gpui::test]
fn preset_choices_follow_names_across_candidate_reordering(cx: &mut TestAppContext) {
    let (_directory, _runtime, owner, _editor, handle) = fixture_with_owner(cx);
    cx.update_window(handle, |_, window, cx| {
        owner.update(cx, |owner, cx| {
            owner.command_active = true;
            let mut state = (*owner.state).clone();
            Arc::make_mut(&mut state.system.config).equalizer_presets = ["First", "Second"]
                .into_iter()
                .map(|name| rivu_format::config::EqualizerPreset { name: name.into(), config: Default::default() })
                .collect();
            owner.reconcile(Rc::new(state), cx);
            owner.toggle_preset(7, false, window, cx);
            owner.preset_choices.select_index(1);
            let mut state = (*owner.state).clone();
            Arc::make_mut(&mut state.system.config).equalizer_presets.reverse();
            owner.reconcile(Rc::new(state), cx);
            let selected = owner.preset_choices.selected_index().unwrap();
            assert_eq!(selected, 0);
            assert_eq!(owner.preset_choices.item(selected).unwrap().value, "Second");
            owner.choose_preset(selected, window, cx);
            assert!(owner.preset_popup.is_none());
            assert!(!owner.preset_choices.is_open());
            assert!(matches!(&owner.commands.back().unwrap().command,
                Command::EqualizerEdit { edit: EqualizerEdit::LoadPreset { name }, .. } if name == "Second"));
        });
    }).unwrap();
}

#[gpui::test]
fn preset_popup_keeps_controls_and_following_content_in_place(cx: &mut TestAppContext) {
    let (_directory, _runtime, owner, _editor) = editor_fixture(cx);
    let (handle, scope, _, _) = preset_window(cx, &owner);
    for names in [&[][..], &["First", "Second"][..]] {
        owner.update(cx, |owner, cx| {
            let mut state = (*owner.state).clone();
            Arc::make_mut(&mut state.system.config).equalizer_presets = names
                .iter()
                .map(|name| rivu_format::config::EqualizerPreset {
                    name: (*name).into(),
                    config: Default::default(),
                })
                .collect();
            owner.reconcile(Rc::new(state), cx);
        });
        draw(cx, handle);
        let bounds = |cx: &mut TestAppContext| {
            let mut visual = VisualTestContext::from_window(handle, cx);
            (
                visual.debug_bounds("preset-controls").unwrap(),
                visual.debug_bounds("preset-outside").unwrap(),
            )
        };
        let closed = bounds(cx);
        cx.update_window(handle, |_, window, cx| {
            window.activate_window();
            scope.handle().focus(window, cx);
            scope.advance(false, window, cx);
        })
        .unwrap();
        press(cx, handle, "enter");
        assert!(owner.read_with(cx, |owner, _| owner.preset_popup.is_some()));
        assert_eq!(
            bounds(cx),
            closed,
            "opening presets must not reflow content"
        );
        press(cx, handle, "escape");
        assert!(owner.read_with(cx, |owner, _| owner.preset_popup.is_none()));
        assert_eq!(
            bounds(cx),
            closed,
            "closing presets must not reflow content"
        );
    }
}

#[gpui::test]
fn preset_keyboard_management_restores_origin_and_disabled_trigger_is_inert(
    cx: &mut TestAppContext,
) {
    let (_directory, _runtime, owner, _editor) = editor_fixture(cx);
    owner.update(cx, |owner, cx| {
        owner.command_active = true;
        owner.page = Page::Equalizer;
        let mut state = (*owner.state).clone();
        Arc::make_mut(&mut state.system.config).equalizer_presets = ["First", "Second"]
            .into_iter()
            .map(|name| rivu_format::config::EqualizerPreset {
                name: name.into(),
                config: Default::default(),
            })
            .collect();
        owner.reconcile(Rc::new(state), cx);
    });
    let (handle, scope, outside_clicks, panel) = preset_window(cx, &owner);
    draw(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        window.activate_window();
        scope.handle().focus(window, cx);
        scope.advance(false, window, cx);
    })
    .unwrap();
    draw(cx, handle);
    let origin = cx
        .update_window(handle, |_, window, cx| window.focused(cx))
        .unwrap();
    press(cx, handle, "enter");
    cx.update_window(handle, |_, window, cx| {
        owner.read_with(cx, |owner, cx| {
            let popup = owner.preset_popup.as_ref().expect("keyboard opens presets");
            assert_eq!(popup.panel, 7);
            assert!(popup.scope.handle().contains_focused(window, cx));
        });
    })
    .unwrap();
    press(cx, handle, "escape");
    assert!(owner.read_with(cx, |owner, _| owner.preset_popup.is_none()));
    assert_eq!(
        cx.update_window(handle, |_, window, cx| window.focused(cx))
            .unwrap(),
        origin
    );
    press(cx, handle, "enter");
    press(cx, handle, "down");
    press(cx, handle, "enter");
    owner.read_with(cx, |owner, cx| {
        assert!(owner.preset_popup.is_none());
        assert_eq!(owner.fields[&FieldKey::PresetName].input.read(cx).text(), "Second");
        assert!(matches!(&owner.commands.back().unwrap().command,
            Command::EqualizerEdit { edit: EqualizerEdit::LoadPreset { name }, .. } if name == "Second"));
    });
    // Tab reaches Manage; its first tab stop is the native name input.
    press(cx, handle, "tab");
    press(cx, handle, "enter");
    // An unrelated playback publication must preserve the focused input.
    owner.update(cx, |owner, cx| {
        let mut state = (*owner.state).clone();
        state.playback.position += 1.;
        owner.reconcile(Rc::new(state), cx);
    });
    draw(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        owner.update(cx, |owner, cx| {
            owner.deactivate_graph_inputs(window, cx);
        });
        owner.read_with(cx, |owner, cx| {
            assert!(owner.preset_popup.as_ref().unwrap().manage);
            assert!(
                owner.fields[&FieldKey::PresetName]
                    .input
                    .read(cx)
                    .is_focused(window)
            );
        });
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        use gpui::EntityInputHandler as _;
        let input = owner.read_with(cx, |owner, _| {
            owner.fields[&FieldKey::PresetName].input.clone()
        });
        input.update(cx, |input, cx| {
            input.replace_and_mark_text_in_range(None, "预设", None, window, cx)
        });
    })
    .unwrap();
    press(cx, handle, "escape");
    assert!(owner.read_with(cx, |owner, _| owner.preset_popup.is_some()));
    press(cx, handle, "escape");
    assert!(owner.read_with(cx, |owner, _| owner.preset_popup.is_none()));
    // A different named layout hosts the same processing business owner.
    panel.set(8);
    owner.update(cx, |owner, cx| {
        owner.invalidate_geometry(cx);
        cx.notify();
    });
    draw(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        scope.handle().focus(window, cx);
        scope.advance(false, window, cx);
    })
    .unwrap();
    draw(cx, handle);
    press(cx, handle, "enter");
    assert_eq!(
        owner.read_with(cx, |owner, _| owner.preset_popup.as_ref().unwrap().panel),
        8
    );
    owner.update(cx, |owner, cx| {
        owner.sync_panels(
            &crate::gui::workspace::WorkspacePanels::default(),
            false,
            cx,
        );
        cx.notify();
    });
    draw(cx, handle);
    assert!(owner.read_with(cx, |owner, _| owner.preset_popup.is_none()));
    cx.update_window(handle, |_, window, cx| {
        scope.handle().focus(window, cx);
        scope.advance(false, window, cx);
    })
    .unwrap();
    draw(cx, handle);
    press(cx, handle, "enter");
    click(cx, handle, "preset-outside");
    assert!(owner.read_with(cx, |owner, _| owner.preset_popup.is_none()));
    assert_eq!(
        outside_clicks.get(),
        0,
        "dismissal must not activate the underlying action"
    );
    click(cx, handle, "preset-outside");
    assert_eq!(
        outside_clicks.get(),
        1,
        "the next ordinary click remains live"
    );
    owner.update(cx, |owner, cx| {
        let mut state = (*owner.state).clone();
        Arc::make_mut(&mut state.system.config).equalizer.enabled = false;
        owner.reconcile(Rc::new(state), cx);
    });
    draw(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        scope.handle().focus(window, cx);
        scope.advance(false, window, cx);
    })
    .unwrap();
    draw(cx, handle);
    press(cx, handle, "enter");
    assert_eq!(
        outside_clicks.get(),
        2,
        "Tab skips every disabled preset control"
    );
    cx.update_window(handle, |_, window, cx| {
        origin.as_ref().unwrap().focus(window, cx);
    })
    .unwrap();
    draw(cx, handle);
    press(cx, handle, "enter");
    assert!(owner.read_with(cx, |owner, _| owner.preset_popup.is_none()));
}

#[gpui::test]
fn gain_ime_commit_and_blur_leave_a_draft_until_enter(cx: &mut TestAppContext) {
    let (_directory, runtime, owner, editor, handle) = fixture_with_owner(cx);
    owner.update(cx, |owner, _| owner.command_active = true);
    for (key, text, unmark) in [
        (EqField::PreampDb, "6", true),
        (EqField::OutputGainDb, "-3", false),
    ] {
        let input = editor.read_with(cx, |editor, _| editor.fields[&key].input.clone());
        cx.update_window(handle, |_, window, cx| {
            input.update(cx, |input, cx| {
                input.focus_and_select_all(window, cx);
                let end = input.text().encode_utf16().count();
                input.replace_and_mark_text_in_range(Some(0..end), text, None, window, cx);
            });
        })
        .unwrap();
        draw(cx, handle);
        assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
        cx.update_window(handle, |_, window, cx| {
            input.update(cx, |input, cx| {
                if unmark {
                    input.unmark_text(window, cx);
                } else {
                    input.replace_text_in_range(None, text, window, cx);
                }
            });
        })
        .unwrap();
        click(cx, handle, "eq-node-7-0");
        assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
        cx.update_window(handle, |_, window, cx| {
            input.update(cx, |input, cx| input.focus_and_select_all(window, cx));
        })
        .unwrap();
        press(cx, handle, "enter");
        assert_eq!(owner.read_with(cx, |owner, _| owner.commands.len()), 1);
        acknowledge_front(cx, &runtime, &owner, true);
        editor.read_with(cx, |editor, cx| {
            assert!(!editor.fields[&key].dirty);
            assert_eq!(input.read(cx).text(), text);
            let value = if key == EqField::PreampDb {
                editor.config.preamp_db
            } else {
                editor.config.output_gain_db
            };
            assert_eq!(value, text.parse::<f64>().unwrap());
        });
    }
}

fn press(cx: &mut TestAppContext, handle: AnyWindowHandle, key: &str) {
    use gpui::InputEvent as _;
    let keystroke = gpui::Keystroke::parse(key).unwrap();
    cx.update_window(handle, |_, window, cx| {
        // GPUI commits native keyboard Click on key-up with matching focus.
        // simulate_keystrokes dispatches only key-down, never that activation.
        window.dispatch_event(
            KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            }
            .to_platform_input(),
            cx,
        );
        window.dispatch_event(gpui::KeyUpEvent { keystroke }.to_platform_input(), cx);
    })
    .unwrap();
    draw(cx, handle);
    // Opening a FocusScope advances from its sentinel after the new surface
    // is painted; TestAppContext has no platform frame loop to deliver it.
    let callbacks = cx
        .update_window(handle, |_, window, cx| window.simulate_next_frame(cx))
        .unwrap();
    if callbacks > 0 {
        draw(cx, handle);
    }
}

#[gpui::test]
fn delete_removes_only_the_focused_curve_node(cx: &mut TestAppContext) {
    let (_directory, _runtime, owner, editor, handle) = fixture_with_owner(cx);
    owner.update(cx, |owner, _| owner.command_active = true);
    click(cx, handle, "eq-node-7-2");
    press(cx, handle, "delete");
    owner.read_with(cx, |owner, _| {
        assert_eq!(owner.commands.len(), 1);
        assert!(matches!(
            &owner.commands.front().unwrap().command,
            Command::EqualizerEdit {
                expected_revision: _,
                edit: EqualizerEdit::RemoveBand { index: 2 }
            }
        ));
    });

    // Focusing an input must keep Delete within its native editing path,
    // even though the curve node remains selected.
    let input = editor.read_with(cx, |editor, _| {
        editor.fields[&EqField::Band(2, BandField::FrequencyHz)]
            .input
            .clone()
    });
    cx.update_window(handle, |_, window, cx| {
        input.update(cx, |input, cx| input.focus_and_select_all(window, cx));
    })
    .unwrap();
    draw(cx, handle);
    press(cx, handle, "delete");
    assert_eq!(owner.read_with(cx, |owner, _| owner.commands.len()), 1);

    for (enabled, blocked) in [(false, false), (true, true)] {
        editor.update(cx, |editor, cx| {
            editor.config.enabled = enabled;
            editor.blocked = blocked;
            cx.notify();
        });
        draw(cx, handle);
        cx.update_window(handle, |_, window, cx| {
            let focus = editor.read_with(cx, |editor, _| {
                editor.band_focus[2].as_ref().unwrap().handle.clone()
            });
            focus.focus(window, cx);
        })
        .unwrap();
        draw(cx, handle);
        press(cx, handle, "delete");
        assert_eq!(owner.read_with(cx, |owner, _| owner.commands.len()), 1);
    }
}

#[gpui::test]
fn viewing_another_channel_changes_the_curve_without_changing_eq(cx: &mut TestAppContext) {
    let (_directory, _runtime, editor, handle) = fixture(cx);
    let original = editor.update(cx, |editor, cx| {
        editor.format = Some(test_format(48_000, 2));
        for band in &mut editor.config.bands {
            band.channels = ChannelTarget::Selected(vec![1]);
        }
        editor.update_response(cx);
        assert!(editor.response.iter().all(|db| db.abs() < 1e-10));
        editor.config.clone()
    });
    draw(cx, handle);
    click(cx, handle, "eq-response-channel-7");
    press(cx, handle, "down");
    press(cx, handle, "enter");
    editor.read_with(cx, |editor, _| {
        assert_eq!(editor.response_channel, 1);
        assert!(editor.response.iter().any(|db| db.abs() > 1.));
        assert_eq!(editor.config, original);
    });
    editor.update(cx, |editor, cx| {
        editor.format = Some(test_format(48_000, 1));
        editor.update_response(cx);
    });
    draw(cx, handle);
    assert!(
        VisualTestContext::from_window(handle, cx)
            .debug_bounds("eq-response-channel-7")
            .is_none()
    );
    editor.read_with(cx, |editor, _| assert_eq!(editor.response_channel, 0));
}

fn assert_selected(
    cx: &mut TestAppContext,
    editor: &Entity<EqualizerEditor>,
    handle: AnyWindowHandle,
    index: usize,
) {
    assert!(
        VisualTestContext::from_window(handle, cx)
            .debug_bounds("eq-band-properties-7")
            .is_some(),
        "the selected band's property header is painted"
    );
    editor.read_with(cx, |editor, _| {
        assert_eq!(editor.band, index);
        for name in [
            BandField::FrequencyHz,
            BandField::GainDb,
            BandField::Q,
            BandField::Channels,
        ] {
            assert!(editor.fields.contains_key(&EqField::Band(index, name)));
        }
        assert!(editor.fields.iter().all(|(key, field)| {
            key.band_index().is_none_or(|band| band == index) || field.dirty
        }));
    });
}

fn reconcile_config(
    cx: &mut TestAppContext,
    editor: &Entity<EqualizerEditor>,
    config: &EqualizerConfig,
    pending: usize,
) {
    editor.update(cx, |editor, cx| {
        let mut state = Rc::clone(&editor.state);
        Arc::make_mut(&mut Rc::make_mut(&mut state).system.config)
            .equalizer
            .clone_from(config);
        editor.reconcile(
            state,
            config,
            EqAvailability {
                blocked: false,
                pending,
                format: editor.format,
                collecting_revision: None,
            },
            editor.geometry_epoch,
            cx,
        );
    });
}

#[gpui::test]
fn disabling_equalizer_preserves_drafts_and_locks_native_inputs_and_field_actions(
    cx: &mut TestAppContext,
) {
    use gpui::EntityInputHandler as _;

    let (_directory, _runtime, editor, handle) = fixture(cx);
    let inputs = editor.read_with(cx, |editor, _| {
        [
            &EqField::PreampDb,
            &EqField::OutputGainDb,
            &EqField::Band(0, BandField::FrequencyHz),
            &EqField::Band(0, BandField::GainDb),
            &EqField::Band(0, BandField::Q),
            &EqField::Band(0, BandField::Channels),
        ]
        .map(|key| (key, editor.fields[key].input.clone()))
    });
    cx.update_window(handle, |_, window, cx| {
        for (key, input) in &inputs {
            input.update(cx, |input, cx| {
                input.focus_and_select_all(window, cx);
                input.replace_text_in_range(
                    None,
                    if *key == &EqField::Band(0, BandField::FrequencyHz) {
                        "invalid"
                    } else {
                        "4.75"
                    },
                    window,
                    cx,
                );
            });
        }
    })
    .unwrap();
    draw(cx, handle);
    let drafts = editor.read_with(cx, |editor, cx| {
        inputs.each_ref().map(|(key, input)| {
            assert!(editor.fields[*key].dirty);
            (
                input.read(cx).text().to_owned(),
                editor.fields[*key].generation,
            )
        })
    });
    let mut config = editor.read_with(cx, |editor, _| editor.config.clone());
    config.enabled = false;
    reconcile_config(cx, &editor, &config, 0);
    draw(cx, handle);
    click(cx, handle, "eq-node-7-2");
    assert_selected(cx, &editor, handle, 2);
    click(cx, handle, "eq-node-7-0");
    assert_selected(cx, &editor, handle, 0);
    // Reconcile the authoritative snapshot rather than imitating the power
    // command: this fixture deliberately has no live command owner.
    cx.update_window(handle, |_, window, cx| {
        for (_, input) in &inputs {
            input.update(cx, |input, cx| {
                input.focus_and_select_all(window, cx);
                input.replace_text_in_range(None, "999", window, cx);
            });
        }
    })
    .unwrap();
    editor.update(cx, |editor, cx| {
        assert!(editor.config_locked());
        assert!(editor.error.is_none());
        editor.submit_field(&EqField::Band(0, BandField::FrequencyHz), cx);
        editor.step_field(&EqField::Band(0, BandField::GainDb), 0.5, cx);
        assert!(
            editor.error.is_none(),
            "locked fields must not even validate drafts"
        );
    });
    draw(cx, handle);
    editor.read_with(cx, |editor, cx| {
        assert_eq!(editor.config, config);
        for ((key, input), (text, generation)) in inputs.iter().zip(&drafts) {
            let field = &editor.fields[*key];
            assert_eq!(&field.input, input);
            assert!(field.dirty);
            assert_eq!(field.input.read(cx).text(), text);
            assert_eq!(field.generation, *generation);
        }
    });
    config.enabled = true;
    reconcile_config(cx, &editor, &config, 0);
    draw(cx, handle);
    editor.update(cx, |editor, cx| {
        assert!(!editor.config_locked());
        editor.submit_field(&EqField::Band(0, BandField::FrequencyHz), cx);
        assert!(
            editor.error.is_some(),
            "reenabled fields validate preserved drafts"
        );
        editor.step_field(&EqField::Band(0, BandField::GainDb), 0.5, cx);
        assert_eq!(
            editor.fields[&EqField::Band(0, BandField::GainDb)]
                .input
                .read(cx)
                .text(),
            "5.25"
        );
    });
    cx.update_window(handle, |_, window, cx| {
        let input = &inputs[0].1;
        input.update(cx, |input, cx| {
            input.focus_and_select_all(window, cx);
            input.replace_text_in_range(None, "6.25", window, cx);
        });
    })
    .unwrap();
    assert_eq!(
        inputs[0]
            .1
            .read_with(cx, |input, _| input.text().to_owned()),
        "6.25"
    );
}

#[gpui::test]
fn disabled_equalizer_allows_graph_selection_but_cannot_start_or_move_drag(
    cx: &mut TestAppContext,
) {
    use gpui::InputEvent as _;

    let (_directory, _runtime, editor, handle) = fixture(cx);
    let mut config = editor.read_with(cx, |editor, _| editor.config.clone());
    for enabled in [false, true] {
        config.enabled = enabled;
        reconcile_config(cx, &editor, &config, 0);
        draw(cx, handle);
        click(cx, handle, "eq-node-7-2");
        assert_selected(cx, &editor, handle, 2);
        let position = VisualTestContext::from_window(handle, cx)
            .debug_bounds("eq-node-7-2")
            .unwrap()
            .center();
        cx.update_window(handle, |_, window, cx| {
            window.dispatch_event(
                MouseDownEvent {
                    button: MouseButton::Left,
                    position,
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
            editor.read_with(cx, |editor, _| {
                assert_eq!(editor.drag.is_some(), enabled);
            });
            if !enabled {
                window.dispatch_event(
                    MouseMoveEvent {
                        position: position + point(px(24.), px(-12.)),
                        pressed_button: Some(MouseButton::Left),
                        ..Default::default()
                    }
                    .to_platform_input(),
                    cx,
                );
                editor.read_with(cx, |editor, _| {
                    assert_eq!(editor.config, config);
                    assert!(editor.drag.is_none());
                });
            } else {
                // Motion validates a live owner; this fixture only proves
                // that reenabling restores the real pointer-down entry.
                editor.update(cx, |editor, cx| editor.cancel_pointer(cx));
            }
            window.dispatch_event(
                MouseUpEvent {
                    button: MouseButton::Left,
                    position: position + point(px(24.), px(-12.)),
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        draw(cx, handle);
        assert!(editor.read_with(cx, |editor, _| editor.drag.is_none()));
    }
}

#[gpui::test]
fn graph_click_selects_properties_and_preserves_other_band_draft_keys(cx: &mut TestAppContext) {
    let (_directory, _runtime, editor, handle) = fixture(cx);
    click(cx, handle, "eq-node-7-2");
    assert_selected(cx, &editor, handle, 2);
    let input = editor.read_with(cx, |editor, _| {
        editor.fields[&EqField::Band(2, BandField::GainDb)]
            .input
            .clone()
    });
    cx.update_window(handle, |_, window, cx| {
        input.update(cx, |input, cx| input.focus_and_select_all(window, cx));
    })
    .unwrap();
    draw(cx, handle);
    cx.simulate_keystrokes(handle, "4 . 7 5");
    draw(cx, handle);
    editor.read_with(cx, |editor, cx| {
        let field = &editor.fields[&EqField::Band(2, BandField::GainDb)];
        assert!(field.dirty);
        assert_eq!(field.input.read(cx).text(), "4.75");
    });
    click(cx, handle, "eq-node-7-0");
    assert_selected(cx, &editor, handle, 0);
    editor.read_with(cx, |editor, cx| {
        let draft = &editor.fields[&EqField::Band(2, BandField::GainDb)];
        assert_eq!(draft.input, input);
        assert!(draft.dirty);
        assert_eq!(draft.input.read(cx).text(), "4.75");
        assert_eq!(editor.config.bands[2].gain_db, 8.);
        assert!(editor.drag.is_none());
    });
    click(cx, handle, "eq-node-7-2");
    assert_selected(cx, &editor, handle, 2);
    assert_eq!(
        editor.read_with(cx, |editor, _| editor.fields
            [&EqField::Band(2, BandField::GainDb)]
            .input
            .clone()),
        input
    );
}

#[gpui::test]
fn disabled_band_can_be_selected_and_enable_changes_preserve_native_identity(
    cx: &mut TestAppContext,
) {
    let (_directory, _runtime, editor, handle) = fixture(cx);
    click(cx, handle, "eq-node-7-1");
    assert_selected(cx, &editor, handle, 1);
    let (focus, input, mut config) = editor.read_with(cx, |editor, _| {
        assert!(!editor.config.bands[1].enabled);
        (
            editor.band_focus[1].as_ref().unwrap().handle.clone(),
            editor.fields[&EqField::Band(1, BandField::FrequencyHz)]
                .input
                .clone(),
            editor.config.clone(),
        )
    });
    for enabled in [true, false] {
        config.bands[1].enabled = enabled;
        reconcile_config(cx, &editor, &config, 0);
        draw(cx, handle);
        assert_selected(cx, &editor, handle, 1);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.band_focus[1].as_ref().unwrap().handle, focus);
            assert_eq!(
                editor.fields[&EqField::Band(1, BandField::FrequencyHz)].input,
                input
            );
        });
        cx.update_window(handle, |_, window, _| assert!(focus.is_focused(window)))
            .unwrap();
    }
}

#[gpui::test]
fn native_graph_focus_changes_selected_properties_without_pointer_input(cx: &mut TestAppContext) {
    let (_directory, _runtime, editor, handle) = fixture(cx);
    for index in [2, 0, 1] {
        let focus = editor.read_with(cx, |editor, _| {
            editor.band_focus[index].as_ref().unwrap().handle.clone()
        });
        cx.update_window(handle, |_, window, cx| focus.focus(window, cx))
            .unwrap();
        draw(cx, handle);
        assert_selected(cx, &editor, handle, index);
        assert!(editor.read_with(cx, |editor, _| editor.drag.is_none()));
    }
}

fn enter_band_count(
    cx: &mut TestAppContext,
    editor: &Entity<EqualizerEditor>,
    handle: AnyWindowHandle,
    text: &str,
) {
    use gpui::EntityInputHandler as _;
    let input = editor.read_with(cx, |editor, _| {
        editor.fields[&EqField::BandCount].input.clone()
    });
    cx.update_window(handle, |_, window, cx| {
        input.update(cx, |input, cx| {
            input.focus_and_select_all(window, cx);
            input.replace_text_in_range(None, text, window, cx);
        });
    })
    .unwrap();
    draw(cx, handle);
    press(cx, handle, "enter");
}

#[gpui::test]
fn total_count_intent_selects_first_new_band_when_reconciled(cx: &mut TestAppContext) {
    let (_directory, _runtime, editor, handle) = fixture(cx);
    enter_band_count(cx, &editor, handle, "5");
    let mut config = editor.read_with(cx, |editor, _| {
        assert_eq!(editor.pending_added_band, Some((3, 2)));
        editor.config.clone()
    });
    reconcile_config(cx, &editor, &config, 1);
    draw(cx, handle);
    assert_selected(cx, &editor, handle, 0);
    EqualizerEdit::ResizeBands { count: 5 }
        .apply_config(&mut config, None)
        .unwrap();
    reconcile_config(cx, &editor, &config, 0);
    draw(cx, handle);
    assert_selected(cx, &editor, handle, 3);
    assert!(editor.read_with(cx, |editor, _| editor.pending_added_band.is_none()));
}

#[gpui::test]
fn append_selection_rejects_wrong_count_changed_prefix_and_completed_failure(
    cx: &mut TestAppContext,
) {
    for mismatch in 0..3 {
        let (_directory, _runtime, editor, handle) = fixture(cx);
        enter_band_count(cx, &editor, handle, "4");
        let mut config = editor.read_with(cx, |editor, _| editor.config.clone());
        if mismatch == 2 {
            // A failed/no-op completion must not select a later external append.
            reconcile_config(cx, &editor, &config, 0);
        }
        EqualizerEdit::AddBands {
            count: if mismatch == 0 { 2 } else { 1 },
        }
        .apply_config(&mut config, None)
        .unwrap();
        if mismatch == 1 {
            config.bands[0].gain_db += 1.;
        }
        reconcile_config(cx, &editor, &config, 0);
        draw(cx, handle);
        assert_selected(cx, &editor, handle, 0);
        assert!(editor.read_with(cx, |editor, _| editor.pending_added_band.is_none()));
    }
}

#[gpui::test]
fn total_count_submits_atomically_only_on_enter_and_respects_guards(cx: &mut TestAppContext) {
    let (_directory, _runtime, owner, editor, handle) = fixture_with_owner(cx);
    owner.update(cx, |owner, _| owner.command_active = true);
    for text in ["-1", "33", "1.5", "invalid"] {
        enter_band_count(cx, &editor, handle, text);
        assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
    }
    let input = editor.read_with(cx, |editor, _| {
        editor.fields[&EqField::BandCount].input.clone()
    });
    cx.update_window(handle, |_, window, cx| {
        use gpui::EntityInputHandler as _;
        input.update(cx, |input, cx| {
            input.focus_and_select_all(window, cx);
            input.replace_text_in_range(None, "1", window, cx);
        });
    })
    .unwrap();
    draw(cx, handle);
    assert!(owner.read_with(cx, |owner, _| owner.commands.is_empty()));
    press(cx, handle, "enter");
    owner.read_with(cx, |owner, _| {
        assert_eq!(owner.commands.len(), 1);
        assert!(matches!(
            &owner.commands.front().unwrap().command,
            Command::EqualizerEdit {
                expected_revision: _,
                edit: EqualizerEdit::ResizeBands { count: 1 }
            }
        ));
    });
    for (enabled, blocked, pending) in [(false, false, 0), (true, true, 0), (true, false, 1)] {
        editor.update(cx, |editor, cx| {
            editor.config.enabled = enabled;
            editor.blocked = blocked;
            editor.pending = pending;
            cx.notify();
        });
        enter_band_count(cx, &editor, handle, "0");
        assert_eq!(owner.read_with(cx, |owner, _| owner.commands.len()), 1);
    }
}

#[gpui::test]
fn reducing_total_count_preserves_prefix_drafts_and_clamps_selection(cx: &mut TestAppContext) {
    let (_directory, _runtime, editor, handle) = fixture(cx);
    let input = editor.read_with(cx, |editor, _| {
        editor.fields[&EqField::Band(0, BandField::FrequencyHz)]
            .input
            .clone()
    });
    cx.update_window(handle, |_, window, cx| {
        use gpui::EntityInputHandler as _;
        input.update(cx, |input, cx| {
            input.focus_and_select_all(window, cx);
            input.replace_text_in_range(None, "123", window, cx);
        });
    })
    .unwrap();
    draw(cx, handle);
    click(cx, handle, "eq-node-7-2");
    enter_band_count(cx, &editor, handle, "1");
    let mut config = editor.read_with(cx, |editor, _| editor.config.clone());
    EqualizerEdit::ResizeBands { count: 1 }
        .apply_config(&mut config, None)
        .unwrap();
    reconcile_config(cx, &editor, &config, 0);
    draw(cx, handle);
    assert_selected(cx, &editor, handle, 0);
    editor.read_with(cx, |editor, cx| {
        assert_eq!(
            editor.fields[&EqField::Band(0, BandField::FrequencyHz)].input,
            input
        );
        assert_eq!(input.read(cx).text(), "123");
        assert!(editor.fields[&EqField::Band(0, BandField::FrequencyHz)].dirty);
        assert!(
            !editor
                .fields
                .contains_key(&EqField::Band(2, BandField::FrequencyHz))
        );
    });
}

#[test]
fn batch_drafts_apply_band_parameters_before_resizing_regardless_of_field_order() {
    let base = EqualizerConfig {
        enabled: true,
        preamp_db: 5.,
        output_gain_db: -3.,
        bands: vec![EqBand::default(), EqBand::default()],
    };
    let edits = [
        EqualizerEdit::ResizeBands { count: 1 },
        EqualizerEdit::BandField {
            index: 1,
            field: EqBandEdit::Channels(ChannelTarget::Selected(vec![1])),
        },
        EqualizerEdit::BandField {
            index: 0,
            field: EqBandEdit::GainDb(3.25),
        },
        EqualizerEdit::PreampDb(-2.),
    ];
    for edits in [edits.to_vec(), edits.into_iter().rev().collect()] {
        let mut config = base.clone();
        apply_equalizer_draft_edits(&mut config, edits, Some(48_000)).unwrap();
        assert_eq!(config.bands.len(), 1);
        assert_eq!(config.bands[0].gain_db, 3.25);
        assert_eq!(config.bands[0].channels, base.bands[0].channels);
        assert_eq!(config.preamp_db, -2.);
        assert_eq!(config.output_gain_db, -3.);
    }
}

#[test]
fn accepted_edit_rebases_new_inflight_drafts_but_not_external_or_skipped_revisions() {
    // No submitted EQ snapshots are needed: text first entered while a
    // typed implementation edit was in flight still belongs to its node.
    let mut origin = Some(7);
    rebase_draft_origin(&mut origin, 7, 8, 8);
    assert_eq!(origin, Some(8));
    // Repeating the completion cannot rebase a later generation again.
    rebase_draft_origin(&mut origin, 7, 8, 8);
    assert_eq!(origin, Some(8));
    let mut externally_stale = Some(6);
    rebase_draft_origin(&mut externally_stale, 7, 8, 8);
    assert_eq!(externally_stale, Some(6));
    let mut skipped = Some(7);
    rebase_draft_origin(&mut skipped, 7, 9, 9);
    assert_eq!(skipped, Some(7));
    rebase_draft_origin(&mut skipped, 7, 8, 9);
    assert_eq!(skipped, Some(7));
    let mut clean = None;
    rebase_draft_origin(&mut clean, 7, 8, 8);
    assert_eq!(clean, None);
}
