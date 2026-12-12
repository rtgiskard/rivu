use super::*;
use crate::test_support::CoreRuntime;
use rivu_format::config::Config;

fn test_config() -> Config {
    Config {
        volume: 0.0,
        ffmpeg_enabled: false,
        mpris_enabled: false,
        ..Config::default()
    }
}

fn fixture(config: &Config) -> (tempfile::TempDir, CoreRuntime) {
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("config.toml");
    config.save_fixture(&config_path).unwrap();
    let runtime = CoreRuntime::start(directory.path(), &config_path).unwrap();
    (directory, runtime)
}

fn new_owner(runtime: &CoreRuntime, cx: &mut gpui::App) -> Entity<VisualizerRuntime> {
    let waveform = cx.new(|_| visualization::Waveform::new(Arc::clone(&runtime.handle.waveform)));
    cx.new(|cx| {
        VisualizerRuntime::new(
            runtime.handle.clone(),
            Arc::new(Localizer::new("en")),
            waveform,
            cx.new(|_| crate::gui::animation_frames::AnimationFrames::default()),
            cx,
        )
    })
}

#[test]
fn transport_gap_invalidation_restages_and_stops_the_display_clock() {
    crate::transport::visual::tests::with_gap_invalidation(|client, previous, invalidation| {
        let mut staging = previous.clone();
        let mut sequence = previous.sequence;
        let mut clock = AnimationClock::default();
        clock.accept(previous, Instant::now());
        assert!(client.consume_current_analysis(|frame| {
            assert_eq!(frame.sequence, invalidation.sequence);
            stage_analysis_frame(&mut staging, &mut sequence, false, frame)
        }));
        assert!(staging.settings.is_none());
        assert!(staging.generation > previous.generation);
        clock.accept(&staging, Instant::now());
        assert!(clock.source.is_none());
        assert_eq!(clock.advance(Instant::now()), Duration::ZERO);
    });
}

fn demand(layout: &layout::Layout) -> crate::gui::workspace::WorkspacePanels {
    let mut panels = crate::gui::workspace::WorkspacePanels::default();
    panels.reconcile(layout);
    panels
}

/// Visible playing inputs for an unchanged source; each test overrides
/// only the fields that drive its transition.
fn inputs<'a>(
    config: &Arc<ConfigSettings>,
    panels: &'a crate::gui::workspace::WorkspacePanels,
) -> VisualizerInputs<'a> {
    VisualizerInputs {
        stopped_source_generation: None,
        config: Arc::clone(config),
        panels,
        status: PlaybackStatus::Playing,
        source_generation: 0,
        seek_revision: 0,
        visible: true,
        shutting_down: false,
        current_track_id: None,
        waveform_track: None,
        position: 0.0,
        duration: None,
    }
}

/// A clock that accepted one playing frame at `start`, 1 s into the track.
fn playing_clock(start: Instant) -> (AnalysisFrame, AnimationClock) {
    let frame = AnalysisFrame {
        generation: 1,
        sample_rate: 48_000,
        sample_time: Duration::from_secs(1),
        settings: Some((&Config::default()).into()),
        ..Default::default()
    };
    let mut clock = AnimationClock::default();
    clock.accept(&frame, start);
    (frame, clock)
}

#[test]
fn display_clock_moves_between_analysis_frames_and_stops_at_accepted_audio() {
    let start = Instant::now();
    let (mut frame, mut clock) = playing_clock(start);
    assert_eq!(
        clock.advance(start + Duration::from_millis(190)),
        frame.sample_time
    );
    frame.sample_time += Duration::from_millis(200);
    clock.accept(&frame, start + Duration::from_millis(200));
    for millis in (200..=390).step_by(10) {
        assert_eq!(
            clock.advance(start + Duration::from_millis(millis)),
            Duration::from_millis(1000 + millis - 190)
        );
    }
    assert_eq!(
        clock.advance(start + Duration::from_secs(5)),
        frame.sample_time
    );
    clock.accept(&frame, start + Duration::from_secs(5));
    assert_eq!(
        clock.advance(start + Duration::from_secs(6)),
        frame.sample_time
    );
}

#[test]
fn display_clock_suspension_and_discontinuities_do_not_replay_elapsed_time() {
    let start = Instant::now();
    let (mut frame, mut clock) = playing_clock(start);
    frame.sample_time += Duration::from_millis(200);
    clock.accept(&frame, start);
    assert_eq!(
        clock.advance(start + Duration::from_millis(10)),
        Duration::from_millis(1010)
    );
    clock.suspend();
    assert_eq!(
        clock.advance(start + Duration::from_secs(5)),
        Duration::from_millis(1010)
    );
    for change in 0..3 {
        match change {
            0 => frame.generation += 1,
            1 => frame.sample_rate = 44_100,
            _ => frame.sample_time = Duration::from_millis(100),
        }
        clock.accept(&frame, start + Duration::from_secs(6));
        assert_eq!(
            clock.advance(start + Duration::from_secs(6)),
            frame.sample_time
        );
    }
    frame.settings = None;
    clock.accept(&frame, start + Duration::from_secs(7));
    assert_eq!(
        clock.advance(start + Duration::from_secs(8)),
        Duration::ZERO
    );
}

