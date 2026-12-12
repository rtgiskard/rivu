use super::*;
use crate::{AudioShutdown, AudioStop, shutdown_channel};
use crossbeam_channel::bounded;
use futures::channel::oneshot;

#[track_caller]
fn expect_load_finished(ready: &Receiver<()>) {
    assert_eq!(
        ready.recv_timeout(Duration::from_secs(5)),
        Err(crossbeam_channel::RecvTimeoutError::Disconnected)
    );
}
fn poll_after_file_intake(worker: &mut Worker) {
    worker.poll_opening();
    if let Some(OpeningInput::Loading(load)) = worker.opening.as_ref().map(|o| &o.input) {
        expect_load_finished(load.ready());
        worker.poll_opening();
    }
}

#[test]
fn replaygain_live_updates_preserve_master_volume_and_clear_missing_values() {
    let file = crate::playback::tests::pcm();
    let (mut worker, _commands, events, _shutdown) = opening_worker();
    let (playback, mut render) = crate::playback::tests::test_playback_selected(file.path(), None);
    worker.playback = Some(playback);
    worker.command(AudioCommand::Volume(0.5));
    worker.command(AudioCommand::Metadata {
        generation: 1,
        metadata: Arc::new(PlaybackMetadata {
            replaygain_track_gain: Some(-6.020599913279624),
            ..Default::default()
        }),
    });
    worker.playback.as_mut().unwrap().fill().unwrap();
    for step in 0..8 {
        let expected_source_gain = match step {
            0 => 1.0, // Startup is off despite tagged metadata.
            1 => {
                worker.command(AudioCommand::ReplayGain {
                    enabled: true,
                    peak_policy: rivu_format::config::ReplayGainPeakPolicy::Off,
                });
                0.5
            }
            2 => {
                worker.command(AudioCommand::Volume(0.75));
                0.5
            }
            3 => {
                worker.command(AudioCommand::Metadata {
                    generation: 1,
                    metadata: Arc::new(PlaybackMetadata {
                        replaygain_track_gain: Some(12.041199826559248),
                        ..Default::default()
                    }),
                });
                4.0
            }
            4 => {
                worker.command(AudioCommand::ReplayGain {
                    enabled: false,
                    peak_policy: rivu_format::config::ReplayGainPeakPolicy::Off,
                });
                1.0
            }
            5 => {
                worker.command(AudioCommand::ReplayGain {
                    enabled: true,
                    peak_policy: rivu_format::config::ReplayGainPeakPolicy::Off,
                });
                4.0
            }
            6 => {
                worker.command(AudioCommand::Metadata {
                    generation: 1,
                    metadata: Arc::default(),
                });
                1.0
            }
            _ => {
                worker.command(AudioCommand::Metadata {
                    generation: 0,
                    metadata: Arc::new(PlaybackMetadata {
                        replaygain_track_gain: Some(-6.020599913279624),
                        ..Default::default()
                    }),
                });
                1.0
            }
        };
        let expected_master = if step < 2 { 0.5 } else { 0.75 };
        assert_eq!(worker.volume, expected_master);
        let gain = crate::volume::gain(expected_master) * expected_source_gain;
        let mut samples = [0.0; 16];
        render(&mut samples, step * 2);
        for (offset, sample) in samples.into_iter().enumerate() {
            let original = (step as usize * 16 + offset) as f32 / 32768.0;
            assert_eq!(sample, original * gain, "step={step}, offset={offset}");
        }
    }
    assert!(events.is_empty());
}

#[test]
fn peak_policy_live_updates_render_gain_without_changing_master() {
    use rivu_format::config::ReplayGainPeakPolicy::{Off, PreventClipping};
    let file = crate::source::tests::tagged_flac_file("Runtime peak");
    let (mut worker, _commands, _events, _shutdown) = opening_worker();
    let (playback, mut render) = crate::playback::tests::test_playback_selected(file.path(), None);
    worker.playback = Some(playback);
    worker.command(AudioCommand::Volume(0.5));
    worker.command(AudioCommand::Metadata {
        generation: 1,
        metadata: Arc::new(PlaybackMetadata {
            replaygain_track_gain: Some(12.041199826559248),
            ..Default::default()
        }),
    });
    worker.playback.as_mut().unwrap().fill().unwrap();
    for (index, (enabled, peak_policy, expected)) in [
        (true, Off, 4.0_f32),
        (true, PreventClipping, 1.25),
        (false, PreventClipping, 1.0),
        (true, PreventClipping, 1.25),
        (true, Off, 4.0),
    ]
    .into_iter()
    .enumerate()
    {
        worker.command(AudioCommand::ReplayGain {
            enabled,
            peak_policy,
        });
        assert_eq!(worker.volume, 0.5);
        let status = worker.playback.as_ref().unwrap().replaygain_status();
        assert_eq!(status.source_peak, Some(0.8));
        assert_eq!(status.enabled, enabled);
        assert_eq!(status.peak_policy, peak_policy);
        let mut samples = [0.0; 16];
        render(&mut samples, index as u64 * 2);
        for sample in samples {
            assert!(
                (sample - (-5000.0 / 32768.0) * crate::volume::gain(0.5) * expected).abs() < 1e-7
            );
        }
    }
}

#[test]
fn failure_kinds_follow_provenance_through_context_not_error_messages() {
    use crate::source::{reserve_pcm, source_io_error};
    use symphonia::core::errors::Error as NativeError;

    let file = crate::source::opening_prefix_file(0, true);
    let errors = [
        (
            source_io_error(std::io::Error::from_raw_os_error(libc::EIO))
                .context("Opening PipeWire output"),
            AudioFailureKind::Source,
        ),
        (
            anyhow!(NativeError::DecodeError("Output stream disconnected")),
            AudioFailureKind::Source,
        ),
        (
            anyhow!(NativeError::Unsupported("Processing failed")),
            AudioFailureKind::Source,
        ),
        (
            anyhow!("FFmpeg receive audio frame failed: invalid data"),
            AudioFailureKind::Other,
        ),
        (
            anyhow!(std::io::Error::from_raw_os_error(libc::EIO)),
            AudioFailureKind::Other,
        ),
        (
            reserve_pcm(&mut Vec::new(), usize::MAX, 2).unwrap_err(),
            AudioFailureKind::Other,
        ),
        (
            source_io_error(std::io::Error::from(std::io::ErrorKind::OutOfMemory)),
            AudioFailureKind::Other,
        ),
        (
            anyhow!(NativeError::IoError(std::io::Error::from(
                std::io::ErrorKind::OutOfMemory,
            ))),
            AudioFailureKind::Other,
        ),
        (
            anyhow!(NativeError::ResetRequired),
            AudioFailureKind::Source,
        ),
        (
            anyhow!(NativeError::IoError(std::io::Error::from(
                std::io::ErrorKind::Interrupted,
            ))),
            AudioFailureKind::Other,
        ),
        (
            source_io_error(std::io::Error::from_raw_os_error(libc::EINVAL)),
            AudioFailureKind::Other,
        ),
        (
            source_io_error(std::io::Error::from_raw_os_error(libc::EAGAIN)),
            AudioFailureKind::Other,
        ),
        (
            anyhow!(NativeError::IoError(std::io::Error::from(
                std::io::ErrorKind::UnexpectedEof,
            ))),
            AudioFailureKind::Source,
        ),
        (
            source_io_error(std::io::Error::from_raw_os_error(libc::EMFILE)),
            AudioFailureKind::Other,
        ),
    ];
    for (error, expected) in errors {
        let (mut worker, _commands, events, _shutdown) = opening_worker();
        load_prefix(&mut worker, file.path(), DecoderHint::Native, 71);
        worker.fail(error.context("Outer lifecycle context"));
        assert!(matches!(
            events.try_recv(),
            Ok(AudioEvent::Failed { generation: 71, kind, .. }) if kind == expected
        ));
        assert!(worker.opening.is_none());
        assert!(events.is_empty());
    }
}

#[test]
fn missing_file_opening_reports_a_source_failure_before_output_creation() {
    let directory = tempfile::tempdir().unwrap();
    let (mut worker, _commands, events, _shutdown) = opening_worker();
    load_prefix(
        &mut worker,
        &directory.path().join("missing.wav"),
        DecoderHint::Auto,
        72,
    );
    poll_after_file_intake(&mut worker);
    assert!(matches!(
        events.try_recv(),
        Ok(AudioEvent::Failed {
            generation: 72,
            kind: AudioFailureKind::Source,
            ..
        })
    ));
    assert!(worker.opening.is_none());
    assert!(worker.playback.is_none());
    assert!(events.is_empty());
}

#[test]
fn a_track_requiring_disabled_ffmpeg_reports_a_source_failure() {
    let file = crate::source::opening_prefix_file(0, true);
    let (mut worker, _commands, events, _shutdown) = opening_worker();
    load_prefix(&mut worker, file.path(), DecoderHint::Ffmpeg, 74);
    worker.ffmpeg_enabled = false;
    poll_after_file_intake(&mut worker);
    assert!(matches!(
        events.try_recv(),
        Ok(AudioEvent::Failed {
            generation: 74,
            kind: AudioFailureKind::Source,
            ..
        })
    ));
    assert!(worker.opening.is_none());
    assert!(worker.playback.is_none());
    assert!(events.is_empty());
}

#[test]
fn processing_and_output_failures_after_source_open_are_not_skippable() {
    let file = crate::source::opening_prefix_file(0, true);
    for output_failure in [false, true] {
        let (mut worker, _commands, events, _shutdown) = opening_worker();
        if output_failure {
            worker.device = Some("invalid-output-target".into());
        } else {
            worker.equalizer = Arc::new(EqualizerConfig {
                preamp_db: f64::NAN,
                ..Default::default()
            });
        }
        load_prefix(&mut worker, file.path(), DecoderHint::Native, 73);
        poll_after_file_intake(&mut worker);
        assert!(matches!(
            events.try_recv(),
            Ok(AudioEvent::Failed {
                generation: 73,
                kind: AudioFailureKind::Other,
                ..
            })
        ));
        assert!(worker.opening.is_none());
        assert!(worker.playback.is_none());
        assert!(events.is_empty());
    }
}

fn admitted_worker() -> (Worker, crate::AudioEngine) {
    let (worker, commands, events, shutdown) = opening_worker();
    let engine = crate::AudioEngine {
        commands,
        admission: Arc::clone(&worker.admission),
        command_wake: bounded(1).0,
        events: Some(events),
        pcm: Arc::clone(&worker.analyzer),
        worker: None,
        shutdown: parking_lot::Mutex::new(Some(shutdown)),
    };
    (worker, engine)
}

#[cfg(feature = "midi")]
fn midi_file() -> tempfile::NamedTempFile {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        file.path(),
        b"MThd\0\0\0\x06\0\0\0\x01\x01\xe0MTrk\0\0\0\x04\0\xff\x2f\0",
    )
    .unwrap();
    file
}

fn hold_file_intake(
    worker: &mut Worker,
    path: &std::path::Path,
    generation: u64,
) -> (crossbeam_channel::Sender<()>, Receiver<()>) {
    load_prefix(worker, path, DecoderHint::Auto, generation);
    let path = path.to_owned();
    let (entered, waiting) = bounded(0);
    let (release, wait) = bounded::<()>(0);
    let load = worker
        .file_loader
        .start(move |_| {
            // Hold a valid result across cancellation, as can happen if a
            // non-interruptible read or parse finishes just after retirement.
            let input = FileInput::read_path(&path, DecoderHint::Auto, None)?;
            let _ = entered.send(());
            let _ = wait.recv();
            Ok(input)
        })
        .unwrap();
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    let ready = load.ready().clone();
    worker.opening.as_mut().unwrap().input = OpeningInput::Loading(load);
    (release, ready)
}

