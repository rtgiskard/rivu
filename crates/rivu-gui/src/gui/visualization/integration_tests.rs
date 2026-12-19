use super::*;
use crate::gui::interaction::{DragCommit, SeekCommit, WindowInteraction};
use crate::test_support::ConfigFixture;
use gpui::{AppContext, Bounds, Context};
use rivu_format::config::{Config, ConfigSettings};
use rivu_format::decoder_hint::DecoderHint;
use rivu_visuals::WaveformFrame;
use rivu_visuals::test_support::{frame, track};
use std::sync::atomic::Ordering;

fn captured_seek() -> (Waveform, WindowInteraction) {
    let mut waveform = Waveform::test_preview(WaveformFrame::default());
    waveform.test_capture_seek(7);
    let mut owner = WindowInteraction::default();
    owner.waveform_preview(10., Some(11), 7);
    (waveform, owner)
}

#[test]
fn hidden_and_unavailable_surfaces_cancel_both_owners_without_committing() {
    for hidden in [true, false] {
        let (mut waveform, mut owner) = captured_seek();
        waveform.test_panel_bounds(2, Bounds::default(), 40.0);
        assert_eq!(waveform.test_remove_panel(2), None);
        assert_eq!(waveform.test_retain_panels(|id| id == 1), None);
        assert!(waveform.accepts_seek_event(7));
        let cancelled = if hidden {
            waveform.test_retain_panels(|_| false)
        } else {
            // This is the same transition used by source/status/timeline early exits.
            waveform.test_remove_panel(1)
        }
        .unwrap();
        assert_eq!(cancelled, 7);
        assert!(!waveform.accepts_seek_event(7));
        assert!(!waveform.test_dragging());
        assert!(owner.cancel_waveform(cancelled));
        assert_eq!(owner.seek_preview(), None);
        assert_eq!(owner.finish_drag(), DragCommit::None);
        assert_eq!(owner.finish_waveform(12., 7), None);
        assert_eq!(waveform.test_remove_panel(1), None);
        assert_eq!(waveform.cancel_unreleased_seek(), None);
    }
}

#[test]
fn normal_release_keeps_queued_seek_but_missing_release_is_cancelled() {
    let (mut waveform, mut owner) = captured_seek();
    // Root release may run before the entity listener and must not commit it.
    assert_eq!(owner.finish_drag(), DragCommit::None);
    waveform.test_release_seek();
    assert_eq!(waveform.cancel_unreleased_seek(), None);
    assert!(waveform.accepts_seek_event(7));
    assert_eq!(
        owner.finish_waveform(12., 7),
        Some(SeekCommit {
            queue_id: 11,
            seconds: 12.
        })
    );
    assert_eq!(owner.finish_waveform(12., 7), None);
    let (mut waveform, mut owner) = captured_seek();
    let cancelled = waveform.cancel_unreleased_seek().unwrap();
    assert!(owner.cancel_waveform(cancelled));
    assert!(!waveform.accepts_seek_event(7));
    assert_eq!(owner.finish_waveform(12., 7), None);
}