#[test]
fn display_clock_large_publication_interval_does_not_imply_discontinuity() {
    let start = Instant::now();
    let (mut frame, mut clock) = playing_clock(start);
    frame.sample_time = Duration::from_secs(3);
    clock.accept(&frame, start + Duration::from_millis(10));
    assert_eq!(
        clock.advance(start + Duration::from_millis(10)),
        Duration::from_millis(1010)
    );
    clock.suspend();
    clock.accept(&frame, start + Duration::from_secs(10));
    assert_eq!(
        clock.advance(start + Duration::from_secs(10)),
        frame.sample_time
    );
}

#[test]
fn same_sequence_invalidation_retires_staged_visualizer_data() {
    let mut frame = AnalysisFrame {
        sequence: 7,
        generation: 1,
        settings: Some((&Config::default()).into()),
        ..Default::default()
    };
    frame.visualizer.demand.band_energy = true;
    frame.visualizer.band_rms = [0.5; 3];
    let mut staging = AnalysisFrame::default();
    let mut sequence = 0;
    assert!(stage_analysis_frame(
        &mut staging,
        &mut sequence,
        false,
        &frame
    ));

    // Continuity loss invalidates the worker frame before another FFT is ready.
    frame.generation += 1;
    frame.settings = None;
    frame.visualizer = Default::default();
    assert!(stage_analysis_frame(
        &mut staging,
        &mut sequence,
        true,
        &frame
    ));
    assert!(staging.settings.is_none());
    assert_eq!(staging.visualizer.band_rms, [0.0; 3]);
    assert!(!stage_analysis_frame(
        &mut staging,
        &mut sequence,
        true,
        &frame
    ));
}

#[test]
fn same_sequence_restore_refreshes_payload_pruned_by_inactive_demand() {
    let mut frame = AnalysisFrame {
        sequence: 7,
        generation: 1,
        settings: Some((&Config::default()).into()),
        spectrum_requested: true,
        ..Default::default()
    };
    frame.frequencies_hz = vec![440.0];
    frame.spectrum_db = vec![-12.0];
    frame.visualizer.demand.band_energy = true;
    frame.visualizer.band_rms = [0.25, 0.5, 0.75];
    let mut staging = frame.clone();
    let mut sequence = frame.sequence;
    retain_analysis_staging(
        &mut staging,
        DisplayDemand {
            enabled: true,
            ..Default::default()
        },
    );
    assert_eq!(staging.visualizer.band_rms, [0.0; 3]);
    assert_eq!(staging.frequencies_hz.capacity(), 0);
    assert_eq!(staging.spectrum_db.capacity(), 0);
    assert!(!stage_analysis_frame(
        &mut staging,
        &mut sequence,
        false,
        &frame,
    ));
    assert!(stage_analysis_frame(
        &mut staging,
        &mut sequence,
        true,
        &frame,
    ));
    assert_eq!(sequence, frame.sequence);
    assert_eq!(staging.visualizer.band_rms, frame.visualizer.band_rms);
    assert_eq!(staging.frequencies_hz, frame.frequencies_hz);
    assert_eq!(staging.spectrum_db, frame.spectrum_db);
    assert_eq!(staging.visualizer.demand, frame.visualizer.demand);
}

#[gpui::test]
fn optional_tab_switch_keeps_other_consumers_running(cx: &mut gpui::TestAppContext) {
    let (_directory, runtime) = fixture(&test_config());
    let config = runtime.handle.config_snapshot();
    let owner = cx.update(|cx| new_owner(&runtime, cx));
    let panel = |id, kind: &str, style: Option<AudioVisualizerStyle>| layout::Panel {
        id,
        kind: kind.to_owned(),
        show_tab_bar: true,
        audio_visualizer: style.map(|style| AudioVisualizerOptions {
            style,
            reference_lines: false,
            labels: false,
            oscilloscope_overlay_channels: false,
        }),
        artwork: None,
    };
    let mut layout = layout::Layout {
        root: Some(layout::Node::Split {
            id: 10,
            axis: layout::Axis::Horizontal,
            boundaries: vec![0.25, 0.5, 0.75],
            children: vec![
                layout::Node::Tabs {
                    id: 1,
                    panels: vec![panel(
                        2,
                        "audio_visualizer",
                        Some(AudioVisualizerStyle::FractalFlow),
                    )],
                    active: 2,
                },
                layout::Node::Tabs {
                    id: 3,
                    panels: vec![panel(
                        4,
                        "audio_visualizer",
                        Some(AudioVisualizerStyle::Spectrum),
                    )],
                    active: 4,
                },
                layout::Node::Tabs {
                    id: 5,
                    panels: vec![panel(
                        6,
                        "audio_visualizer",
                        Some(AudioVisualizerStyle::Spectrogram),
                    )],
                    active: 6,
                },
                layout::Node::Tabs {
                    id: 7,
                    panels: vec![
                        panel(8, "audio_visualizer", Some(AudioVisualizerStyle::Bars)),
                        panel(
                            9,
                            "audio_visualizer",
                            Some(AudioVisualizerStyle::Oscilloscope),
                        ),
                    ],
                    active: 8,
                },
            ],
        }),
        next_id: 11,
        locked: false,
    };
    let mut panels = demand(&layout);
    owner.update(cx, |owner, cx| {
        owner.sync(inputs(&config, &panels), cx);
        let now = Instant::now();
        owner.staging = AnalysisFrame {
            sequence: 7,
            generation: 1,
            sample_rate: 48_000,
            sample_time: Duration::from_secs(1),
            settings: Some(config.as_ref().into()),
            ..Default::default()
        };
        owner.animation_clock.accept(&owner.staging, now);
        owner.awaiting_replacement = false;
        let generation = owner.frame_generation;
        assert!(!owner.demand.visualizer.pcm);
        assert!(owner.demand.spectrum);
        assert!(layout.activate(9));
        panels.reconcile(&layout);
        owner.sync(inputs(&config, &panels), cx);
        assert!(owner.demand.visualizer.pcm);
        assert!(owner.demand.spectrum);
        assert!(owner.demand.visualizer.band_energy);
        assert!(!owner.awaiting_replacement);
        assert_eq!(owner.frame_generation, generation);
        assert_eq!(owner.animation_clock.last_tick, Some(now));
        assert_eq!(owner.staging.sequence, 7);
        assert!(matches!(owner.panels.get(&4), Some(PanelKind::Spectrum(_))));
        assert!(matches!(
            owner.panels.get(&6),
            Some(PanelKind::Spectrogram(_))
        ));
        let view = owner.panel(4, cx);
        let demand = owner.demand;
        // Transport, Seek and source fences all use the same workspace
        // demand, but must still update dynamic state and invalidate input.
        for (position, source_generation, seek_revision) in [(1.0, 0, 0), (2.0, 0, 1), (3.0, 1, 1)]
        {
            owner.sync(
                VisualizerInputs {
                    source_generation,
                    seek_revision,
                    position,
                    duration: Some(120.0),
                    ..inputs(&config, &panels)
                },
                cx,
            );
            assert_eq!(owner.position, position);
            assert_eq!(owner.demand, demand);
            assert_eq!(owner.panel(4, cx).entity_id(), view.entity_id());
            if seek_revision != 0 {
                assert!(owner.staging.settings.is_none());
            }
        }
        assert!(layout.set_audio_visualizer_options(
            9,
            AudioVisualizerOptions {
                style: AudioVisualizerStyle::StereoDensity,
                reference_lines: false,
                labels: false,
                oscilloscope_overlay_channels: false,
            }
        ));
        panels.reconcile(&layout);
        owner.sync(
            VisualizerInputs {
                source_generation: 1,
                seek_revision: 1,
                position: 3.0,
                duration: Some(120.0),
                ..inputs(&config, &panels)
            },
            cx,
        );
        assert!(owner.demand.visualizer.stereo_density);
        assert!(!owner.demand.visualizer.pcm);
        assert!(owner.demand.visualizer.band_energy);
        assert_eq!(owner.panel(4, cx).entity_id(), view.entity_id());
    });
}