#[test]
fn replenished_nonretiring_commands_do_not_starve_file_intake() {
    type SnapshotReply = Result<Option<crate::AudioRenderSnapshot>, String>;

    struct Replenish {
        commands: async_channel::Sender<QueuedAudioCommand>,
        receive: parking_lot::Mutex<Option<oneshot::Receiver<SnapshotReply>>>,
        queued: std::sync::atomic::AtomicUsize,
    }

    impl Replenish {
        fn queue(self: &Arc<Self>) {
            assert!(
                self.queued
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    < 4 * MAX_COMMANDS_PER_ROUND,
                "opening catch-up did not yield"
            );
            let (reply, mut receive) = oneshot::channel();
            let waker = futures::task::waker_ref(self);
            let mut context = std::task::Context::from_waker(&waker);
            assert!(receive.poll_unpin(&mut context).is_pending());
            *self.receive.lock() = Some(receive);
            self.commands
                .try_send(QueuedAudioCommand::test_unfenced(
                    AudioCommand::RenderSnapshot(reply),
                ))
                .unwrap();
        }
    }

    impl futures::task::ArcWake for Replenish {
        fn wake_by_ref(this: &Arc<Self>) {
            // Replenish synchronously on every reply, without thread timing
            // or ever allowing the worker's command inbox to become empty.
            this.queue();
        }
    }

    let file = crate::source::opening_prefix_file(1024, true);
    let (mut worker, commands, events, _shutdown) = opening_worker();
    load_prefix(&mut worker, file.path(), DecoderHint::Native, 73);
    let replenish = Arc::new(Replenish {
        commands,
        receive: parking_lot::Mutex::new(None),
        queued: std::sync::atomic::AtomicUsize::new(0),
    });
    replenish.queue();
    assert!(worker.control_round());
    assert!(worker.commands.has_ready());
    let queued = replenish.queued.load(std::sync::atomic::Ordering::Relaxed);
    assert!(worker.opening_round());
    assert_eq!(
        replenish.queued.load(std::sync::atomic::Ordering::Relaxed),
        queued + 1,
        "commands arriving during catch-up belong to the next round"
    );
    assert!(worker.commands.has_ready());
    let Some(OpeningInput::Loading(load)) = worker.opening.as_ref().map(|o| &o.input) else {
        panic!("replenished commands starved file intake");
    };
    expect_load_finished(load.ready());
    assert!(worker.control_round());
    assert!(worker.opening_round());
    assert!(worker.commands.has_ready());
    assert!(worker.opening.as_ref().unwrap().source.is_some());
    assert!(events.is_empty());
    // Break the receiver's registered-waker ownership cycle.
    replenish.receive.lock().take();
}

#[test]
fn opening_catch_up_executes_retiring_seek_barriers_before_file_intake() {
    let missing = tempfile::tempdir().unwrap();
    let replacement = crate::source::opening_prefix_file(1024, true);
    for replace in [false, true] {
        let (mut worker, commands, events, _shutdown) = opening_worker();
        load_prefix(
            &mut worker,
            &missing.path().join("superseded.wav"),
            DecoderHint::Native,
            73,
        );
        let retiring = if replace {
            AudioCommand::Load {
                path: replacement.path().to_owned(),
                range: None,
                decoder_hint: DecoderHint::Native,
                metadata: Arc::default(),
                generation: 74,
                start_seconds: 0.0,
                paused: true,
            }
        } else {
            AudioCommand::Stop
        };
        // The retiring command is the last dequeue, read ahead by the preceding seek.
        for _ in 0..MAX_COMMANDS_PER_ROUND / 2 - 1 {
            for command in [
                AudioCommand::Seek {
                    seconds: 0.0,
                    revision: MAX_COMMANDS_PER_ROUND as u64,
                },
                AudioCommand::Pause(true),
            ] {
                commands
                    .try_send(QueuedAudioCommand::test_unfenced(command))
                    .unwrap();
            }
        }
        commands
            .try_send(QueuedAudioCommand::test_unfenced(AudioCommand::Seek {
                seconds: 0.0,
                revision: MAX_COMMANDS_PER_ROUND as u64,
            }))
            .unwrap();
        commands
            .try_send(QueuedAudioCommand::test_unfenced(retiring))
            .unwrap();
        assert!(worker.opening_round());
        assert!(!worker.commands.has_ready());
        if replace {
            let opening = worker.opening.as_ref().unwrap();
            assert_eq!(opening.generation, 74);
            let OpeningInput::Loading(load) = &opening.input else {
                panic!("replacement must start its own file intake");
            };
            expect_load_finished(load.ready());
        } else {
            assert!(worker.opening.is_none());
        }
        assert!(events.is_empty(), "superseded work must not be opened");
    }
}

#[test]
fn stop_and_replacement_do_not_wait_for_old_file_intake() {
    if rivu_utils::test_support::run_in_subprocess(std::time::Duration::from_secs(10)) {
        return;
    }
    let file = crate::source::opening_prefix_file(0, true);
    let missing = tempfile::tempdir().unwrap();
    for stop_first in [false, true] {
        let (mut worker, mut engine) = admitted_worker();
        let (release, old_ready) = hold_file_intake(&mut worker, file.path(), 75);
        (engine.command_wake, worker.commands_ready) = bounded(1);
        engine.worker = Some(std::thread::spawn(move || worker.run()));

        if stop_first {
            let mut stop = engine.stop_request();
            let stopped = futures::executor::block_on(stop.wait(|event| {
                assert!(matches!(event, AudioEvent::DecoderStopped { .. }));
            }))
            .unwrap();
            assert_eq!(stopped.generation, 75);
            engine.restore_events(stop.into_events());
        }
        engine
            .send(AudioCommand::Load {
                path: missing.path().join("replacement.wav"),
                range: None,
                decoder_hint: DecoderHint::Native,
                metadata: Arc::default(),
                generation: 76,
                start_seconds: 0.0,
                paused: false,
            })
            .unwrap();
        let event = futures::executor::block_on(async {
            let event = engine.events.as_ref().unwrap().recv().fuse();
            let deadline = async_io::Timer::after(Duration::from_secs(5)).fuse();
            futures::pin_mut!(event, deadline);
            futures::select! {
                event = event => event.unwrap(),
                _ = deadline => panic!("replacement waited for the old file intake"),
            }
        });
        assert!(matches!(
            event,
            AudioEvent::Failed {
                generation: 76,
                kind: AudioFailureKind::Source,
                ..
            }
        ));
        assert_eq!(
            old_ready.try_recv(),
            Err(crossbeam_channel::TryRecvError::Empty)
        );

        drop(release);
        expect_load_finished(&old_ready);
        let mut stop = engine.stop_request();
        let stopped = futures::executor::block_on(stop.wait(|event| {
            assert!(matches!(event, AudioEvent::DecoderStopped { .. }));
        }))
        .unwrap();
        assert_eq!(stopped.generation, 76);
        engine.restore_events(stop.into_events());
    }
}

#[test]
fn retired_file_intakes_hold_their_slots_until_they_finish() {
    let file = crate::source::opening_prefix_file(0, true);
    let (mut worker, _commands, events, _shutdown) = opening_worker();
    let (first, first_ready) = hold_file_intake(&mut worker, file.path(), 75);
    let (second, second_ready) = hold_file_intake(&mut worker, file.path(), 76);
    let missing = tempfile::tempdir().unwrap();
    let path = missing.path().join("replacement.wav");
    load_prefix(&mut worker, &path, DecoderHint::Native, 77);
    worker.poll_opening();
    assert!(matches!(
        events.try_recv(),
        Ok(AudioEvent::Failed {
            generation: 77,
            kind: AudioFailureKind::Other,
            ..
        })
    ));
    assert!(worker.opening.is_none());

    drop(first);
    expect_load_finished(&first_ready);
    load_prefix(&mut worker, &path, DecoderHint::Native, 78);
    poll_after_file_intake(&mut worker);
    assert!(matches!(
        events.try_recv(),
        Ok(AudioEvent::Failed {
            generation: 78,
            kind: AudioFailureKind::Source,
            ..
        })
    ));
    assert_eq!(
        second_ready.try_recv(),
        Err(crossbeam_channel::TryRecvError::Empty)
    );
    drop(second);
    expect_load_finished(&second_ready);
    assert!(events.is_empty());
}

#[test]
fn file_intake_keeps_the_admitted_object_and_latest_seek() {
    use std::os::unix::fs::symlink;

    let (mut worker, _commands, events, _shutdown) = opening_worker();
    let file = crate::source::opening_prefix_file(1024, true);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("alias.mka");
    symlink(file.path(), &path).unwrap();
    let identity = crate::source_identity(file.as_file()).unwrap();
    load_prefix(&mut worker, &path, DecoderHint::Native, 79);
    worker.poll_opening();
    let opening = worker.opening.as_ref().unwrap();
    assert!(opening.source.is_none());
    assert_eq!(
        opening
            .opening_wait()
            .unwrap()
            .recv_timeout(Duration::from_secs(5)),
        Err(crossbeam_channel::RecvTimeoutError::Disconnected)
    );

    // Delete the alias, not its target: the queued result must hand off
    // the same descriptor, without reopening the original pathname.
    std::fs::remove_file(path).unwrap();
    let target = 1.0 / 8000.0;
    for (seconds, revision) in [(0.0, 1), (target, 2)] {
        worker.command(AudioCommand::Seek { seconds, revision });
    }
    // The seek can reach the selected packet in its first decode round.
    // Keep the source here rather than committing to a real audio device.
    let opening = worker.opening.as_mut().unwrap();
    let mut opened = false;
    for _ in 0..64 {
        if opening.poll(65_536, false, &worker.file_loader).unwrap() {
            opened = true;
            break;
        }
    }
    assert!(opened, "finite fixture must finish opening");
    let source = opening.source.as_mut().unwrap();
    assert_eq!(source.identity(), identity);
    let mut budget = crate::source::DECODE_WORK_BUDGET;
    let crate::source::DecodeStep::Frames(span) =
        source.next_frames_with_budget(&mut budget).unwrap()
    else {
        panic!("deferred seek must retain the selected PCM");
    };
    assert!((span.media_start - target).abs() < 1e-9);
    assert_eq!(span.samples, [-0.5]);
    assert_eq!(opening.start, target);
    assert!(opening.pending_seek.is_none());
    assert_eq!(worker.seek_revision, 2);
    assert!(events.is_empty());
}