#[gpui::test]
fn waveform_seek_uses_its_own_timeline_and_cannot_start_while_stopped(
    cx: &mut gpui::TestAppContext,
) {
    use crate::gui::{
        WindowView,
        layout::persistence::{LayoutPersistence, LoadedLayouts},
    };
    use gpui::{InputEvent, MouseButton::Left, MouseDownEvent, VisualTestContext, point};
    use rivu_format::config::AudioVisualizerOptions;
    use rivu_protocol::{
        AppCommand,
        model::{
            Command,
            PlaybackStatus::{Paused, Playing, Stopped},
        },
    };
    use std::rc::Rc;

    cx.executor().allow_parking();
    cx.update(rivu_ui::input::Input::init);
    let directory = tempfile::tempdir().unwrap();
    let runtime = crate::test_support::CoreRuntime::start_quiet(directory.path());
    let save = LayoutPersistence::new(LoadedLayouts::load(directory.path().join("layout.json")));
    let mut handle = runtime.handle.clone();
    let next_command = handle.capture_commands();
    let window = cx.add_window(|window, cx| {
        let mut app = WindowView::new(
            handle,
            save.handle(),
            Arc::new(rivu_metadata::artwork::ArtworkManager::new(
                directory.path(),
            )),
            Default::default(),
            Arc::new(Localizer::new("en")),
            window,
            cx,
        );
        app.handle.set_wakeup(|| {});
        app.window_visible = true;
        let layout = app.workspace.layouts.current_mut();
        layout.root = None;
        let panel = layout.add("audio_visualizer", None);
        layout.set_audio_visualizer_options(
            panel,
            AudioVisualizerOptions {
                style: AudioVisualizerStyle::Waveform,
                ..app.state.system.config.as_ref().into()
            },
        );
        app.workspace.panels.reconcile(layout);
        app
    });
    let app = window.root(cx).unwrap();
    cx.run_until_parked();
    let mut view = VisualTestContext::from_window(window.into(), cx);
    app.update(cx, |app, cx| {
        let mut source = track("track.flac", DecoderHint::Auto);
        source.duration = None;
        Rc::make_mut(&mut app.state).current_track = Some(Arc::new(source));
        app.waveform.update(cx, |waveform, _| {
            *waveform = Waveform::test_preview(frame(vec![Some(0.25); 2]));
        });
    });
    let sync = |cx: &mut gpui::TestAppContext, status, queue_id| {
        app.update(cx, |app, cx| {
            let state = Rc::make_mut(&mut app.state);
            state.playback.status = status;
            state.playback.duration = None;
            state.queue.current_id = Some(queue_id);
            app.sync_waveform(cx);
        });
    };
    let preview = |cx: &mut gpui::TestAppContext| {
        app.read_with(cx, |app, _| app.workspace.interaction.seek_preview())
    };
    sync(cx, Stopped, 11);
    let center = view.update(|window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
        let size = window.viewport_size();
        point(size.width * 0.5, size.height * 0.5)
    });
    let later = point(center.x * 1.5, center.y);
    view.simulate_mouse_down(center, Left, Default::default());
    app.read_with(cx, |app, cx| {
        assert!(!app.waveform.read(cx).test_dragging())
    });
    // Another occurrence of the same file starts before the button is released.
    sync(cx, Playing, 12);
    view.simulate_mouse_move(later, Left, Default::default());
    assert_eq!(preview(cx), None);
    view.simulate_mouse_up(later, Left, Default::default());
    assert!(next_command().is_none());

    for status in [Playing, Paused] {
        sync(cx, status, 12);
        view.simulate_mouse_down(center, Left, Default::default());
        assert_eq!(preview(cx), Some(5.0));
        view.simulate_mouse_move(later, Left, Default::default());
        let target = preview(cx).unwrap();
        assert!(target > 5.0);
        view.simulate_mouse_up(later, Left, Default::default());
        assert_eq!(preview(cx), None);
        assert!(
            matches!(next_command(), Some(AppCommand::Core(Command::SeekQueue {
            queue_id: 12, seconds,
        })) if seconds == target)
        );
        assert!(next_command().is_none());
    }

    view.simulate_mouse_down(center, Left, Default::default());
    assert_eq!(preview(cx), Some(5.0));
    sync(cx, Stopped, 12);
    assert_eq!(preview(cx), None);
    view.simulate_mouse_up(center, Left, Default::default());
    assert!(next_command().is_none());

    sync(cx, Playing, 12);
    view.simulate_mouse_down(center, Left, Default::default());
    assert_eq!(preview(cx), Some(5.0));
    let switch = |cx: &mut gpui::App, queue_id| {
        app.update(cx, |app, cx| {
            let state = Rc::make_mut(&mut app.state);
            state.queue.current_id = Some(queue_id);
            state.source_generation += 1;
            app.sync_waveform(cx);
        });
    };
    cx.update(|cx| switch(cx, 13));
    assert_eq!(preview(cx), None);
    view.simulate_mouse_move(later, Left, Default::default());
    view.simulate_mouse_up(later, Left, Default::default());
    assert!(next_command().is_none());

    // Keep the old frame installed until both the source change and input have run.
    view.update(|window, cx| {
        switch(cx, 14);
        window.dispatch_event(
            MouseDownEvent {
                button: Left,
                position: center,
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        assert!(!app.read(cx).waveform.read(cx).test_dragging());
    });
    assert_eq!(preview(cx), None);
    view.simulate_mouse_up(center, Left, Default::default());
    assert!(next_command().is_none());
    view.simulate_click(center, Default::default());
    assert!(matches!(
        next_command(),
        Some(AppCommand::Core(Command::SeekQueue {
            queue_id: 14,
            seconds: 5.0,
        }))
    ));
}

#[gpui::test]
fn presentation_hiding_retains_pending_and_completed_full_previews(cx: &mut gpui::TestAppContext) {
    use crate::gui::visualization::runtime::{VisualizerInputs, VisualizerRuntime};

    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("config.toml");
    Config {
        volume: 0.0,
        ffmpeg_enabled: false,
        mpris_enabled: false,
        ..Config::default()
    }
    .save_fixture(&config_path)
    .unwrap();
    let runtime = crate::test_support::CoreRuntime::start(directory.path(), &config_path).unwrap();
    let config = runtime.handle.config_snapshot();
    let window = cx.add_empty_window();
    let waveform =
        window.update(|_, cx| cx.new(|_| Waveform::test_preview(frame(vec![Some(0.25), None]))));
    let owner = window.update(|_, cx| {
        cx.new(|cx| {
            VisualizerRuntime::new(
                runtime.handle.clone(),
                Arc::new(Localizer::new("en")),
                waveform.clone(),
                cx.new(|_| crate::gui::animation_frames::AnimationFrames::default()),
                cx,
            )
        })
    });
    let track = track("track.flac", DecoderHint::Auto);
    let empty_layout = crate::gui::layout::Layout {
        root: None,
        next_id: 1,
        locked: false,
    };
    let mut layout = empty_layout.clone();
    let panel_id = layout.add("audio_visualizer", None);
    layout.set_audio_visualizer_options(
        panel_id,
        rivu_format::config::AudioVisualizerOptions {
            style: rivu_format::config::AudioVisualizerStyle::Waveform,
            reference_lines: true,
            labels: true,
            oscilloscope_overlay_channels: false,
        },
    );
    let mut panels = crate::gui::workspace::WorkspacePanels::default();
    window.update(|_window, cx| {
        let mut sync = |owner: &mut VisualizerRuntime,
                        config: Arc<ConfigSettings>,
                        visible,
                        has_panel,
                        cx: &mut Context<VisualizerRuntime>| {
            panels.reconcile(if has_panel { &layout } else { &empty_layout });
            owner.sync(
                VisualizerInputs {
                    stopped_source_generation: None,
                    config,
                    panels: &panels,
                    status: rivu_protocol::model::PlaybackStatus::Paused,
                    visible,
                    shutting_down: false,
                    current_track_id: Some(track.id),
                    waveform_track: Some(&track),
                    position: 0.0,
                    duration: track.duration,
                    source_generation: 0,
                    seek_revision: 0,
                },
                cx,
            );
        };
        owner.update(cx, |owner, cx| {
            sync(owner, Arc::clone(&config), true, true, cx)
        });
        for complete in [false, true] {
            let (generation, cancelled) = waveform.update(cx, |waveform, _| {
                waveform.test_start_full(DecoderHint::Auto)
            });
            if complete {
                waveform.update(cx, |waveform, _| {
                    assert!(waveform.test_finish_full(generation, frame(vec![Some(0.5); 2])));
                });
            }
            for (visible, has_panel, release) in [
                (true, false, false),
                (true, true, false),
                (false, true, false),
                (false, true, true),
                (true, true, false),
            ] {
                owner.update(cx, |owner, cx| {
                    sync(owner, Arc::clone(&config), visible, has_panel, cx);
                    if release {
                        owner.release_display_resources(cx);
                    }
                });
                assert!(!cancelled.load(Ordering::Relaxed));
                let waveform = waveform.read(cx);
                if complete {
                    assert_eq!(waveform.test_full_peaks().unwrap(), vec![Some(0.5); 2]);
                } else {
                    assert!(waveform.test_pending_full());
                }
            }
            if !complete {
                waveform.update(cx, |waveform, _| {
                    assert!(waveform.test_finish_full(generation, frame(vec![Some(0.5); 2])));
                });
            }
        }
        let mut disabled = config.as_ref().clone();
        disabled.visualization_enabled = false;
        owner.update(cx, |owner, cx| {
            sync(owner, Arc::new(disabled), true, true, cx)
        });
        assert!(waveform.read(cx).test_full_peaks().is_some());
        assert!(!waveform.read(cx).test_pending_full());
    });
}

#[test]
fn full_query_identity_distinguishes_content_but_preserves_metadata_edits() {
    for (before, after) in [
        (Some("old"), Some("new")),
        (None, Some("new")),
        (Some("old"), None),
    ] {
        let mut original = track("track.flac", DecoderHint::Auto);
        original.fingerprint = before.map(str::to_owned);
        let mut query = super::full_waveform::FullWaveformRequest::default();
        let generation = query.begin(&original);
        let mut replaced = original.clone();
        replaced.fingerprint = after.map(str::to_owned);
        assert!(!query.accepts(generation, Some(&replaced)));
        query.retain_target(Some(&replaced), true);
        assert!(!query.accepts(generation, Some(&original)));
    }
    let mut original = track("track.flac", DecoderHint::Auto);
    original.fingerprint = Some("same-content".into());
    let mut query = super::full_waveform::FullWaveformRequest::default();
    let generation = query.begin(&original);
    let mut edited = original.clone();
    edited.title = "renamed".into();
    edited.favorite = true;
    edited.play_count += 1;
    query.retain_target(Some(&edited), true);
    assert!(query.accepts(generation, Some(&edited)));
    edited.decoder_hint = DecoderHint::Ffmpeg;
    query.retain_target(Some(&edited), true);
    assert!(!query.accepts(generation, Some(&edited)));
    assert!(!query.accepts(generation, Some(&original)));
}