#[gpui::test]
fn pause_discards_unpresented_input_before_a_queued_display_callback(
    cx: &mut gpui::TestAppContext,
) {
    let (_directory, runtime) = fixture(&test_config());
    let config = runtime.handle.config_snapshot();
    let owner = cx.update(|cx| new_owner(&runtime, cx));
    let mut layout = layout::Layout {
        root: None,
        next_id: 1,
        locked: false,
    };
    let panel = layout.add("audio_visualizer", None);
    layout.set_audio_visualizer_options(
        panel,
        AudioVisualizerOptions {
            style: AudioVisualizerStyle::Spectrum,
            reference_lines: false,
            labels: false,
            oscilloscope_overlay_channels: false,
        },
    );
    let panels = demand(&layout);
    let state = |status| VisualizerInputs {
        config: Arc::clone(&config),
        panels: &panels,
        status,
        source_generation: 0,
        seek_revision: 0,
        stopped_source_generation: None,
        visible: true,
        shutting_down: false,
        current_track_id: None,
        waveform_track: None,
        position: 0.0,
        duration: None,
    };
    let window = cx.add_empty_window();
    window.update(|window, cx| {
        owner.update(cx, |owner, cx| {
            owner.sync(state(PlaybackStatus::Playing), cx);
            let start = Instant::now();
            owner.staging = AnalysisFrame {
                sequence: 1,
                generation: 1,
                sample_rate: 48_000,
                sample_time: Duration::from_secs(1),
                settings: Some(config.as_ref().into()),
                spectrum_requested: true,
                frequencies_hz: vec![100.0, 1000.0],
                spectrum_db: vec![-12.0, -24.0],
                ..Default::default()
            };
            owner.frequency_views.collect(&owner.staging);
            owner.presentation_pending = true;
            owner.present_analysis(start, cx);
            assert_eq!(owner.animation_clock.latest, Some(Duration::from_secs(1)));
            // B arrived after the displayed A, but before the next capped draw.
            owner.staging.sequence = 2;
            owner.staging.sample_time = Duration::from_secs(2);
            owner.staging.spectrum_db.fill(-3.0);
            owner.frequency_views.collect(&owner.staging);
            owner.presentation_pending = true;
            owner.sync(state(PlaybackStatus::Paused), cx);
            assert!(!owner.presentation_pending);
            owner.animation_frame(
                owner.frame_generation,
                start + Duration::from_secs(2),
                window,
                cx,
            );
            assert_eq!(owner.animation_clock.latest, Some(Duration::from_secs(1)));
            assert_eq!(owner.animation_clock.time, Duration::from_secs(1));
            // Playback admission also guards the commit operation itself.
            owner.presentation_pending = true;
            owner.present_analysis(start + Duration::from_secs(3), cx);
            assert_eq!(owner.animation_clock.latest, Some(Duration::from_secs(1)));
            assert_eq!(owner.animation_clock.time, Duration::from_secs(1));
        });
    });
}