#[cfg(feature = "midi")]
#[test]
fn stop_acknowledges_a_midi_open_before_the_shared_bank_has_loaded() {
    if rivu_utils::test_support::run_in_subprocess(std::time::Duration::from_secs(10)) {
        return;
    }
    let file = midi_file();
    let (source, release) = Source::stalled_midi_for_test(file.path());
    let bank_ready = source.opening_wait().unwrap().clone();
    let (mut worker, mut engine) = admitted_worker();
    load_prefix(&mut worker, file.path(), DecoderHint::Auto, 75);
    worker.opening.as_mut().unwrap().source = Some(source);
    worker.poll_opening();
    assert!(worker.opening.is_some());

    (engine.command_wake, worker.commands_ready) = bounded(1);
    engine.worker = Some(std::thread::spawn(move || worker.run()));
    let mut stop = engine.stop_request();
    let mut events = Vec::new();
    let stopped = futures::executor::block_on(stop.wait(|event| events.push(event))).unwrap();
    assert_eq!(stopped.generation, 75);
    assert!(matches!(
        events.as_slice(),
        [AudioEvent::DecoderStopped { .. }]
    ));
    engine.restore_events(stop.into_events());

    // Completion no longer has a source to open or a failure to publish.
    assert_eq!(
        bank_ready.try_recv(),
        Err(crossbeam_channel::TryRecvError::Empty)
    );
    release.send(()).unwrap();
    assert_eq!(
        bank_ready.recv_timeout(Duration::from_secs(2)),
        Err(crossbeam_channel::RecvTimeoutError::Disconnected)
    );
    let mut stop = engine.stop_request();
    let stopped = futures::executor::block_on(stop.wait(|event| {
        assert!(matches!(event, AudioEvent::DecoderStopped { .. }));
    }))
    .unwrap();
    assert_eq!(stopped.generation, 75);
    engine.restore_events(stop.into_events());
}

#[test]
fn unchanged_engine_settings_preserve_pcm_identity_and_partial_analysis() {
    use rivu_analysis::{
        AnalysisEngine, AnalysisFrame, AnalysisSettings, DisplayDemand, VisualizerDemand,
    };
    let (mut worker, engine) = admitted_worker();
    let file = crate::playback::tests::pcm();
    let (playback, _render) = crate::playback::tests::test_playback_selected(file.path(), None);
    worker.playback = Some(playback);
    let pcm = Arc::clone(&engine.pcm);
    pcm.reset(
        48_000,
        &[crate::Channel::FrontLeft, crate::Channel::FrontRight],
    );
    pcm.set_enabled(true);
    worker.refresh_pcm();
    let settings = AnalysisSettings {
        fft_size: 512,
        ..AnalysisSettings::from(&rivu_format::config::Config::default())
    };
    let demand = DisplayDemand {
        enabled: true,
        spectrum: true,
        visualizer: VisualizerDemand {
            stereo_density: true,
            ..Default::default()
        },
    };
    let mut analysis = AnalysisEngine::new(settings);
    let mut frame = AnalysisFrame::default();
    let before = pcm.state();
    analysis.configure(settings, demand, before, 1, &mut frame);
    let mut producer = pcm.audio_producer();
    producer.push(0, &[0.25; 512]);
    let window = pcm.window();
    let block = window.block(window.sequence()).unwrap();
    let first = block.header();
    assert_eq!(block.len(), 256);
    assert!(analysis.ingest(
        first,
        (0..block.len()).map(|index| [block.sample(index, 0), block.sample(index, 1)]),
        &mut frame,
    ));
    analysis.request_frame();
    assert!(!analysis.publish(&mut frame, Instant::now()));
    for command in [
        AudioCommand::VisualizationEnabled(true),
        AudioCommand::VisualizationSignal(rivu_format::config::VisualizationSignal::After),
        AudioCommand::OutputSettings {
            request: 1,
            device: None,
            auto_mix: true,
        },
    ] {
        engine.send(command).unwrap();
        assert_eq!(pcm.state(), before);
    }
    assert!(worker.control_round());
    assert_eq!(pcm.state(), before);
    assert!(engine.events.as_ref().unwrap().is_empty());
    let settings = AnalysisSettings {
        fps: 30,
        ..settings
    };
    analysis.configure(settings, demand, pcm.state(), 1, &mut frame);
    producer.push(256, &[0.75; 512]);
    let block = window.block(window.sequence()).unwrap();
    assert_eq!(block.len(), 512);
    let mut tail = block.header();
    tail.start_frame += 256;
    tail.output_frame += 256;
    tail.gap = false;
    assert!(analysis.ingest(
        tail,
        (256..block.len()).map(|index| [block.sample(index, 0), block.sample(index, 1)]),
        &mut frame,
    ));
    analysis.request_frame();
    assert!(analysis.publish(&mut frame, Instant::now()));
    assert!((frame.rms_left - 0.3125_f32.sqrt()).abs() < 1e-6);
    let mut uninterrupted = AnalysisEngine::new(settings);
    let mut reference = AnalysisFrame::default();
    uninterrupted.configure(settings, demand, before, 1, &mut reference);
    assert!(uninterrupted.ingest(
        first,
        (0..512).map(|index| if index < 256 { [0.25; 2] } else { [0.75; 2] }),
        &mut reference,
    ));
    uninterrupted.request_frame();
    assert!(uninterrupted.publish(&mut reference, Instant::now()));
    assert_eq!(frame.spectrum_db, reference.spectrum_db);
    assert_eq!(&*frame.visualizer.density, &*reference.visualizer.density);

    engine
        .send(AudioCommand::VisualizationSignal(
            rivu_format::config::VisualizationSignal::Before,
        ))
        .unwrap();
    assert_ne!(pcm.state().intent, pcm.state().applied_intent);
    analysis.configure(settings, demand, pcm.state(), 1, &mut frame);
    assert!(!analysis.ingest(first, (0..512).map(|_| [1.0; 2]), &mut frame));
    assert!(worker.control_round());
    assert_eq!(pcm.state().intent, pcm.state().applied_intent);
    assert!(pcm.state().epoch > before.epoch);

    // A rejected real target still revokes old PCM and retires playback.
    producer.push(512, &[0.5; 512]);
    let retired = window.block(window.sequence()).unwrap().header();
    engine
        .send(AudioCommand::OutputSettings {
            request: 2,
            device: Some("invalid-playing-target".into()),
            auto_mix: true,
        })
        .unwrap();
    assert!(!pcm.state().accepts(retired));
    assert!(worker.control_round());
    assert!(worker.playback.is_none());
    assert!(!pcm.state().active);
    assert_eq!(pcm.state().intent, pcm.state().applied_intent);
    assert_eq!(worker.device.as_deref(), Some("invalid-playing-target"));
    assert!(matches!(
        std::iter::from_fn(|| engine.events.as_ref().unwrap().try_recv().ok())
            .find(|event| !matches!(event, AudioEvent::OutputDiagnostics(_))),
        Some(AudioEvent::Failed {
            generation: 1,
            kind: AudioFailureKind::Other,
            ..
        })
    ));
}

#[test]
fn queued_settings_settle_only_their_admitted_intent_including_failed_targets() {
    use rivu_format::config::VisualizationSignal::{After, Before};
    for auto_mix in [true, false] {
        let (mut worker, engine) = admitted_worker();
        let output = |request, target: Option<&str>, auto_mix| AudioCommand::OutputSettings {
            request,
            device: target.map(str::to_owned),
            auto_mix,
        };
        let commands = [
            (AudioCommand::VisualizationEnabled(true), false),
            (AudioCommand::VisualizationEnabled(false), true),
            (AudioCommand::VisualizationEnabled(false), false),
            (AudioCommand::VisualizationEnabled(true), true),
            (AudioCommand::VisualizationSignal(After), false),
            (AudioCommand::VisualizationSignal(Before), true),
            (AudioCommand::VisualizationSignal(Before), false),
            (AudioCommand::VisualizationSignal(After), true),
            (output(0, None, true), false),
            (output(0, None, false), true),
            (output(0, None, false), false),
            (output(0, None, true), true),
            (output(1, Some("invalid-admitted-target-a"), auto_mix), true),
            (
                output(2, Some("invalid-admitted-target-a"), auto_mix),
                false,
            ),
            (output(3, Some("invalid-admitted-target-b"), auto_mix), true),
        ];
        let fences: Vec<_> = commands.iter().map(|(_, fence)| *fence).collect();
        for (command, _) in commands {
            engine.send(command).unwrap();
        }
        assert_eq!(engine.pcm.state().intent, 8);
        let mut applied = 0;
        let events = engine.events.as_ref().unwrap();
        let mut failures = [
            (1, "invalid-admitted-target-a"),
            (2, "invalid-admitted-target-a"),
            (3, "invalid-admitted-target-b"),
        ]
        .into_iter();
        for fence in fences {
            let mut remaining = 1;
            let command = worker.commands.try_recv_round(&mut remaining).unwrap();
            let count = std::mem::take(&mut worker.commands.admitted_intents) as u64;
            assert_eq!(count, u64::from(fence));
            worker.analyzer.apply_audio_intents(count);
            let invalid_target = matches!(
                &command,
                AudioCommand::OutputSettings {
                    device: Some(_),
                    ..
                }
            );
            assert!(worker.command(command));
            if invalid_target {
                let (request, target) = failures.next().unwrap();
                assert!(
                    matches!(events.try_recv(), Ok(AudioEvent::OutputSettingsFailed {
                request: failed, device: Some(device), ..
            }) if failed == request && device == target)
                );
                assert_eq!(worker.device.as_deref(), Some(target));
                assert_eq!(worker.pipewire_auto_mix, auto_mix);
                assert!(worker.playback.is_none());
            }
            applied += count;
            // An unchanged command ahead of later changes must not settle them.
            assert_eq!(engine.pcm.state().applied_intent, applied);
            assert_eq!(engine.pcm.state().intent, 8);
        }
        assert!(failures.next().is_none());
        assert!(events.is_empty());
    }
}

#[test]
fn rejected_queue_admission_does_not_remember_settings_or_reserve_fences() {
    use rivu_format::config::VisualizationSignal::Before;
    for closed in [false, true] {
        let (mut worker, mut engine) = admitted_worker();
        let original = if closed {
            let (send, receive) = async_channel::bounded(1);
            drop(receive);
            Some(engine.replace_commands(send))
        } else {
            for _ in 0..MAX_COMMANDS_PER_ROUND {
                engine.send(AudioCommand::Volume(0.5)).unwrap();
            }
            None
        };
        let before = engine.pcm.state();
        let commands = || {
            [
                AudioCommand::VisualizationEnabled(false),
                AudioCommand::VisualizationSignal(Before),
                AudioCommand::OutputSettings {
                    request: 1,
                    device: Some("invalid-rejected-target".into()),
                    auto_mix: false,
                },
            ]
        };
        for command in commands() {
            engine.send(command).unwrap_err();
            assert_eq!(engine.pcm.state(), before);
        }
        if let Some(original) = original {
            engine.replace_commands(original);
        } else {
            assert!(worker.control_round());
        }
        for (index, command) in commands().into_iter().enumerate() {
            engine.send(command).unwrap();
            assert_eq!(engine.pcm.state().intent, before.intent + index as u64 + 1);
        }
        for command in commands() {
            engine.send(command).unwrap();
        }
        assert_eq!(engine.pcm.state().intent, before.intent + 3);
        assert!(worker.control_round());
        assert_eq!(engine.pcm.state().applied_intent, before.intent + 3);
        assert_eq!(worker.device.as_deref(), Some("invalid-rejected-target"));
        assert!(!worker.pipewire_auto_mix);
    }
}