#[gpui::test]
fn pause_sync_keeps_the_displayed_publication(cx: &mut gpui::TestAppContext) {
    let config = test_config();
    let (_directory, runtime) = fixture(&config);
    let owner = cx.update(|cx| new_owner(&runtime, cx));
    owner.update(cx, |owner, cx| {
        // Cached input is the last publication already drawn by the renderers.
        owner.staging = AnalysisFrame {
            sequence: 7,
            generation: 1,
            sample_rate: 48_000,
            sample_time: Duration::from_secs(1),
            settings: Some((&config).into()),
            spectrum_requested: true,
            frequencies_hz: vec![100.0, 1000.0],
            spectrum_db: vec![-12.0, -24.0],
            ..Default::default()
        };
        owner.staging.visualizer.demand.pcm = true;
        owner.staging.visualizer.pcm = vec![[0.25, -0.5]; 512].into();
        owner.staging.visualizer.band_rms = [0.25, 0.5, 0.75];
        owner.sequence = owner.staging.sequence;
        owner.status = PlaybackStatus::Playing;
        let layout = layout::Layout {
            root: None,
            next_id: 1,
            locked: false,
        };
        let panels = demand(&layout);
        // Only the owner-local pause boundary is observable here: this
        // fixture has no admissible transport frame, so consumption guards
        // are not exercised.
        owner.sync(
            VisualizerInputs {
                status: PlaybackStatus::Paused,
                source_generation: owner.source_generation,
                seek_revision: owner.seek_revision,
                visible: owner.visible,
                position: owner.position,
                duration: owner.duration,
                ..inputs(&owner.config, &panels)
            },
            cx,
        );
        assert_eq!(owner.sequence, 7);
        assert_eq!(owner.staging.spectrum_db, [-12.0, -24.0]);
        assert_eq!(owner.staging.visualizer.pcm[0], [0.25, -0.5]);
        assert_eq!(owner.staging.visualizer.band_rms, [0.25, 0.5, 0.75]);
        assert_eq!(owner.staging.sample_time, Duration::from_secs(1));
        assert_eq!(owner.staging.settings, Some((&config).into()));
    });
}

#[gpui::test]
fn cadence_changes_preserve_playing_and_paused_input_but_signal_changes_revoke_it(
    cx: &mut gpui::TestAppContext,
) {
    let config = Config {
        analysis_rate_hz: 5,
        ..test_config()
    };
    let (_directory, runtime) = fixture(&config);
    let config = Arc::new(ConfigSettings::from(config));
    let mut layout = layout::Layout {
        root: None,
        next_id: 1,
        locked: false,
    };
    layout.add("audio_visualizer", None);
    let panels = demand(&layout);
    let owner = cx.update(|cx| new_owner(&runtime, cx));
    owner.update(cx, |owner, cx| {
        for status in [PlaybackStatus::Playing, PlaybackStatus::Paused] {
            let inputs = |config| VisualizerInputs {
                stopped_source_generation: None,
                config,
                panels: &panels,
                status,
                source_generation: 0,
                seek_revision: 0,
                visible: true,
                shutting_down: false,
                current_track_id: None,
                waveform_track: None,
                position: 0.0,
                duration: None,
            };
            for change in 0..4 {
                owner.sync(inputs(Arc::clone(&config)), cx);
                let now = Instant::now();
                owner.staging = AnalysisFrame {
                    sequence: 7,
                    generation: 1,
                    sample_rate: 48_000,
                    sample_time: Duration::from_secs(1),
                    settings: Some(config.as_ref().into()),
                    spectrum_requested: true,
                    frequencies_hz: vec![100.0, 1000.0],
                    spectrum_db: vec![-12.0, -24.0],
                    ..Default::default()
                };
                owner.sequence = 7;
                owner.awaiting_replacement = false;
                owner.animation_clock = AnimationClock::default();
                owner.animation_clock.accept(&owner.staging, now);
                owner.staging.sample_time += Duration::from_millis(200);
                owner.animation_clock.accept(&owner.staging, now);
                if status == PlaybackStatus::Paused {
                    owner.animation_clock.suspend();
                }
                let generation = owner.frame_generation;
                let last_tick = owner.animation_clock.last_tick;
                let mut changed = config.as_ref().clone();
                match change {
                    0 => changed.analysis_rate_hz = 60,
                    1 => changed.analysis_fft_size = 512,
                    2 => changed.analysis_window = rivu_format::config::AnalysisWindow::Hann,
                    _ => {
                        changed.visualization_signal =
                            rivu_format::config::VisualizationSignal::Before
                    }
                }
                owner.sync(inputs(Arc::new(changed)), cx);
                if change == 0 {
                    assert_eq!(owner.sequence, 7);
                    assert_eq!(owner.staging.spectrum_db, [-12.0, -24.0]);
                    assert_eq!(owner.staging.settings, Some(config.as_ref().into()));
                    assert_eq!(owner.frame_generation, generation);
                    assert_eq!(owner.animation_clock.last_tick, last_tick);
                    assert!(!owner.awaiting_replacement);
                    let elapsed = if status == PlaybackStatus::Playing {
                        10
                    } else {
                        0
                    };
                    assert_eq!(
                        owner
                            .animation_clock
                            .advance(now + Duration::from_millis(10)),
                        Duration::from_millis(1000 + elapsed)
                    );
                } else {
                    assert!(owner.staging.settings.is_none());
                    assert!(owner.staging.spectrum_db.is_empty());
                    assert!(owner.animation_clock.source.is_none());
                    assert!(owner.awaiting_replacement);
                }
            }
        }
        owner.release_display_resources(cx);
    });
}

#[gpui::test]
fn hidden_and_paused_semantic_changes_discard_retained_input(cx: &mut gpui::TestAppContext) {
    let config = test_config();
    let (_directory, runtime) = fixture(&config);
    let config = Arc::new(ConfigSettings::from(config));
    let mut layout = layout::Layout {
        root: None,
        next_id: 1,
        locked: false,
    };
    let panel_id = layout.add("audio_visualizer", None);
    layout.set_audio_visualizer_options(
        panel_id,
        AudioVisualizerOptions {
            style: AudioVisualizerStyle::Spectrum,
            reference_lines: false,
            labels: false,
            oscilloscope_overlay_channels: false,
        },
    );
    let panels = demand(&layout);
    let owner = cx.update(|cx| new_owner(&runtime, cx));
    owner.update(cx, |owner, cx| {
        owner.status = PlaybackStatus::Paused;
        for transition in 0..4 {
            owner.staging.settings = Some(config.as_ref().into());
            owner.staging.spectrum_db = vec![-12.0];
            let mut changed = config.as_ref().clone();
            if transition == 2 {
                changed.analysis_fft_size = 4096;
            }
            if transition == 3 {
                changed.visualization_enabled = false;
            }
            owner.sync(
                VisualizerInputs {
                    config: Arc::new(changed),
                    status: PlaybackStatus::Paused,
                    source_generation: u64::from(transition >= 1),
                    seek_revision: 1,
                    visible: false,
                    position: 25.0,
                    duration: Some(100.0),
                    ..inputs(&config, &panels)
                },
                cx,
            );
            assert!(owner.staging.settings.is_none());
            assert!(owner.staging.spectrum_db.is_empty());
            assert_eq!(owner.demand, DisplayDemand::default());
        }
    });
}

#[gpui::test]
fn data_driven_panels_sleep_between_publications(cx: &mut gpui::TestAppContext) {
    let mut config = test_config();
    config.animation_fps = 0;
    let (_directory, runtime) = fixture(&config);
    let config = runtime.handle.config_snapshot();
    let window = cx.add_empty_window();
    for style in [
        AudioVisualizerStyle::Oscilloscope,
        AudioVisualizerStyle::StereoDensity,
        AudioVisualizerStyle::SpatialSpectrum,
    ] {
        let mut layout = layout::Layout {
            root: None,
            next_id: 1,
            locked: false,
        };
        let panel = layout.add("audio_visualizer", None);
        layout.set_audio_visualizer_options(
            panel,
            AudioVisualizerOptions {
                style,
                ..config.as_ref().into()
            },
        );
        let panels = demand(&layout);
        window.update(|window, cx| {
            let owner = new_owner(&runtime, cx);
            owner.update(cx, |owner, cx| {
                owner.sync(inputs(&config, &panels), cx);
                assert!(owner.demand.enabled);
                owner.request_frame(window, cx);
                assert!(owner.frame_pending, "first paint for {style:?}");
            });
            window.simulate_next_frame(cx);
            owner.update(cx, |owner, cx| {
                assert!(!owner.frame_pending, "{style:?} without data");
                // The frontend wake requests a native frame after staging a publication.
                owner.staging = AnalysisFrame {
                    sequence: 1,
                    generation: 1,
                    sample_rate: 48_000,
                    sample_time: Duration::from_secs(1),
                    settings: Some(config.as_ref().into()),
                    ..Default::default()
                };
                owner.presentation_pending = true;
                owner.request_frame(window, cx);
                assert!(owner.frame_pending, "fresh publication for {style:?}");
            });
            window.simulate_next_frame(cx);
            owner.update(cx, |owner, cx| {
                assert!(!owner.presentation_pending);
                assert_eq!(owner.animation_clock.latest, Some(Duration::from_secs(1)));
                owner.request_frame(window, cx);
                assert!(!owner.frame_pending, "{style:?} after presentation");
            });
        });
    }
}