#[test]
fn coalesced_seeks_settle_every_admitted_pcm_intent() {
    let (mut worker, engine) = admitted_worker();
    let file = crate::playback::tests::pcm();
    worker.command(AudioCommand::Load {
        path: file.path().to_owned(),
        range: None,
        decoder_hint: DecoderHint::Native,
        metadata: Arc::default(),
        generation: 41,
        start_seconds: 0.0,
        paused: true,
    });
    let before = engine.pcm.state();
    let count = MAX_COMMANDS_PER_ROUND as u64;
    for revision in 1..=count {
        engine
            .send(AudioCommand::Seek {
                seconds: revision as f64 / 1000.0,
                revision,
            })
            .unwrap();
    }
    assert_ne!(engine.pcm.state().intent, engine.pcm.state().applied_intent);
    assert!(worker.control_round());
    assert_eq!(engine.pcm.state().epoch, before.epoch + 2);
    assert_eq!(engine.pcm.state().intent, before.intent + count);
    assert_eq!(engine.pcm.state().applied_intent, before.intent + count);
    assert_eq!(
        worker.opening.as_ref().unwrap().pending_seek,
        Some((count as f64 / 1000.0, count))
    );
}

#[test]
fn seek_read_ahead_barrier_keeps_its_fence_pending_until_execution() {
    let (mut worker, engine) = admitted_worker();
    for revision in 1..MAX_COMMANDS_PER_ROUND as u64 {
        engine
            .send(AudioCommand::Seek {
                seconds: revision as f64,
                revision,
            })
            .unwrap();
    }
    engine.send(AudioCommand::Pause(true)).unwrap();
    assert_eq!(engine.pcm.state().intent, MAX_COMMANDS_PER_ROUND as u64);
    let mut remaining = MAX_COMMANDS_PER_ROUND;
    let seek = worker.commands.try_recv_round(&mut remaining).unwrap();
    worker
        .analyzer
        .apply_audio_intents(std::mem::take(&mut worker.commands.admitted_intents) as u64);
    assert!(worker.command(seek));
    assert_eq!(
        engine.pcm.state().applied_intent,
        MAX_COMMANDS_PER_ROUND as u64 - 1
    );
    assert!(worker.commands.has_ready());
    assert_eq!(remaining, 0);
    assert!(worker.control_commands(remaining));
    assert_eq!(
        engine.pcm.state().applied_intent,
        MAX_COMMANDS_PER_ROUND as u64
    );
    assert!(!worker.commands.has_ready());
}

fn opening_worker() -> (
    Worker,
    async_channel::Sender<QueuedAudioCommand>,
    async_channel::Receiver<AudioEvent>,
    AudioShutdown,
) {
    let (send, commands) = async_channel::bounded(MAX_COMMANDS_PER_ROUND);
    let (_wake, commands_ready) = bounded(1);
    let (events, receive) = async_channel::bounded(16);
    let (stop, shutdown) = shutdown_channel();
    let analyzer = Arc::new(PcmControl::new().unwrap());
    let worker = Worker::new(
        commands,
        Arc::default(),
        commands_ready,
        events,
        shutdown,
        analyzer,
        65536,
    );
    (worker, send, receive, stop)
}

fn opening_hints() -> Vec<DecoderHint> {
    #[cfg(feature = "ffmpeg")]
    {
        vec![DecoderHint::Native, DecoderHint::Ffmpeg]
    }
    #[cfg(not(feature = "ffmpeg"))]
    {
        vec![DecoderHint::Native]
    }
}