#[gpui::test]
fn presentation_bounds_frames_and_cancels_hidden_still_and_shutdown_demand(
    cx: &mut gpui::TestAppContext,
) {
    let (_directory, runtime) = fixture(&test_config());
    let config = runtime.handle.config_snapshot();
    let window = cx.add_empty_window();
    let owner = window.update(|_, cx| new_owner(&runtime, cx));
    let empty_layout = layout::Layout {
        root: None,
        next_id: 1,
        locked: false,
    };
    let mut layout = empty_layout.clone();
    let panel_id = layout.add("audio_visualizer", None);
    layout.set_audio_visualizer_options(
        panel_id,
        AudioVisualizerOptions {
            style: AudioVisualizerStyle::Spectrogram,
            reference_lines: false,
            labels: false,
            oscilloscope_overlay_channels: false,
        },
    );
    let waveform_id = layout.add("audio_visualizer", None);
    layout.set_audio_visualizer_options(
        waveform_id,
        AudioVisualizerOptions {
            style: AudioVisualizerStyle::Waveform,
            reference_lines: false,
            labels: false,
            oscilloscope_overlay_channels: false,
        },
    );
    assert!(layout.activate(panel_id));
    let mut panels = demand(&layout);
    window.update(|window, cx| {
        owner.update(cx, |owner, cx| {
            owner.sync(
                VisualizerInputs {
                    status: PlaybackStatus::Paused,
                    ..inputs(&config, &panels)
                },
                cx,
            );
            assert_eq!(owner.panels.len(), 1);
            assert!(matches!(
                owner.panels.get(&panel_id),
                Some(PanelKind::Spectrogram(_))
            ));
            let view = owner.panel(panel_id, cx);
            assert_eq!(view.entity_id(), owner.panel(panel_id, cx).entity_id());
            owner.request_frame(window, cx);
            assert!(owner.frame_pending);
            let generation = owner.frame_generation;
            owner.request_frame(window, cx);
            assert_eq!(owner.frame_generation, generation);
            owner.sync(
                VisualizerInputs {
                    status: PlaybackStatus::Paused,
                    visible: false,
                    ..inputs(&config, &panels)
                },
                cx,
            );
            assert!(owner.demand.enabled);
            assert!(owner.demand.visualizer.spectrogram);
            assert!(!owner.animating());
            owner.request_frame(window, cx);
            assert!(!owner.frame_pending);
            assert_ne!(owner.frame_generation, generation);
        });
        window.simulate_next_frame(cx);
        owner.update(cx, |owner, cx| {
            assert!(!owner.frame_pending);
            owner.sync(
                VisualizerInputs {
                    status: PlaybackStatus::Paused,
                    ..inputs(&config, &panels)
                },
                cx,
            );
            owner.request_frame(window, cx);
        });
        window.simulate_next_frame(cx);
        owner.update(cx, |owner, cx| {
            assert!(!owner.frame_pending);
            assert!(!owner.frame_requested);
            owner.request_frame(window, cx);
            assert!(
                !owner.frame_pending,
                "paused paints must not start another clock"
            );
            owner.sync(inputs(&config, &panels), cx);
            owner.request_frame(window, cx);
        });
        window.simulate_next_frame(cx);
        owner.update(cx, |owner, cx| {
            assert!(
                owner.frame_pending,
                "native animation continues while analysis waits"
            );
            let mut capped = config.as_ref().clone();
            capped.animation_fps = 1;
            owner.sync(
                VisualizerInputs {
                    config: Arc::new(capped),
                    ..inputs(&config, &panels)
                },
                cx,
            );
            owner.request_frame(window, cx);
        });
        // The existing native gate accepts the replacement configuration,
        // then arms one shared deadline instead of another native callback.
        window.simulate_next_frame(cx);
        owner.update(cx, |owner, cx| {
            assert!(owner.frame_pending);
            // Repeated wakeups must coalesce behind the one delayed request.
            owner.request_frame(window, cx);
            assert!(owner.frame_pending);
            let mut disabled = config.as_ref().clone();
            disabled.visualization_enabled = false;
            owner.sync(
                VisualizerInputs {
                    config: Arc::new(disabled),
                    ..inputs(&config, &panels)
                },
                cx,
            );
            assert_eq!(owner.demand, DisplayDemand::default());
            assert!(!owner.frame_pending);
            assert!(!owner.animating());
            assert_eq!(owner.staging.settings, None);
            owner.sync(inputs(&config, &panels), cx);
            assert!(owner.demand.enabled);
            owner.sync(
                VisualizerInputs {
                    shutting_down: true,
                    ..inputs(&config, &panels)
                },
                cx,
            );
            assert_eq!(owner.demand, DisplayDemand::default());
            panels.reconcile(&empty_layout);
            owner.sync(
                VisualizerInputs {
                    status: PlaybackStatus::Stopped,
                    ..inputs(&config, &panels)
                },
                cx,
            );
            assert!(owner.views.is_empty());
            assert!(layout.activate(waveform_id));
            panels.reconcile(&layout);
            owner.sync(
                VisualizerInputs {
                    status: PlaybackStatus::Paused,
                    position: 12.0,
                    duration: Some(120.0),
                    ..inputs(&config, &panels)
                },
                cx,
            );
            assert_eq!(owner.panels.len(), 1);
            assert!(matches!(
                owner.panels.get(&waveform_id),
                Some(PanelKind::Waveform(_))
            ));
            assert!(
                owner.demand.enabled,
                "inactive configured spectrogram keeps collecting"
            );
            owner.request_frame(window, cx);
            assert!(
                !owner.frame_pending,
                "waveform tab does not animate hidden spectrogram"
            );
            owner.sync(
                VisualizerInputs {
                    status: PlaybackStatus::Paused,
                    position: 13.0,
                    duration: Some(120.0),
                    ..inputs(&config, &panels)
                },
                cx,
            );
            assert_eq!(owner.position, 13.0);
            assert_eq!(owner.duration, Some(120.0));
            // Removing an inactive tab changes retained ownership even
            // though config, active demand, status and position are stable.
            assert!(owner.layout_panels.contains_key(&panel_id));
            assert!(layout.remove(panel_id));
            panels.reconcile(&layout);
            let generation = owner.frame_generation;
            owner.sync(
                VisualizerInputs {
                    status: PlaybackStatus::Paused,
                    position: 13.0,
                    duration: Some(120.0),
                    ..inputs(&config, &panels)
                },
                cx,
            );
            assert!(!owner.layout_panels.contains_key(&panel_id));
            assert_eq!(owner.layout_panels.len(), 1);
            assert_eq!(owner.panels.len(), 1);
            assert_ne!(owner.frame_generation, generation);
            assert!(
                !owner.demand.enabled,
                "removing the last configured spectrogram stops analysis"
            );
            owner.release_display_resources(cx);
            assert_eq!(owner.demand, DisplayDemand::default());
        });
    });
}

/// Core with idle radial fades enabled, one visualizer panel and a track.
fn stop_fade_fixture() -> (
    tempfile::TempDir,
    CoreRuntime,
    crate::gui::workspace::WorkspacePanels,
    rivu_protocol::model::Track,
) {
    let (directory, runtime) = fixture(&Config {
        radial_fade_when_idle: true,
        ..test_config()
    });
    let mut layout = layout::Layout {
        root: None,
        next_id: 1,
        locked: false,
    };
    layout.add("audio_visualizer", None);
    let track = rivu_protocol::test_support::artwork_track(directory.path().join("track.wav"));
    (directory, runtime, demand(&layout), track)
}

/// Feed one live spectrum frame of `generation` to the radial style so a
/// later Stop has a presentation to fade.
fn seed_radial(
    owner: &mut VisualizerRuntime,
    generation: u64,
    config: &ConfigSettings,
) -> AnalysisFrame {
    let frame = AnalysisFrame {
        generation,
        sample_rate: 48_000,
        sample_time: Duration::from_secs(1),
        settings: Some(config.into()),
        spectrum_requested: true,
        frequencies_hz: vec![20.0, 200.0, 2000.0, 20_000.0],
        spectrum_db: vec![-12.0; 4],
        ..Default::default()
    };
    owner.style_coordinator.update(&frame, frame.sample_time);
    frame
}

#[gpui::test]
fn confirmed_stop_keeps_a_bounded_fade_but_idle_stop_cannot_create_one(
    cx: &mut gpui::TestAppContext,
) {
    let (_directory, runtime, panels, track) = stop_fade_fixture();
    let config = runtime.handle.config_snapshot();
    let owner = cx.update(|cx| new_owner(&runtime, cx));
    let before = runtime.handle.gui_snapshot();
    let state =
        |status, source_generation, seek_revision, stopped_source_generation| VisualizerInputs {
            config: Arc::clone(&config),
            panels: &panels,
            status,
            source_generation,
            seek_revision,
            stopped_source_generation,
            visible: true,
            shutting_down: false,
            current_track_id: Some(track.id),
            waveform_track: Some(&track),
            position: 0.0,
            duration: None,
        };
    owner.update(cx, |owner, cx| {
        owner.sync(
            state(
                PlaybackStatus::Playing,
                before.source_generation,
                before.playback.seek_revision,
                None,
            ),
            cx,
        );
        owner.staging = seed_radial(owner, before.source_generation, &config);
    });
    // An idle engine's cached snapshot is not a physical close of the
    // synthetic live presentation above.
    let ack = futures::executor::block_on(
        runtime
            .handle
            .request_command(rivu_protocol::model::Command::Stop),
    );
    assert!(ack.is_success(), "{:?}", ack.error());
    let stopped = runtime.handle.gui_snapshot();
    assert_eq!(stopped.source_generation, before.source_generation);
    assert_eq!(stopped.playback.stopped_source_generation, None);
    owner.update(cx, |owner, cx| {
        owner.sync(
            state(
                PlaybackStatus::Stopped,
                before.source_generation.wrapping_add(1),
                before.playback.seek_revision.wrapping_add(3),
                Some(before.source_generation),
            ),
            cx,
        );
        assert!(owner.style_coordinator.idle_fading(Instant::now()));
        assert!(owner.staging.settings.is_none());
        assert!(owner.staging.spectrum_db.is_empty());
        assert!(!owner.animating());
        owner.consume_analysis();
        assert!(owner.style_coordinator.idle_fading(Instant::now()));
        assert!(owner.staging.settings.is_none());
        // Duplicate Stop carries the original receipt and never restarts its clock.
        owner.sync(
            state(
                PlaybackStatus::Stopped,
                before.source_generation.wrapping_add(1),
                before.playback.seek_revision.wrapping_add(3),
                Some(before.source_generation),
            ),
            cx,
        );
        owner
            .style_coordinator
            .advance_idle_fade(Instant::now() + Duration::from_secs(3));
        assert!(!owner.style_coordinator.idle_fading(Instant::now()));
        owner.sync(
            state(
                PlaybackStatus::Stopped,
                before.source_generation.wrapping_add(1),
                before.playback.seek_revision.wrapping_add(3),
                Some(before.source_generation),
            ),
            cx,
        );
        assert!(!owner.style_coordinator.idle_fading(Instant::now()));
        owner.frame_requested = false;
    });
    let window = cx.add_empty_window();
    window.update(|window, cx| {
        owner.update(cx, |owner, cx| {
            owner.request_frame(window, cx);
            assert!(!owner.frame_pending);
        });
    });
}