#[test]
fn graph_audition_rejects_same_format_source_replacement_before_open() {
    use rivu_format::config::processing_graph::{GraphPort, ProcessingGraph};
    for hint in opening_hints() {
        let original = crate::source::opening_prefix_file(0, true);
        let replacement = crate::source::opening_prefix_file(0, true);
        let expected_identity = crate::source_identity(original.as_file()).unwrap();
        let runner = GraphRunner::compile(
            &ProcessingGraph::default(),
            GraphPort { node: 2, port: 0 },
            8_000,
            1,
        )
        .unwrap();
        let (mut worker, _commands, events, _shutdown) = opening_worker();
        worker.ffmpeg_enabled = hint == DecoderHint::Ffmpeg;
        worker.command(AudioCommand::GraphAudition {
            path: original.path().to_owned(),
            pcm: None,
            expected_identity,
            range: None,
            decoder_hint: hint,
            source_info: None,
            metadata: Arc::default(),
            generation: 91,
            start_seconds: 0.0,
            paused: true,
            listened_seconds: 0.0,
            runner: Box::new(runner),
        });
        std::fs::rename(replacement.path(), original.path()).unwrap();
        let opened = Source::open(original.path(), 65536, hint, worker.ffmpeg_enabled).unwrap();
        assert_eq!(opened.info().sample_rate, 8_000);
        assert_eq!(opened.info().channels, 1);
        assert_ne!(opened.identity(), expected_identity);
        poll_after_file_intake(&mut worker);
        assert!(worker.opening.is_none());
        assert!(worker.playback.is_none());
        let event = events.try_recv().unwrap();
        assert!(matches!(
            event,
            AudioEvent::Failed {
                generation: 91,
                kind: AudioFailureKind::Other,
                ..
            }
        ));
        assert!(events.is_empty());
    }
}
#[test]
fn hybrid_pcm_keeps_captured_render_identity() {
    use rivu_format::config::processing_graph::{GraphPort, ProcessingGraph};
    let original = crate::source::opening_prefix_file(0, true);
    let opened = Source::open(original.path(), 65536, DecoderHint::Native, false).unwrap();
    let admitted = opened.identity();
    let mut builder = crate::PcmBuilder::new(
        8000,
        Arc::from([crate::Channel::FrontCenter]),
        crate::PcmBudget::new(128 * 1024),
    )
    .unwrap();
    builder.push(&[0.25; 800]).unwrap();
    let pcm = builder.finish().unwrap();
    let identity = pcm.identity();
    let (mut worker, _commands, _events, _shutdown) = opening_worker();
    worker.command(AudioCommand::GraphAudition {
        path: original.path().to_owned(),
        pcm: Some(pcm.clone()),
        expected_identity: admitted,
        range: None,
        decoder_hint: DecoderHint::Native,
        source_info: Some(opened.info().clone()),
        metadata: Arc::default(),
        generation: 93,
        start_seconds: 0.0,
        paused: true,
        listened_seconds: 0.0,
        runner: Box::new(
            GraphRunner::compile(
                &ProcessingGraph::default(),
                GraphPort { node: 2, port: 0 },
                8000,
                1,
            )
            .unwrap(),
        ),
    });
    let opening = worker.opening.as_mut().unwrap();
    assert!(opening.poll(65536, false, &worker.file_loader,).unwrap());
    let source = opening.source.as_ref().unwrap();
    assert_ne!(source.identity(), admitted);
    assert_eq!(source.identity(), identity);
    let mut snapshot = crate::AudioRenderSnapshot::original(
        original.path().to_owned(),
        None,
        DecoderHint::Native,
        rivu_format::config::VisualizationSignal::Before,
        Arc::default(),
    );
    snapshot.expected_identity = Some(source.identity());
    snapshot.pcm = Some(pcm);
    let mut samples = Vec::new();
    crate::render_stream(
        &snapshot,
        1,
        false,
        &std::sync::atomic::AtomicBool::new(false),
        |event| {
            match event {
                crate::RenderEvent::Start(format) => {
                    assert_eq!(format.source_identity, identity)
                }
                crate::RenderEvent::Pcm { samples: block, .. } => samples.extend_from_slice(block),
                crate::RenderEvent::Complete { frames, .. } => assert_eq!(frames, 800),
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(samples, vec![0.25; 800]);
}

#[test]
fn memory_audition_opening_never_opens_original_path_or_applies_range_twice() {
    let directory = tempfile::tempdir().unwrap();
    let budget = super::super::PcmBudget::new(128 * 1024);
    let mut builder = super::super::PcmBuilder::new(
        8000,
        Arc::from([crate::Channel::FrontCenter]),
        Arc::clone(&budget),
    )
    .unwrap();
    let samples: Vec<_> = (0..800).map(|frame| frame as f32).collect();
    builder.push(&samples).unwrap();
    let (mut worker, _commands, _events, _shutdown) = opening_worker();
    worker.command(AudioCommand::Audition {
        path: directory.path().join("metadata-only.wav"),
        pcm: Some(builder.finish().unwrap()),
        range: Some(super::super::PlaybackRange {
            start_seconds: 10.0,
            end_seconds: Some(10.1),
        }),
        decoder_hint: DecoderHint::Ffmpeg,
        source_info: None,
        metadata: Arc::default(),
        generation: 92,
        start_seconds: 0.025,
        paused: true,
        listened_seconds: 2.0,
    });
    let opening = worker.opening.as_mut().unwrap();
    assert!(!opening.uses_ffmpeg());
    assert!(opening.poll(65536, false, &worker.file_loader,).unwrap());
    assert!(!opening.uses_ffmpeg());
    assert!(opening.poll(65536, false, &worker.file_loader,).unwrap());
    let source = opening.source.as_mut().unwrap();
    assert_eq!(source.info().sample_rate, 8000);
    assert_eq!(source.info().channels, 1);
    assert_eq!(source.info().duration, Some(0.1));
    let mut work = crate::source::DECODE_WORK_BUDGET;
    let crate::source::DecodeStep::Frames(span) =
        source.next_frames_with_budget(&mut work).unwrap()
    else {
        panic!("memory audition must retain its primed samples");
    };
    assert_eq!(span.samples, &samples[200..]);
    assert_eq!(span.media_start, 0.025);
    assert!(budget.used_bytes() > 0);
    worker.command(AudioCommand::Stop);
    assert!(worker.opening.is_none());
    assert_eq!(budget.used_bytes(), 0);
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
}

fn load_prefix(worker: &mut Worker, path: &std::path::Path, hint: DecoderHint, generation: u64) {
    worker.ffmpeg_enabled = hint == DecoderHint::Ffmpeg;
    worker.command(AudioCommand::Load {
        path: path.to_owned(),
        range: None,
        decoder_hint: hint,
        metadata: Arc::default(),
        generation,
        start_seconds: 0.0,
        paused: false,
    });
}

fn assert_opening_seek_tail(worker: &mut Worker, hint: DecoderHint, target: f64, paused: bool) {
    use crate::source::{DECODE_WORK_BUDGET, DecodeStep};
    worker.command(AudioCommand::Seek {
        seconds: target,
        revision: 0,
    });
    let opening = worker.opening.as_mut().expect("seek must retain opening");
    assert_eq!(opening.start, target);
    assert_eq!(opening.paused, paused);
    assert!(
        (0..64).any(|_| opening
            .poll(65_536, hint == DecoderHint::Ffmpeg, &worker.file_loader)
            .unwrap()),
        "{hint:?}: finite prefix did not finish opening"
    );
    let source = opening.source.as_mut().unwrap();
    let mut budget = DECODE_WORK_BUDGET;
    let DecodeStep::Frames(span) = source.next_frames_with_budget(&mut budget).unwrap() else {
        panic!("{hint:?}: primed seek must retain its first span");
    };
    assert!((span.media_start - target).abs() < 1e-9);
    assert_eq!(span.samples, [-0.5]);
    for _ in 0..64 {
        let mut budget = DECODE_WORK_BUDGET;
        match source.next_frames_with_budget(&mut budget).unwrap() {
            DecodeStep::Yield => (),
            DecodeStep::Eof => return,
            DecodeStep::Frames(_) => panic!("{hint:?}: unexpected PCM after final sample"),
        }
    }
    panic!("{hint:?}: finite prefix never reached EOF");
}
#[test]
fn rejected_seeks_preserve_opening_before_and_after_source_creation() {
    for hint in opening_hints() {
        let file = crate::source::opening_prefix_file(1024, true);
        let (mut worker, _commands, events, _shutdown) = opening_worker();
        load_prefix(&mut worker, file.path(), hint, 41);
        worker.command(AudioCommand::Pause(true));
        for create_source in [false, true] {
            if create_source {
                poll_after_file_intake(&mut worker);
            }
            for target in [f64::NAN, f64::INFINITY, -1.0, 1e300, i64::MAX as f64] {
                worker.command(AudioCommand::Seek {
                    seconds: target,
                    revision: 0,
                });
                let opening = worker
                    .opening
                    .as_ref()
                    .expect("rejection must retain opening");
                assert_eq!(opening.start, 0.0);
                assert!(opening.paused);
                assert_eq!(opening.source.is_some(), create_source);
                assert!(matches!(
                    events.try_recv(),
                    Ok(AudioEvent::SeekRejected { revision: 0, snapshot, message })
                        if snapshot.generation == 41
                            && snapshot.position_seconds == 0.0
                            && snapshot.listened_seconds == 0.0
                            && !message.is_empty()
                ));
                assert!(events.is_empty());
            }
        }
        assert_opening_seek_tail(&mut worker, hint, 1.0 / 8_000.0, true);
        assert!(events.is_empty());
    }
}

#[test]
fn backend_seek_rejection_during_opening_reports_original_snapshot() {
    for hint in opening_hints() {
        for create_source in [false, true] {
            let file = crate::source::opening_prefix_file(1024, true);
            let (mut worker, _commands, events, _shutdown) = opening_worker();
            load_prefix(&mut worker, file.path(), hint, 41);
            worker.command(AudioCommand::Pause(true));
            if create_source {
                poll_after_file_intake(&mut worker);
            }
            worker.command(AudioCommand::Seek {
                seconds: 1e16,
                revision: 19,
            });
            if !create_source {
                assert!(events.is_empty());
                assert_eq!(worker.opening.as_ref().unwrap().start, 0.0);
                poll_after_file_intake(&mut worker);
            }
            let opening = worker
                .opening
                .as_ref()
                .expect("backend rejection is nonfatal");
            assert_eq!(opening.start, 0.0);
            assert!(opening.paused);
            assert!(opening.source.is_some());
            assert!(opening.pending_seek.is_none());
            assert!(matches!(
                events.try_recv(),
                Ok(AudioEvent::SeekRejected { revision: 19, snapshot, message })
                    if snapshot.generation == 41
                        && snapshot.position_seconds == 0.0
                        && snapshot.listened_seconds == 0.0
                        && !message.is_empty()
            ));
            assert!(events.is_empty());
        }
    }
}

#[test]
fn seek_without_playback_reports_terminal_failure_from_last_source() {
    let (mut worker, _commands, events, _shutdown) = opening_worker();
    let file = crate::playback::tests::pcm();
    load_prefix(&mut worker, file.path(), DecoderHint::Native, 41);
    worker.command(AudioCommand::Stop);
    worker.command(AudioCommand::Seek {
        seconds: 0.5,
        revision: 1,
    });
    assert!(matches!(
        events.try_recv(),
        Ok(AudioEvent::Failed { generation: 41, message, .. })
            if message.contains("no active playback")
    ));
}

fn file_load(path: &std::path::Path, generation: u64) -> AudioCommand {
    AudioCommand::Load {
        path: path.to_owned(),
        range: None,
        decoder_hint: DecoderHint::Native,
        metadata: Arc::default(),
        generation,
        start_seconds: 0.0,
        paused: false,
    }
}

fn drained_worker(path: &std::path::Path) -> (Worker, crate::AudioEngine) {
    let (mut worker, engine) = admitted_worker();
    engine.send(file_load(path, 1)).unwrap();
    assert!(worker.control_round());
    // Use the deterministic device clock rather than a physical output.
    let (mut playback, mut render) = crate::playback::tests::test_playback_selected(path, None);
    for block in 0..102 {
        playback.fill().unwrap();
        render(&mut [0.0; 160], block * 20);
    }
    assert!(playback.finished());
    worker.opening = None;
    worker.playback = Some(playback);
    (worker, engine)
}

#[test]
fn queued_replacement_preserves_preceding_seek_on_drained_source() {
    let file = crate::playback::tests::pcm();
    let (mut worker, engine) = drained_worker(file.path());
    engine
        .send(AudioCommand::Seek {
            seconds: 1e16,
            revision: 7,
        })
        .unwrap();
    engine.send(file_load(file.path(), 2)).unwrap();
    worker.finish_traversal();
    assert!(worker.control_round());

    let events = engine.events.as_ref().unwrap();
    assert!(matches!(
        events.try_recv(),
        Ok(AudioEvent::SeekRejected { revision: 7, snapshot, .. }) if snapshot.generation == 1
    ));
    assert!(matches!(
        events.try_recv(),
        Ok(AudioEvent::OutputDiagnostics(_))
    ));
    assert!(events.is_empty());
    assert_eq!(worker.opening.as_ref().unwrap().generation, 2);
}

#[test]
fn seek_and_drained_eof_share_admission_before_terminal_delivery() {
    let file = crate::playback::tests::pcm();
    let (mut worker, engine) = drained_worker(file.path());
    let events = engine.events.as_ref().unwrap();

    // Seek enters the FIFO after drain detection but before close. Only
    // the still-live decoder can reject this backend-specific timebase.
    engine
        .send(AudioCommand::Seek {
            seconds: 1e16,
            revision: 7,
        })
        .unwrap();
    worker.finish_traversal();
    assert!(events.is_empty());
    assert!(worker.control_round());
    assert!(matches!(
        events.try_recv(),
        Ok(AudioEvent::SeekRejected { revision: 7, .. })
    ));
    worker.finish_traversal();

    // EOF has now won, but Core hasn't read the event. A request must
    // fail at admission without reserving a PCM fence or changing position.
    let seek = || AudioCommand::Seek {
        seconds: 0.5,
        revision: 8,
    };
    let intent = engine.pcm.state().intent;
    assert!(
        engine
            .send(seek())
            .unwrap_err()
            .to_string()
            .contains("ended")
    );
    assert_eq!(engine.pcm.state().intent, intent);
    assert!(worker.playback.is_none());
    assert!(matches!(
        events.try_recv(),
        Ok(AudioEvent::OutputDiagnostics(_))
    ));
    assert!(matches!(
        events.try_recv(),
        Ok(AudioEvent::Progress {
            generation: 1,
            seek_revision: 7,
            position_seconds: 2.0,
            listened_seconds: 2.0,
        })
    ));
    assert!(matches!(
        events.try_recv(),
        Ok(AudioEvent::Ended { generation: 1, .. })
    ));
    assert!(events.is_empty());

    // The next selected occurrence can be sought even while opening.
    engine.send(file_load(file.path(), 2)).unwrap();
    engine.send(seek()).unwrap();
    assert!(worker.control_round());
    let opening = worker.opening.as_ref().unwrap();
    assert_eq!(opening.generation, 2);
    assert_eq!(opening.pending_seek, Some((0.5, 8)));
}

#[test]
fn rejected_seeks_preserve_paused_playback_and_queued_pcm() {
    let file = crate::playback::tests::pcm();
    let (mut playback, mut render) =
        crate::playback::tests::test_playback_selected(file.path(), None);
    playback.fill().unwrap();
    playback.pause(true);
    let (mut worker, _commands, events, _shutdown) = opening_worker();
    worker.playback = Some(playback);
    let before = worker.playback.as_ref().unwrap().position();
    for target in [f64::NAN, f64::INFINITY, -1.0, 1e300, i64::MAX as f64, 1e16] {
        worker.command(AudioCommand::Seek {
            seconds: target,
            revision: 0,
        });
        let playback = worker
            .playback
            .as_ref()
            .expect("rejection must retain playback");
        assert!(playback.paused());
        assert_eq!(playback.position(), before);
        assert_eq!(playback.heard(), 0.0);
        assert!(matches!(
            events.try_recv(),
            Ok(AudioEvent::SeekRejected { revision: 0, snapshot, message })
                if snapshot.generation == 1
                    && snapshot.position_seconds == before
                    && snapshot.listened_seconds == 0.0
                    && !message.is_empty()
        ));
        assert!(events.is_empty());
    }
    worker.command(AudioCommand::Pause(false));
    let mut samples = [0.0; 73];
    render(&mut samples, 0);
    for (index, actual) in samples.iter().enumerate() {
        assert!((*actual - index as f32 / 32768.0).abs() < 1e-6);
    }
}

#[test]
fn paused_progress_reports_new_seek_identity_even_when_rejection_keeps_counters() {
    for rejected in [false, true] {
        let file = crate::playback::tests::pcm();
        let (mut playback, _render) =
            crate::playback::tests::test_playback_selected(file.path(), None);
        playback.pause(true);
        let (mut worker, _commands, events, _shutdown) = opening_worker();
        worker.playback = Some(playback);
        if rejected {
            worker.last_progress = Some((1, 0, 0.0, 0.0));
            worker.command(AudioCommand::Seek {
                seconds: 1e16,
                revision: 19,
            });
            assert!(matches!(
                events.try_recv(),
                Ok(AudioEvent::SeekRejected { revision: 19, .. })
            ));
        }
        // The fixture has a closed command wake channel: run publishes its
        // paused snapshot, then retires without a timer or platform device.
        worker.run();
        let expected_revision = if rejected { 19 } else { 0 };
        assert!(matches!(
            events.try_recv(),
            Ok(AudioEvent::Progress {
                generation: 1,
                seek_revision,
                position_seconds: 0.0,
                listened_seconds: 0.0,
            }) if seek_revision == expected_revision
        ));
        let mut final_output = None;
        while let Ok(event) = events.try_recv() {
            let AudioEvent::OutputDiagnostics(state) = event else {
                panic!("unexpected playback event: {event:?}");
            };
            assert_eq!(state.source_generation, 1);
            assert_eq!(state.metrics.missing_frames, 0);
            final_output = Some(state);
        }
        assert!(!final_output.expect("retired output snapshot").active);
    }
}

#[test]
fn decoder_seek_execution_failure_stops_opening_and_playback() {
    for during_opening in [true, false] {
        // The advertised final sample is absent: this target is representable,
        // but the real native FLAC demuxer cannot execute the seek.
        let file = crate::source::tests::constant_flac_file(96_000, 11);
        let (mut worker, _commands, events, _shutdown) = opening_worker();
        if during_opening {
            load_prefix(&mut worker, file.path(), DecoderHint::Native, 41);
            worker.opening.as_mut().unwrap().source =
                Some(Source::open(file.path(), 65_536, DecoderHint::Native, false).unwrap());
        } else {
            let (playback, _render) =
                crate::playback::tests::test_playback_selected(file.path(), None);
            worker.playback = Some(playback);
        }
        worker.command(AudioCommand::Seek {
            seconds: 12.0,
            revision: 0,
        });
        assert!(worker.opening.is_none());
        assert!(worker.playback.is_none());
        assert!(matches!(
            std::iter::from_fn(|| events.try_recv().ok())
                .find(|event| !matches!(event, AudioEvent::OutputDiagnostics(_))),
            Some(AudioEvent::Failed {
                kind: AudioFailureKind::Source,
                ..
            })
        ));
        assert!(events.is_empty());
    }
}

#[test]
fn seeking_during_opening_changes_the_first_published_pcm() {
    for hint in opening_hints() {
        let file = crate::source::opening_prefix_file(1024, true);
        let (mut worker, _commands, events, _shutdown) = opening_worker();
        load_prefix(&mut worker, file.path(), hint, 41);
        poll_after_file_intake(&mut worker);
        assert!(events.is_empty());
        assert_opening_seek_tail(&mut worker, hint, 1.0 / 8_000.0, false);
        assert!(events.is_empty());
    }
}

#[test]
fn paused_opening_retains_metadata_and_rejects_retired_generation_updates() {
    let file = crate::source::opening_prefix_file(1024, true);
    let (mut worker, commands, events, _shutdown) = opening_worker();
    load_prefix(&mut worker, file.path(), DecoderHint::Native, 41);
    poll_after_file_intake(&mut worker);
    assert!(worker.opening.as_ref().unwrap().source.is_some());

    let edited = Arc::new(PlaybackMetadata {
        title: "Edited CUE title".into(),
        artist: "Library artist".into(),
        album: "Library album".into(),
        ..Default::default()
    });
    let target = 1.0 / 8000.0;
    for command in [
        AudioCommand::Pause(true),
        AudioCommand::Metadata {
            generation: 41,
            metadata: Arc::clone(&edited),
        },
        AudioCommand::Seek {
            seconds: target,
            revision: 0,
        },
        AudioCommand::Metadata {
            generation: 40,
            metadata: Arc::default(),
        },
    ] {
        commands
            .try_send(QueuedAudioCommand::test_unfenced(command))
            .unwrap();
    }
    assert!(worker.control_round());
    assert!(worker.opening.is_some(), "{:?}", events.try_recv());
    let opening = worker.opening.as_ref().unwrap();
    assert!(opening.paused);
    assert_eq!(opening.start, target);
    assert!(
        opening.source.is_some(),
        "metadata must not reopen the source"
    );
    assert!(Arc::ptr_eq(&opening.metadata, &edited));
    assert!(worker.playback.is_none());
    assert!(events.is_empty());

    let replacement = Arc::new(PlaybackMetadata {
        title: "Replacement".into(),
        ..PlaybackMetadata::default()
    });
    commands
        .try_send(QueuedAudioCommand::test_unfenced(AudioCommand::Load {
            path: file.path().to_owned(),
            range: None,
            decoder_hint: DecoderHint::Native,
            metadata: Arc::clone(&replacement),
            generation: 42,
            start_seconds: 0.0,
            paused: true,
        }))
        .unwrap();
    commands
        .try_send(QueuedAudioCommand::test_unfenced(AudioCommand::Metadata {
            generation: 41,
            metadata: edited,
        }))
        .unwrap();
    assert!(worker.control_round());
    let opening = worker.opening.as_ref().unwrap();
    assert_eq!(opening.generation, 42);
    assert!(opening.paused);
    assert!(opening.source.is_none());
    assert!(Arc::ptr_eq(&opening.metadata, &replacement));
    poll_after_file_intake(&mut worker);
    assert!(worker.opening.as_ref().unwrap().source.is_some());
    assert!(events.is_empty());

    worker.command(AudioCommand::Stop);
    worker.command(AudioCommand::Metadata {
        generation: 42,
        metadata: replacement,
    });
    assert!(worker.opening.is_none());
    assert!(worker.playback.is_none());
    assert!(events.is_empty());
}

#[test]
fn stop_completion_survives_an_expired_wait_without_replaying_the_command() {
    let file = crate::source::opening_prefix_file(1024, true);
    for hint in opening_hints() {
        for expired in [false, true] {
            let (mut worker, commands, events, _shutdown) = opening_worker();
            load_prefix(&mut worker, file.path(), hint, 41);
            poll_after_file_intake(&mut worker);
            assert!(worker.opening.is_some());
            let (wake, _ready) = bounded(1);
            let mut stop = AudioStop::new(commands.clone(), wake, events, worker.analyzer.clone());
            assert!(stop.wait(|_| {}).now_or_never().is_none());
            let expected = AudioSnapshot {
                generation: 41,
                ..Default::default()
            };
            if expired {
                stop.deadline = Instant::now();
                assert!(futures::executor::block_on(stop.wait(|_| {})).is_err());
                let events = stop.into_events();
                assert!(worker.control_round());
                assert!(
                    matches!(events.try_recv(), Ok(AudioEvent::DecoderStopped { snapshot }) if snapshot == expected)
                );
                assert!(events.is_empty());
            } else {
                assert!(worker.control_round());
                let mut closed = None;
                let snapshot = futures::executor::block_on(stop.wait(|event| {
                    if let AudioEvent::DecoderStopped { snapshot } = event {
                        closed = Some(snapshot);
                    }
                }))
                .unwrap();
                assert_eq!(snapshot, expected);
                assert_eq!(closed, Some(expected));
            }
            assert!(worker.opening.is_none());
            assert!(worker.playback.is_none());
            assert!(!worker.commands.has_ready());
        }
    }
}

#[test]
fn failed_opening_replaces_the_previous_sources_stop_snapshot() {
    let valid = crate::source::opening_prefix_file(1024, true);
    let invalid = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(invalid.path(), b"not an audio stream").unwrap();
    let (mut worker, _commands, events, _shutdown) = opening_worker();
    load_prefix(&mut worker, valid.path(), DecoderHint::Native, 40);
    worker.stop();
    load_prefix(&mut worker, invalid.path(), DecoderHint::Native, 41);
    poll_after_file_intake(&mut worker);
    assert!(matches!(
        events.try_recv(),
        Ok(AudioEvent::Failed {
            generation: 41,
            kind: AudioFailureKind::Source,
            ..
        })
    ));
    let (reply, mut response) = oneshot::channel();
    worker.command(AudioCommand::StopAndSnapshot(reply));
    let expected = AudioSnapshot {
        generation: 41,
        ..Default::default()
    };
    assert_eq!(response.try_recv().unwrap(), Some(expected));
    assert!(
        matches!(events.try_recv(), Ok(AudioEvent::DecoderStopped { snapshot }) if snapshot == expected)
    );
    assert!(events.is_empty());
}

#[test]
fn replacing_a_real_first_frame_prefix_reports_only_the_new_generation() {
    let old = crate::source::opening_prefix_file(1024, true);
    let empty = crate::source::opening_prefix_file(0, false);
    for hint in opening_hints() {
        let (mut worker, commands, events, _shutdown) = opening_worker();
        load_prefix(&mut worker, old.path(), hint, 41);
        poll_after_file_intake(&mut worker);
        assert!(worker.opening.is_some());
        commands
            .try_send(QueuedAudioCommand::test_unfenced(AudioCommand::Load {
                path: empty.path().to_owned(),
                range: None,
                decoder_hint: DecoderHint::Native,
                metadata: Arc::default(),
                generation: 42,
                start_seconds: 0.0,
                paused: true,
            }))
            .unwrap();
        assert!(worker.control_round());
        poll_after_file_intake(&mut worker);
        assert!(matches!(
            events.try_recv(),
            Ok(AudioEvent::Failed {
                generation: 42,
                kind: AudioFailureKind::Source,
                ..
            })
        ));
        assert!(events.is_empty());
        assert!(worker.opening.is_none());
        assert!(worker.playback.is_none());
    }
}

#[test]
fn shutdown_cancels_real_first_frame_prefix_at_the_next_control_round() {
    let file = crate::source::opening_prefix_file(1024, true);
    for hint in opening_hints() {
        for disconnect in [false, true] {
            let (mut worker, commands, events, shutdown) = opening_worker();
            load_prefix(&mut worker, file.path(), hint, 41);
            poll_after_file_intake(&mut worker);
            assert!(worker.opening.is_some());
            if disconnect {
                drop(shutdown);
            } else {
                commands
                    .try_send(QueuedAudioCommand::test_unfenced(AudioCommand::Shutdown))
                    .unwrap();
            }
            assert!(!worker.control_round());
            assert!(worker.opening.is_none());
            assert!(worker.playback.is_none());
            assert!(events.is_empty());
        }
    }
}

#[test]
fn rejected_output_settings_cancel_the_opening_generation() {
    let file = crate::source::opening_prefix_file(1024, true);
    let (mut worker, commands, events, _shutdown) = opening_worker();
    load_prefix(&mut worker, file.path(), DecoderHint::Native, 41);
    poll_after_file_intake(&mut worker);
    assert!(worker.opening.is_some());
    commands
        .try_send(QueuedAudioCommand::test_unfenced(
            AudioCommand::OutputSettings {
                request: 7,
                device: Some("invalid-opening-target".into()),
                auto_mix: false,
            },
        ))
        .unwrap();
    assert!(worker.control_round());
    assert!(worker.opening.is_none());
    assert_eq!(worker.device.as_deref(), Some("invalid-opening-target"));
    assert!(!worker.pipewire_auto_mix);
    assert!(matches!(
        events.try_recv(),
        Ok(AudioEvent::Failed {
            generation: 41,
            kind: AudioFailureKind::Other,
            ..
        })
    ));
    assert!(events.is_empty());
}

#[test]
fn disabling_ffmpeg_before_the_first_open_round_cancels_its_generation() {
    let (mut worker, commands, events, _shutdown) = opening_worker();
    load_prefix(
        &mut worker,
        std::path::Path::new("unopened.mka"),
        DecoderHint::Ffmpeg,
        41,
    );
    commands
        .try_send(QueuedAudioCommand::test_unfenced(
            AudioCommand::FfmpegEnabled(false),
        ))
        .unwrap();
    assert!(worker.control_round());
    assert!(worker.opening.is_none());
    assert!(matches!(
        events.try_recv(),
        Ok(AudioEvent::DecoderStopped {
            snapshot: AudioSnapshot { generation: 41, .. }
        })
    ));
    assert!(events.is_empty());
}

#[cfg(feature = "ffmpeg")]
#[test]
fn disabling_ffmpeg_cancels_its_real_opening_without_started_or_failed() {
    let file = crate::source::opening_prefix_file(1024, true);
    let (mut worker, commands, events, _shutdown) = opening_worker();
    load_prefix(&mut worker, file.path(), DecoderHint::Ffmpeg, 41);
    poll_after_file_intake(&mut worker);
    assert!(worker.opening.is_some());
    commands
        .try_send(QueuedAudioCommand::test_unfenced(
            AudioCommand::FfmpegEnabled(false),
        ))
        .unwrap();
    assert!(worker.control_round());
    assert!(worker.opening.is_none());
    assert!(matches!(
        events.try_recv(),
        Ok(AudioEvent::DecoderStopped {
            snapshot: AudioSnapshot {
                generation: 41,
                listened_seconds: 0.0,
                ..
            }
        })
    ));
    assert!(events.is_empty());
}

#[test]
fn stop_snapshot_drains_backpressured_lifecycle_events_before_acknowledging() {
    if rivu_utils::test_support::run_in_subprocess(std::time::Duration::from_secs(10)) {
        return;
    }
    futures::executor::block_on(async {
        let (commands, receive) = async_channel::bounded(1);
        let (command_wake, commands_ready) = bounded(1);
        commands
            .try_send(QueuedAudioCommand::test_unfenced(AudioCommand::Volume(0.4)))
            .unwrap();
        let (events, event_receive) = async_channel::bounded(1);
        events
            .try_send(AudioEvent::Ended {
                generation: 1,
                completed_duration: None,
                bitrate_bps: None,
            })
            .unwrap();
        let (shutdown, cancelled) = shutdown_channel();
        let analyzer = Arc::new(PcmControl::new().unwrap());
        let worker = Worker::new(
            receive,
            Arc::default(),
            commands_ready,
            events,
            cancelled,
            Arc::clone(&analyzer),
            1024,
        );
        let worker = std::thread::spawn(move || {
            worker.event(AudioEvent::Ended {
                generation: 2,
                completed_duration: None,
                bitrate_bps: None,
            });
            worker.run();
        });
        let mut retired = Vec::new();
        let mut stop = AudioStop::new(commands, command_wake, event_receive, analyzer);
        let snapshot = stop
            .wait(|event| {
                if let AudioEvent::Ended { generation, .. } = event {
                    retired.push(generation);
                }
            })
            .await;
        drop(shutdown);
        worker.join().unwrap();
        assert_eq!(snapshot.unwrap(), AudioSnapshot::default());
        assert_eq!(retired, [1, 2]);
    });
}

#[test]
fn cancelled_stop_wait_retains_its_receiver_and_never_replays_admission() {
    futures::executor::block_on(async {
        let (commands, receive) = async_channel::bounded(1);
        let (command_wake, commands_ready) = bounded(1);
        commands
            .try_send(QueuedAudioCommand::test_unfenced(AudioCommand::Volume(0.4)))
            .unwrap();
        let (events, event_receive) = async_channel::bounded(1);
        events
            .try_send(AudioEvent::DecoderStopped {
                snapshot: AudioSnapshot {
                    generation: 7,
                    ..AudioSnapshot::default()
                },
            })
            .unwrap();
        let mut stop = AudioStop::new(
            commands,
            command_wake,
            event_receive,
            Arc::new(PcmControl::new().unwrap()),
        );
        let mut retired = Vec::new();
        assert!(
            stop.wait(|event| retired.push(event))
                .now_or_never()
                .is_none()
        );
        assert!(matches!(
            retired.as_slice(),
            [AudioEvent::DecoderStopped {
                snapshot: AudioSnapshot { generation: 7, .. }
            }]
        ));
        assert!(matches!(
            receive.try_recv().unwrap().command,
            AudioCommand::Volume(0.4)
        ));

        assert!(
            stop.wait(|event| retired.push(event))
                .now_or_never()
                .is_none()
        );
        commands_ready.try_recv().unwrap();
        let AudioCommand::StopAndSnapshot(reply) = receive.try_recv().unwrap().command else {
            panic!("stop was not admitted after capacity became available");
        };
        assert!(
            stop.wait(|event| retired.push(event))
                .now_or_never()
                .is_none()
        );
        assert!(
            receive.is_empty(),
            "cancelled acknowledgement wait replayed stop"
        );

        events
            .try_send(AudioEvent::DecoderStopped {
                snapshot: AudioSnapshot {
                    generation: 8,
                    ..AudioSnapshot::default()
                },
            })
            .unwrap();
        let snapshot = AudioSnapshot {
            generation: 7,
            position_seconds: 3.5,
            listened_seconds: 2.5,
        };
        reply.send(snapshot).unwrap();
        assert_eq!(
            stop.wait(|event| retired.push(event)).await.unwrap(),
            snapshot
        );
        assert!(matches!(
            retired.as_slice(),
            [
                AudioEvent::DecoderStopped {
                    snapshot: AudioSnapshot { generation: 7, .. }
                },
                AudioEvent::DecoderStopped {
                    snapshot: AudioSnapshot { generation: 8, .. }
                },
            ]
        ));
        let event_receive = stop.into_events();
        events
            .try_send(AudioEvent::DecoderStopped {
                snapshot: AudioSnapshot {
                    generation: 9,
                    ..AudioSnapshot::default()
                },
            })
            .unwrap();
        assert!(matches!(
            event_receive.try_recv(),
            Ok(AudioEvent::DecoderStopped {
                snapshot: AudioSnapshot { generation: 9, .. }
            })
        ));
    });
}

#[test]
fn stop_deadline_covers_capacity_acknowledgement_and_closed_event_delivery() {
    if rivu_utils::test_support::run_in_subprocess(std::time::Duration::from_secs(10)) {
        return;
    }
    futures::executor::block_on(async {
        for queue_full in [false, true] {
            let (commands, receive) = async_channel::bounded(1);
            let (command_wake, _commands_ready) = bounded(1);
            if queue_full {
                commands
                    .try_send(QueuedAudioCommand::test_unfenced(AudioCommand::Volume(0.4)))
                    .unwrap();
            }
            let (events, event_receive) = async_channel::bounded(1);
            let created = Instant::now();
            let mut stop = AudioStop::new(
                commands,
                command_wake,
                event_receive,
                Arc::new(PcmControl::new().unwrap()),
            );
            assert!(stop.deadline >= created + Duration::from_secs(5));
            assert!(stop.deadline <= Instant::now() + Duration::from_secs(5));
            assert!(stop.wait(|_| {}).now_or_never().is_none());
            assert_eq!(receive.len(), 1);
            // After admission a closed event channel must not bypass the same
            // deadline while the worker still owns the unacknowledged reply.
            if !queue_full {
                drop(events);
            }
            // Exercise a real timer wake after cancelling the first wait; the
            // production request keeps the five-second deadline checked above.
            stop.deadline = Instant::now() + Duration::from_millis(10);
            assert!(stop.wait(|_| {}).await.is_err());
            assert_eq!(receive.len(), 1, "a timed-out stop was replayed");
            let _events = stop.into_events();
        }
    });
}

#[test]
fn disabling_visualization_preserves_stopped_playback_policy() {
    let (mut worker, _commands, _events, _shutdown) = opening_worker();
    worker.command(AudioCommand::Volume(0.3));
    worker.analyzer.set_enabled(true);
    worker.command(AudioCommand::VisualizationEnabled(false));
    for command in [
        AudioCommand::VisualizationEnabled(false),
        AudioCommand::Seek {
            seconds: 0.5,
            revision: 0,
        },
        AudioCommand::Pause(true),
        AudioCommand::VisualizationSignal(rivu_format::config::VisualizationSignal::After),
    ] {
        worker.command(command);
        assert_eq!(worker.volume, 0.3);
        assert!(worker.device.is_none());
        assert!(worker.playback.is_none());
        assert!(!worker.analyzer.state().active);
    }
    worker.command(AudioCommand::VisualizationEnabled(true));
}

fn inbox(receiver: async_channel::Receiver<QueuedAudioCommand>) -> CommandInbox {
    CommandInbox {
        receiver,
        pending: None,
        admitted_intents: 0,
    }
}

#[test]
fn consecutive_speed_targets_keep_the_latest_within_each_fifo_batch() {
    let (send, receiver) = async_channel::bounded(7);
    let speed = |value| AudioCommand::Speed(super::super::PlaybackSpeed::new(value).unwrap());
    for command in [
        speed(1.05),
        speed(1.10),
        AudioCommand::Pause(true),
        speed(1.15),
        speed(1.20),
        speed(1.25),
        speed(1.30),
    ] {
        send.try_send(QueuedAudioCommand::test_unfenced(command))
            .unwrap();
    }
    let mut inbox = inbox(receiver);
    let mut remaining = 5;
    assert!(
        matches!(inbox.try_recv_round(&mut remaining), Ok(AudioCommand::Speed(speed)) if speed.get() == 1.10)
    );
    assert!(matches!(
        inbox.try_recv_round(&mut remaining),
        Ok(AudioCommand::Pause(true))
    ));
    assert!(
        matches!(inbox.try_recv_round(&mut remaining), Ok(AudioCommand::Speed(speed)) if speed.get() == 1.20)
    );
    assert!(matches!(
        inbox.try_recv_round(&mut remaining),
        Err(TryRecvError::Empty)
    ));
    assert!(
        matches!(inbox.try_recv_round(&mut 2), Ok(AudioCommand::Speed(speed)) if speed.get() == 1.30)
    );
}

#[test]
fn consecutive_seeks_stop_at_every_non_seek_barrier() {
    let (reply, _snapshot) = oneshot::channel();
    let barriers = [
        AudioCommand::Load {
            path: PathBuf::from("other.wav"),
            range: None,
            decoder_hint: DecoderHint::Auto,
            metadata: Arc::default(),
            generation: 2,
            start_seconds: 0.0,
            paused: true,
        },
        AudioCommand::Metadata {
            generation: 2,
            metadata: Arc::default(),
        },
        AudioCommand::Pause(true),
        AudioCommand::Stop,
        AudioCommand::Volume(0.5),
        AudioCommand::Equalizer(Arc::default()),
        AudioCommand::OutputSettings {
            request: 0,
            device: None,
            auto_mix: false,
        },
        AudioCommand::VisualizationEnabled(false),
        AudioCommand::MediaReadBuffer(2),
        AudioCommand::FfmpegEnabled(false),
        AudioCommand::VisualizationSignal(rivu_format::config::VisualizationSignal::After),
        AudioCommand::StopAndSnapshot(reply),
        AudioCommand::Shutdown,
    ];
    for barrier in barriers {
        let kind = std::mem::discriminant(&barrier);
        let (send, receiver) = async_channel::bounded(4);
        for command in [
            AudioCommand::Seek {
                seconds: 10.0,
                revision: 1,
            },
            AudioCommand::Seek {
                seconds: 20.0,
                revision: 2,
            },
            barrier,
            AudioCommand::Seek {
                seconds: 30.0,
                revision: 3,
            },
        ] {
            send.try_send(QueuedAudioCommand::test_unfenced(command))
                .unwrap();
        }
        let mut inbox = inbox(receiver);
        let mut remaining = MAX_COMMANDS_PER_ROUND;
        assert!(matches!(
            inbox.try_recv_round(&mut remaining).unwrap(),
            AudioCommand::Seek {
                seconds: 20.0,
                revision: 2
            }
        ));
        assert_eq!(
            std::mem::discriminant(&inbox.try_recv_round(&mut remaining).unwrap()),
            kind
        );
        assert!(matches!(
            inbox.try_recv_round(&mut remaining).unwrap(),
            AudioCommand::Seek {
                seconds: 30.0,
                revision: 3
            }
        ));
        assert!(matches!(
            inbox.try_recv_round(&mut remaining),
            Err(TryRecvError::Empty)
        ));
    }
}

#[test]
fn seek_batches_are_bounded_and_keep_the_remaining_targets() {
    let (send, receiver) = async_channel::bounded(MAX_COMMANDS_PER_ROUND + 2);
    for target in 1..=MAX_COMMANDS_PER_ROUND + 2 {
        send.try_send(QueuedAudioCommand::test_unfenced(AudioCommand::Seek {
            seconds: target as f64,
            revision: target as u64,
        }))
        .unwrap();
    }
    drop(send);
    let mut inbox = inbox(receiver);
    let mut remaining = MAX_COMMANDS_PER_ROUND;
    assert!(matches!(
        inbox.try_recv_round(&mut remaining).unwrap(),
        AudioCommand::Seek { seconds: target, revision }
            if target == MAX_COMMANDS_PER_ROUND as f64
                && revision == MAX_COMMANDS_PER_ROUND as u64
    ));
    assert_eq!(remaining, 0);
    assert!(inbox.has_ready());
    assert!(matches!(
        inbox.try_recv_round(&mut remaining),
        Err(TryRecvError::Empty)
    ));
    remaining = MAX_COMMANDS_PER_ROUND;
    assert!(matches!(
        inbox.try_recv_round(&mut remaining).unwrap(),
        AudioCommand::Seek { seconds: target, revision }
            if target == (MAX_COMMANDS_PER_ROUND + 2) as f64
                && revision == (MAX_COMMANDS_PER_ROUND + 2) as u64
    ));
    assert!(matches!(
        inbox.try_recv_round(&mut remaining),
        Err(TryRecvError::Closed)
    ));
}

#[test]
fn replenished_commands_yield_each_round_without_reordering() {
    let (send, receiver) = async_channel::bounded(1);
    send.try_send(QueuedAudioCommand::test_unfenced(AudioCommand::Volume(0.0)))
        .unwrap();
    let mut inbox = inbox(receiver);
    let mut handled = 0;
    for _ in 0..3 {
        let mut remaining = MAX_COMMANDS_PER_ROUND;
        while let Ok(command) = inbox.try_recv_round(&mut remaining) {
            assert!(matches!(command, AudioCommand::Volume(value) if value == handled as f32));
            handled += 1;
            // Model a producer replenishing every consumed slot, without
            // thread timing or ever allowing the inbox to become empty.
            send.try_send(QueuedAudioCommand::test_unfenced(AudioCommand::Volume(
                handled as f32,
            )))
            .unwrap();
        }
        assert_eq!(remaining, 0);
        assert!(
            inbox.has_ready(),
            "refill must run despite continued commands"
        );
    }
    assert_eq!(handled, 3 * MAX_COMMANDS_PER_ROUND);
}

#[test]
fn round_boundary_keeps_a_seek_read_ahead_barrier_before_later_seeks() {
    let (send, receiver) = async_channel::bounded(MAX_COMMANDS_PER_ROUND + 1);
    for target in 1..MAX_COMMANDS_PER_ROUND {
        send.try_send(QueuedAudioCommand::test_unfenced(AudioCommand::Seek {
            seconds: target as f64,
            revision: target as u64,
        }))
        .unwrap();
    }
    send.try_send(QueuedAudioCommand::test_unfenced(AudioCommand::Pause(true)))
        .unwrap();
    send.try_send(QueuedAudioCommand::test_unfenced(AudioCommand::Seek {
        seconds: 100.0,
        revision: 100,
    }))
    .unwrap();
    let mut inbox = inbox(receiver);
    let mut remaining = MAX_COMMANDS_PER_ROUND;
    assert!(matches!(
        inbox.try_recv_round(&mut remaining).unwrap(),
        AudioCommand::Seek { seconds: value, .. } if value == (MAX_COMMANDS_PER_ROUND - 1) as f64
    ));
    assert_eq!(remaining, 0);
    assert!(inbox.has_ready());
    assert!(matches!(
        inbox.try_recv_round(&mut remaining).unwrap(),
        AudioCommand::Pause(true)
    ));
    assert_eq!(remaining, 0);
    assert!(matches!(
        inbox.try_recv_round(&mut remaining),
        Err(TryRecvError::Empty)
    ));
    remaining = MAX_COMMANDS_PER_ROUND;
    assert!(matches!(
        inbox.try_recv_round(&mut remaining).unwrap(),
        AudioCommand::Seek { seconds: 100.0, .. }
    ));
    assert!(!inbox.has_ready());
}

#[test]
fn single_seek_does_not_wait_for_more_input() {
    if rivu_utils::test_support::run_in_subprocess(std::time::Duration::from_secs(10)) {
        return;
    }
    let (send, receiver) = async_channel::bounded(1);
    send.try_send(QueuedAudioCommand::test_unfenced(AudioCommand::Seek {
        seconds: 7.0,
        revision: 7,
    }))
    .unwrap();
    let mut remaining = MAX_COMMANDS_PER_ROUND;
    assert!(matches!(
        inbox(receiver).try_recv_round(&mut remaining).unwrap(),
        AudioCommand::Seek { seconds: 7.0, .. }
    ));
    drop(send);
}

#[test]
fn engine_shutdown_and_drop_cancel_full_command_and_event_queues() {
    use crate::AudioEngine;
    use parking_lot::Mutex;

    if rivu_utils::test_support::run_in_subprocess(std::time::Duration::from_secs(10)) {
        return;
    }
    for explicit in [false, true] {
        for borrowed in [false, true] {
            let (commands, receive) = async_channel::bounded(1);
            let (command_wake, commands_ready) = bounded(1);
            commands
                .try_send(QueuedAudioCommand::test_unfenced(AudioCommand::Pause(true)))
                .unwrap();
            let (events, event_receive) = async_channel::bounded(1);
            events
                .try_send(AudioEvent::Ended {
                    generation: 1,
                    completed_duration: None,
                    bitrate_bps: None,
                })
                .unwrap();
            let (shutdown, cancelled) = shutdown_channel();
            let pcm = Arc::new(PcmControl::new().unwrap());
            let analyzer = Arc::clone(&pcm);
            let admission = Arc::default();
            let worker = Worker::new(
                receive,
                Arc::clone(&admission),
                commands_ready,
                events,
                cancelled,
                analyzer,
                1024,
            );
            let (pending, registered) = bounded(1);
            let worker = std::thread::spawn(move || {
                let mut pending = Some(pending);
                {
                    let send = deliver_event(
                        &worker.events,
                        &worker.shutdown.events,
                        AudioEvent::Ended {
                            generation: 2,
                            completed_duration: None,
                            bitrate_bps: None,
                        },
                    )
                    .unwrap();
                    futures::pin_mut!(send);
                    futures::executor::block_on(futures::future::poll_fn(|cx| {
                        let result = send.as_mut().poll(cx);
                        if let Some(pending) = pending.take() {
                            assert!(result.is_pending());
                            pending.send(()).unwrap();
                        }
                        result
                    }));
                }
                worker.run();
            });
            registered.recv().unwrap();
            let mut engine = AudioEngine {
                commands,
                admission,
                command_wake,
                events: Some(event_receive),
                pcm,
                worker: Some(worker),
                shutdown: Mutex::new(Some(shutdown)),
            };
            let held_events = if borrowed { engine.events.take() } else { None };
            if explicit {
                engine.send(AudioCommand::Shutdown).unwrap();
            }
            drop(engine);
            if let Some(held_events) = held_events {
                assert!(matches!(
                    held_events.try_recv(),
                    Ok(AudioEvent::Ended { generation: 1, .. })
                ));
                assert!(held_events.is_empty());
            }
        }
    }
}

#[test]
fn full_event_queue_drops_progress_but_retains_lifecycle_events() {
    if rivu_utils::test_support::run_in_subprocess(std::time::Duration::from_secs(10)) {
        return;
    }
    let (events, receive) = async_channel::bounded(1);
    let (_cancel, shutdown) = async_channel::bounded(1);
    events
        .try_send(AudioEvent::Ended {
            generation: 1,
            completed_duration: None,
            bitrate_bps: None,
        })
        .unwrap();
    assert!(
        deliver_event(
            &events,
            &shutdown,
            AudioEvent::Progress {
                generation: 1,
                seek_revision: 0,
                position_seconds: 1.0,
                listened_seconds: 1.0,
            }
        )
        .is_none()
    );
    let snapshot = AudioSnapshot {
        generation: 2,
        position_seconds: 4.5,
        listened_seconds: 2.01,
    };
    futures::executor::block_on(async {
        let stopped =
            deliver_event(&events, &shutdown, AudioEvent::DecoderStopped { snapshot }).unwrap();
        futures::pin_mut!(stopped);
        assert!(futures::poll!(&mut stopped).is_pending());
        assert!(matches!(
            receive.try_recv(),
            Ok(AudioEvent::Ended { generation: 1, .. })
        ));
        stopped.await;
        let failed = deliver_event(
            &events,
            &shutdown,
            AudioEvent::Failed {
                generation: 3,
                kind: AudioFailureKind::Source,
                message: "decoder failed".into(),
            },
        )
        .unwrap();
        futures::pin_mut!(failed);
        assert!(futures::poll!(&mut failed).is_pending());
        let AudioEvent::DecoderStopped { snapshot: received } = receive.try_recv().unwrap() else {
            panic!("full queue lost the decoder stop snapshot");
        };
        assert_eq!(received, snapshot);
        failed.await;
        assert!(matches!(
            receive.try_recv(),
            Ok(AudioEvent::Failed { generation: 3, .. })
        ));
    });
}

#[test]
fn invalid_equalizer_settings_report_config_and_current_generation() {
    let (mut worker, _commands, events, _shutdown) = opening_worker();
    let invalid = Arc::new(EqualizerConfig {
        preamp_db: f64::NAN,
        ..Default::default()
    });
    worker.command(AudioCommand::Equalizer(invalid.clone()));
    match events.try_recv().unwrap() {
        AudioEvent::EqualizerSettingsFailed {
            generation, config, ..
        } => {
            assert_eq!(generation, None);
            assert!(Arc::ptr_eq(&config, &invalid));
        }
        _ => panic!("expected explicit idle equalizer settings failure"),
    }
    let file = crate::source::opening_prefix_file(1024, true);
    load_prefix(&mut worker, file.path(), DecoderHint::Native, 77);
    worker.command(AudioCommand::Equalizer(invalid.clone()));
    assert!(
        matches!(events.try_recv().unwrap(), AudioEvent::EqualizerSettingsFailed {
        generation: Some(77), config, ..
    } if Arc::ptr_eq(&config, &invalid))
    );
    assert_eq!(worker.opening.as_ref().unwrap().generation, 77);
}

#[test]
fn cancelling_an_audition_opening_keeps_cumulative_heard_and_metadata() {
    let file = crate::source::opening_prefix_file(1024, true);
    let target = 1.0 / 8000.0;
    let info = Source::open(file.path(), 65_536, DecoderHint::Native, false)
        .unwrap()
        .info()
        .clone();
    let metadata = Arc::new(PlaybackMetadata {
        title: "Original title".into(),
        ..Default::default()
    });
    let (mut worker, _commands, events, _shutdown) = opening_worker();
    worker.command(AudioCommand::Audition {
        path: file.path().to_owned(),
        pcm: None,
        range: None,
        decoder_hint: DecoderHint::Native,
        source_info: Some(info),
        metadata: metadata.clone(),
        generation: 91,
        start_seconds: 0.0,
        paused: true,
        listened_seconds: 12.5,
    });
    poll_after_file_intake(&mut worker);
    assert!(worker.opening.is_some(), "{:?}", events.try_recv());
    // Cancel an actual retained decoder after an in-range seek, before the
    // next opening poll can publish playback/output.
    worker.command(AudioCommand::Seek {
        seconds: target,
        revision: 0,
    });
    assert!(worker.opening.is_some(), "{:?}", events.try_recv());
    let opening = worker.opening.as_ref().unwrap();
    assert_eq!(opening.start, target);
    assert!(opening.paused);
    assert!(Arc::ptr_eq(&opening.metadata, &metadata));
    assert_eq!(
        worker.stop(),
        AudioSnapshot {
            generation: 91,
            position_seconds: target,
            listened_seconds: 12.5
        }
    );
    assert!(events.is_empty());
}