#[gpui::test]
fn stopped_fade_does_not_cross_resume_source_seek_still_or_shutdown(cx: &mut gpui::TestAppContext) {
    let (_directory, runtime, panels, track) = stop_fade_fixture();
    let config = runtime.handle.config_snapshot();
    let mut replacement = track.clone();
    replacement.id += 1;
    for boundary in 0..8 {
        let owner = cx.update(|cx| new_owner(&runtime, cx));
        let mut state = VisualizerInputs {
            stopped_source_generation: None,
            config: Arc::clone(&config),
            panels: &panels,
            status: PlaybackStatus::Playing,
            source_generation: 1,
            seek_revision: 1,
            visible: true,
            shutting_down: false,
            current_track_id: Some(track.id),
            waveform_track: Some(&track),
            position: 1.0,
            duration: None,
        };
        owner.update(cx, |owner, cx| {
            owner.sync(
                VisualizerInputs {
                    config: Arc::clone(&state.config),
                    ..state
                },
                cx,
            );
            seed_radial(owner, 1, &config);
            state.status = PlaybackStatus::Stopped;
            state.source_generation += 1;
            state.seek_revision += 1;
            state.stopped_source_generation = Some(1);
            if (5..=6).contains(&boundary) {
                state.waveform_track = if boundary == 5 {
                    None
                } else {
                    Some(&replacement)
                };
                state.current_track_id = state.waveform_track.map(|track| track.id);
            }
            owner.sync(
                VisualizerInputs {
                    config: Arc::clone(&state.config),
                    ..state
                },
                cx,
            );
            if (5..=6).contains(&boundary) {
                assert!(!owner.style_coordinator.idle_fading(Instant::now()));
                return;
            }
            assert!(owner.style_coordinator.idle_fading(Instant::now()));
            match boundary {
                0 => state.status = PlaybackStatus::Playing,
                1 => state.source_generation += 1,
                2 => state.seek_revision += 1,
                3 => {
                    state.config = Arc::new(ConfigSettings {
                        visualization_enabled: false,
                        ..config.as_ref().clone()
                    });
                }
                7 => state.stopped_source_generation = None,
                _ => state.shutting_down = true,
            }
            owner.sync(state, cx);
            assert!(!owner.style_coordinator.idle_fading(Instant::now()));
            assert!(owner.staging.settings.is_none());
            assert!(owner.staging.spectrum_db.is_empty());
        });
    }
}

#[gpui::test]
fn stop_fade_requires_a_matching_physical_source_not_revision_arithmetic(
    cx: &mut gpui::TestAppContext,
) {
    let (_directory, runtime, panels, track) = stop_fade_fixture();
    let config = runtime.handle.config_snapshot();
    let current = Some(track.id);
    let wrap = u64::MAX;
    for (
        case,
        before_current,
        after_current,
        (generation, revision),
        steps,
        closed,
        visible,
        fades,
    ) in [
        (
            "ordinary Stop",
            current,
            current,
            (10, 20),
            (1, 1),
            Some(10),
            true,
            true,
        ),
        (
            "wrapping Stop",
            current,
            current,
            (wrap, wrap),
            (1, 1),
            Some(wrap),
            true,
            true,
        ),
        (
            "coalesced Seek Stop",
            current,
            current,
            (10, 20),
            (1, 7),
            Some(10),
            true,
            true,
        ),
        (
            "coalesced source Stop",
            current,
            current,
            (10, 20),
            (2, 1),
            Some(11),
            true,
            false,
        ),
        (
            "source returns to same track",
            current,
            current,
            (10, 20),
            (3, 3),
            Some(12),
            true,
            false,
        ),
        (
            "unconfirmed Stop despite exact fences",
            current,
            current,
            (10, 20),
            (1, 1),
            None,
            true,
            false,
        ),
        (
            "hidden Stop",
            current,
            current,
            (10, 20),
            (1, 1),
            Some(10),
            false,
            false,
        ),
        (
            "ClearQueue, selected metadata",
            current,
            None,
            (10, 20),
            (1, 1),
            Some(10),
            true,
            false,
        ),
        (
            "metadata without current",
            None,
            None,
            (10, 20),
            (1, 1),
            Some(10),
            true,
            false,
        ),
    ] {
        let owner = cx.update(|cx| new_owner(&runtime, cx));
        owner.update(cx, |owner, cx| {
            let state = |status, current_track_id, source_generation, seek_revision| {
                VisualizerInputs {
                    stopped_source_generation: if status == PlaybackStatus::Stopped {
                        closed
                    } else {
                        None
                    },
                    config: Arc::clone(&config),
                    panels: &panels,
                    status,
                    source_generation,
                    seek_revision,
                    visible,
                    shutting_down: false,
                    current_track_id,
                    // Explicit metadata selection stays the waveform fallback
                    // after ClearQueue, but cannot become a playback owner.
                    waveform_track: Some(&track),
                    position: 0.0,
                    duration: track.duration,
                }
            };
            owner.sync(
                state(
                    PlaybackStatus::Playing,
                    before_current,
                    generation,
                    revision,
                ),
                cx,
            );
            assert_eq!(owner.current_track_id, before_current, "{case}");
            owner.staging = seed_radial(owner, generation, &config);
            owner.sync(
                state(
                    PlaybackStatus::Stopped,
                    after_current,
                    generation.wrapping_add(steps.0),
                    revision.wrapping_add(steps.1),
                ),
                cx,
            );
            assert_eq!(owner.current_track_id, after_current, "{case}");
            assert_eq!(
                owner.style_coordinator.idle_fading(Instant::now()),
                fades,
                "{case}"
            );
            assert!(owner.staging.settings.is_none(), "{case}");
            assert!(owner.staging.spectrum_db.is_empty(), "{case}");
            if !visible {
                // A repeated Stop observed after showing the window must not
                // resurrect the presentation retired while it was hidden.
                let mut shown = state(
                    PlaybackStatus::Stopped,
                    after_current,
                    generation.wrapping_add(steps.0),
                    revision.wrapping_add(steps.1),
                );
                shown.visible = true;
                owner.sync(shown, cx);
                assert!(!owner.style_coordinator.idle_fading(Instant::now()));
            }
        });
    }
}
