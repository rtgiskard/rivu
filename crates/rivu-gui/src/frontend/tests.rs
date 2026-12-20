use super::*;
use crate::test_support::ConfigFixture;
use rivu_protocol::model::ClientSnapshot;
use rivu_protocol::wire::{CommandOutcome, CommandOutput, CommandReceipt, SourceTagOutput};
use std::time::Duration;

fn fixture() -> (tempfile::TempDir, crate::test_support::CoreRuntime) {
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("config.toml");
    Config {
        media_read_buffer_mib: 1,
        ffmpeg_enabled: false,
        mpris_enabled: false,
        tray_enabled: false,
        ..Default::default()
    }
    .save_fixture(&config_path)
    .unwrap();
    let runtime = crate::test_support::CoreRuntime::start(directory.path(), &config_path).unwrap();
    (directory, runtime)
}

// These edits are local to an idle fixture. Resetting an applied token would
// let the live watcher fetch the unchanged Core section and undo the edit.
fn publish_fixture_state(shared: &Shared, edit: impl FnOnce(&ClientSnapshot) -> StateResponse) {
    let _owner = shared.refresh.lock();
    let delta = {
        let published = shared.published.read();
        StateResponse {
            revisions: published.observed.applied(),
            ..edit(published.observed.snapshot())
        }
    };
    assert!(shared.merge(delta));
}

#[test]
fn editable_config_uses_latest_live_controls_without_replacing_cold_settings() {
    use rivu_protocol::{
        model::{PlaybackState, RepeatMode, SystemState},
        response::PlaybackSnapshot,
    };

    let (_directory, runtime) = fixture();
    let handle = &runtime.handle;
    let cold = handle.config_snapshot();
    publish_fixture_state(&handle.shared, |_| StateResponse {
        playback: Some(PlaybackSnapshot {
            playback: PlaybackState {
                volume: 0.25,
                shuffle: true,
                repeat: RepeatMode::All,
                ..Default::default()
            },
            processing_audition: None,
            processing_selection: None,
        }),
        system: Some(SystemState {
            selected_device: Some("live output".into()),
            ..Default::default()
        }),
        ..Default::default()
    });
    assert!(Arc::ptr_eq(&handle.config_snapshot(), &cold));
    let editable = handle.editable_config_snapshot();
    assert!(cold.matches_config(&editable));
    assert_eq!(editable.volume, 0.25);
    assert!(editable.shuffle);
    assert_eq!(editable.repeat, RepeatMode::All);
    assert_eq!(editable.output_device.as_deref(), Some("live output"));
}

#[test]
fn playback_merge_preserves_waveform_until_cue_range_changes() {
    let (_directory, runtime) = fixture();
    let handle = &runtime.handle;
    let mut track = rivu_protocol::test_support::track(1, "album.wav");
    track.cue = Some(rivu_protocol::model::CueSegment {
        sheet: "album.cue".into(),
        number: 1,
        start_frame: 0,
        end_frame: Some(75),
    });
    let merge = |track: Option<rivu_protocol::model::Track>, position: Option<f64>| {
        publish_fixture_state(&handle.shared, |_| StateResponse {
            playback: position.map(|position| rivu_protocol::response::PlaybackSnapshot {
                playback: rivu_protocol::model::PlaybackState {
                    position,
                    ..Default::default()
                },
                processing_audition: None,
                processing_selection: None,
            }),
            current_track: track.map(|track| rivu_protocol::response::CurrentTrackState {
                track: Some(Arc::new(track)),
                source_generation: 0,
            }),
            ..Default::default()
        });
    };
    merge(Some(track.clone()), Some(0.0));
    let initial_epoch = handle.waveform.read().request_epoch;
    assert_eq!(handle.waveform.read().range.unwrap().start_seconds, 0.0);

    merge(None, Some(0.5));
    assert_eq!(handle.gui_snapshot().playback.position, 0.5);
    assert_eq!(handle.waveform.read().request_epoch, initial_epoch);

    let cue = track.cue.as_mut().unwrap();
    cue.number = 2;
    cue.start_frame = 75;
    cue.end_frame = Some(150);
    merge(Some(track), None);
    assert_eq!(handle.gui_snapshot().playback.position, 0.5);
    let frame = handle.waveform.read();
    assert_ne!(frame.request_epoch, initial_epoch);
    assert_eq!(frame.range.unwrap().start_seconds, 1.0);
}

#[test]
fn rejected_shutdown_allows_explicit_retry_without_automatic_retry() {
    let (_directory, runtime) = fixture();
    let mut handle = runtime.handle.clone();
    let (shutdown, requests) = async_channel::bounded(1);
    handle.shutdown = shutdown;
    handle.request_shutdown().unwrap();
    let request = requests.try_recv().unwrap();
    let shared = Arc::clone(&handle.shared);
    let (notice, notices) = std::sync::mpsc::sync_channel(1);
    let test_thread = thread::current().id();
    *handle.shared.wakeup.write() = Some(Arc::new(move || {
        if thread::current().id() != test_thread {
            return;
        }
        let admitted = shared
            .shutdown_admitted
            .try_lock()
            .expect("shutdown admission mutex held during notification");
        notice.try_send(*admitted).unwrap();
    }));
    assert!(!finish_command(
        &handle.shared,
        matches!(request.command, AppCommand::Shutdown),
        request.reply,
        Err(DeliveryFailure {
            status: AckStatus::NotAdmitted,
            message: "rejected".into()
        }),
        None,
        || panic!("shutdown must not refresh"),
    ));
    assert!(!notices.try_recv().unwrap());
    assert!(
        requests.is_empty(),
        "rejected shutdown automatically retried"
    );
    handle.clear_wakeup();
    handle.request_shutdown().unwrap();
    handle.request_shutdown().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(matches!(
        requests.try_recv().unwrap().command,
        AppCommand::Shutdown
    ));
}

#[test]
fn shutdown_retains_admission_after_failed_unknown_or_successful_ack() {
    let (_directory, runtime) = fixture();
    for (status, outcome) in [
        (
            AckStatus::Failed,
            CommandOutcome::Failed {
                error: "Command failed".into(),
                source_tags: None,
            },
        ),
        (
            AckStatus::Unknown,
            CommandOutcome::Unknown("Command outcome unknown; do not automatically retry".into()),
        ),
        (
            AckStatus::Succeeded,
            CommandOutcome::Succeeded(CommandOutput::None),
        ),
    ] {
        let mut handle = runtime.handle.clone();
        let (shutdown, requests) = async_channel::bounded(1);
        handle.shutdown = shutdown;
        handle.request_shutdown().unwrap();
        let request = requests.try_recv().unwrap();
        let (reply, delivery) = oneshot::channel();
        assert_eq!(
            finish_command(
                &handle.shared,
                matches!(request.command, AppCommand::Shutdown),
                Some(reply),
                Ok(CommandReceipt {
                    revision: 1,
                    outcome
                }
                .into()),
                None,
                || panic!("shutdown must not refresh"),
            ),
            status == AckStatus::Succeeded,
        );
        let delivery = futures::executor::block_on(delivery).unwrap();
        assert_eq!(delivery.status(), status);
        assert_eq!(delivery.observation, CommandObservation::NotRequested);
        assert!(*handle.shared.shutdown_admitted.lock());
        handle.request_shutdown().unwrap();
        assert!(requests.is_empty());
        *handle.shared.shutdown_admitted.lock() = false;
    }
}

#[test]
fn pointer_volume_is_admitted_before_a_later_relative_command() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    let (_directory, runtime) = fixture();
    let mut handle = runtime.handle.clone();
    let (commands, requests) = async_channel::bounded(2);
    handle.commands = commands;
    let receipt = handle
        .enqueue_command(Command::Volume { value: 0.25 })
        .unwrap();
    handle.send(Command::AdjustVolume { delta: 0.05 }).unwrap();
    assert!(matches!(
        requests.try_recv().unwrap().command,
        AppCommand::Core(Command::Volume { value }) if value == 0.25
    ));
    assert!(matches!(
        requests.try_recv().unwrap().command,
        AppCommand::Core(Command::AdjustVolume { delta }) if delta == 0.05
    ));
    drop(receipt);
}

#[test]
fn shutdown_bypasses_full_command_queue_and_is_admitted_only_once() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    let (_directory, runtime) = fixture();
    let mut handle = runtime.handle.clone();
    let (commands, receiver) = async_channel::bounded(QUEUE_CAPACITY);
    let (shutdown, shutdown_receiver) = async_channel::bounded(1);
    handle.commands = commands;
    handle.shutdown = shutdown;
    let mut replies = Vec::with_capacity(QUEUE_CAPACITY);
    for _ in 0..QUEUE_CAPACITY {
        let (reply, delivery) = oneshot::channel();
        handle
            .commands
            .try_send(CommandRequest {
                command: Command::DismissError.into(),
                reply: Some(reply),
            })
            .unwrap();
        replies.push(delivery);
    }
    assert!(handle.send(Command::DismissError).is_err());
    handle.request_shutdown().unwrap();
    handle.request_shutdown().unwrap();
    assert_eq!(handle.shutdown.len(), 1);
    let (finished, completion) = std::sync::mpsc::sync_channel(1);
    handle.set_disconnect_callback(move || {
        let _ = finished.send(());
    });
    let session = handle.session().unwrap();
    let shared = Arc::clone(&handle.shared);
    let worker = thread::spawn(move || {
        command_worker(shared, session, receiver, shutdown_receiver);
    });
    completion
        .recv_timeout(Duration::from_secs(5))
        .expect("priority shutdown did not reach Core");
    handle.commands.close();
    handle.shutdown.close();
    worker.join().unwrap();
    assert!(handle.shutdown.is_empty());
    // The watcher can cancel the shutdown ACK wait. A subsequent receive may
    // dequeue an edit before checking cancellation, but must not execute it.
    for mut reply in replies {
        assert!(
            !matches!(reply.try_recv(), Ok(Some(_))),
            "queued edit was executed before shutdown"
        );
    }
}

#[test]
fn unavailable_shutdown_worker_publishes_visible_failure() {
    let (_directory, runtime) = fixture();
    let mut handle = runtime.handle.clone();
    let (shutdown, receiver) = async_channel::bounded(1);
    handle.shutdown = shutdown;
    drop(receiver);
    assert!(handle.request_shutdown().is_err());
    assert!(
        handle
            .gui_snapshot()
            .system
            .last_error
            .unwrap()
            .contains("GUI quit failed")
    );
    assert!(!*handle.shared.shutdown_admitted.lock());
}

fn edit_library(shared: &Shared, edit: impl FnOnce(&mut rivu_protocol::model::LibrarySnapshot)) {
    publish_fixture_state(shared, |state| {
        let mut library = state.library.clone();
        edit(&mut library);
        StateResponse {
            library: Some(library),
            ..Default::default()
        }
    });
}

fn publish_track_metadata(shared: &Shared, track_id: i64) {
    edit_library(shared, |library| {
        library.change_metadata(Some(&[track_id]), Some(&[]));
    });
}

#[test]
fn fatal_disconnect_survives_notification_dismissal_and_worker_retirement() {
    let (directory, runtime) = fixture();
    let mut frontend =
        FrontendRuntime::connect(directory.path(), runtime.handle.instance_id()).unwrap();
    frontend.handle.shared.error("connection lost".into(), true);
    frontend.handle.shared.dismiss_error();
    frontend.handle.shared.error("late failure".into(), true);
    assert_eq!(
        frontend.shutdown().unwrap_err().to_string(),
        "connection lost"
    );
}

#[test]
fn local_and_core_shutdown_do_not_promote_notifications_to_exit_errors() {
    for core_shutdown in [false, true] {
        let (directory, runtime) = fixture();
        let mut frontend =
            FrontendRuntime::connect(directory.path(), runtime.handle.instance_id()).unwrap();
        frontend
            .handle
            .shared
            .error("command rejected".into(), false);
        if core_shutdown {
            publish_fixture_state(&frontend.handle.shared, |state| StateResponse {
                system: Some(rivu_protocol::model::SystemState {
                    shutting_down: true,
                    ..state.system.clone()
                }),
                ..Default::default()
            });
            frontend.handle.shared.error("late disconnect".into(), true);
        }
        frontend.shutdown().unwrap();
    }
}

#[test]
fn disconnected_query_observes_playlist_deletion_after_submission() {
    let (_directory, runtime) = fixture();
    let shared = &runtime.handle.shared;
    edit_library(shared, |library| {
        Arc::make_mut(&mut library.playlist_entry_revisions).insert(7, 12);
        library.change_metadata(Some(&[]), Some(&[7]));
    });
    let (sender, requests) = async_channel::bounded(1);
    let mut handle = runtime.handle.clone();
    handle.queries = sender;
    let query = || Query::PlaylistEntryLocations {
        playlist_id: 7,
        query: Some("needle".into()),
        entry_ids: vec![11, 12],
    };
    let submitted = query().stamp(handle.gui_snapshot().query_revisions_for(&query()));
    let response = futures::executor::block_on(async {
        let (response, ()) = futures::join!(handle.query_for_gui(query()), async {
            let request = requests.recv().await.unwrap();
            edit_library(shared, |library| {
                let entries = Arc::make_mut(&mut library.playlist_entry_revisions);
                assert_eq!(entries.remove(&7), Some(12));
            });
            drop(request);
        });
        response
    });
    assert!(matches!(response.result, Err(QueryError::Message(_))));
    assert_ne!(query().stamp(response.revisions), submitted);
    assert_eq!(
        query().stamp(response.revisions),
        query().stamp(handle.gui_snapshot().query_revisions_for(&query()))
    );
}

#[test]
fn unavailable_command_observation_stops_connection_without_replay_or_late_merge() {
    let (_directory, runtime) = fixture();
    let handle = &runtime.handle;
    let before = handle.gui_snapshot();
    let mut session = handle.session().unwrap();
    let stale = session.get_state(StateSections::ALL).unwrap();
    let (reply, receiver) = oneshot::channel();
    let reply_value: CommandReply = CommandReceipt {
        revision: 42,
        outcome: CommandOutcome::Succeeded(CommandOutput::Scan(11)),
    }
    .into();
    let expected = serde_json::to_value(&reply_value).unwrap();
    let mut refreshes = 0;
    assert!(!finish_command(
        &handle.shared,
        false,
        Some(reply),
        Ok(reply_value),
        None,
        || {
            refreshes += 1;
            anyhow::bail!("authoritative read failed")
        },
    ));
    let delivery = futures::executor::block_on(receiver).unwrap();
    assert_eq!(refreshes, 1);
    assert_eq!(
        serde_json::to_value(delivery.reply().unwrap()).unwrap(),
        expected
    );
    assert!(delivery.observed_result().is_err());
    assert!(matches!(
        delivery.observation,
        CommandObservation::Unavailable(_)
    ));
    assert!(!handle.is_connected());
    assert!(handle.shared.stop.is_cancelled());
    assert!(!handle.shared.merge(stale));
    let stopped = handle.gui_snapshot();
    assert!(stopped.system.shutting_down);
    assert!(stopped.system.revision > before.system.revision);
    let retry = futures::executor::block_on(
        handle.request_command(Command::KeepTrackIndependent { track_id: 2 }),
    );
    assert_eq!(retry.status(), AckStatus::NotAdmitted);
    assert!(retry.reply().is_none());
    assert_eq!(retry.observation, CommandObservation::NotRequested);
    assert_eq!(refreshes, 1);
}

#[test]
fn fire_and_forget_skips_observation_but_reports_command_failure() {
    let (_directory, runtime) = fixture();
    let handle = &runtime.handle;
    for error in [None, Some("playback command failed")] {
        assert!(!finish_command(
            &handle.shared,
            false,
            None,
            Ok(CommandReceipt {
                revision: 1,
                outcome: match error {
                    Some(error) => CommandOutcome::Failed {
                        error: error.into(),
                        source_tags: None
                    },
                    None => CommandOutcome::Succeeded(CommandOutput::None),
                },
            }
            .into()),
            None,
            || panic!("fire-and-forget commands must not refresh"),
        ));
        assert_eq!(handle.shared.published.read().error.as_deref(), error);
        assert!(handle.is_connected());
    }
}

#[test]
fn failed_ack_and_successful_observation_remain_independent() {
    let reply_value: CommandReply = CommandReceipt {
        revision: 73,
        outcome: CommandOutcome::Failed {
            error: "partially committed".into(),
            source_tags: Some(SourceTagOutput {
                tags: None,
                file_saved: true,
                refresh_error: None,
            }),
        },
    }
    .into();
    let expected = serde_json::to_value(&reply_value).unwrap();
    let (_directory, runtime) = fixture();
    let (reply, receiver) = oneshot::channel();
    assert!(!finish_command(
        &runtime.handle.shared,
        false,
        Some(reply),
        Ok(reply_value),
        None,
        || Ok(()),
    ));
    let delivery = futures::executor::block_on(receiver).unwrap();
    assert_eq!(delivery.observation, CommandObservation::Refreshed);
    assert_eq!(
        serde_json::to_value(delivery.reply().unwrap()).unwrap(),
        expected
    );
    assert_eq!(
        delivery.observed_result(),
        Err("partially committed".into())
    );
}

#[test]
fn delayed_state_delta_cannot_restore_pre_ack_payload() {
    let (_directory, runtime) = fixture();
    let mut watch = runtime.handle.session().unwrap();
    let shared = &runtime.handle.shared;
    let baseline = shared.published.read().observed.applied();
    let delayed = watch
        .get_state(StateSections {
            playback: true,
            ..Default::default()
        })
        .unwrap();
    assert_ne!(delayed.playback.as_ref().unwrap().playback.volume, 0.31);
    let delivery = futures::executor::block_on(
        runtime
            .handle
            .request_command(Command::Volume { value: 0.31 }),
    );
    assert!(delivery.observed_result().is_ok());
    let (refreshed, publication) = {
        let published = shared.published.read();
        (published.observed.applied(), published.publication)
    };
    assert_ne!(baseline.playback, refreshed.playback);
    shared.apply_waited_state(baseline, delayed).unwrap();
    let published = shared.published.read();
    assert_eq!(published.observed.snapshot().playback.volume, 0.31);
    assert_eq!(published.observed.applied().playback, refreshed.playback);
    assert_eq!(published.publication, publication);
    drop(published);
    shared.refresh_state(&mut watch).unwrap();
    assert_eq!(shared.published.read().publication, publication);
}

#[test]
fn incomplete_conditional_refresh_is_not_successful_or_published() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    use rivu_protocol::{
        test_support::{read_test_request, write_test_response},
        wire::{HelloResponse, WireRequest, WireResponse, wire_state},
    };
    use rivu_utils::test_support::socket_test_directory;
    use std::os::unix::net::UnixListener;

    let (_directory, runtime) = fixture();
    let directory = socket_test_directory();
    let listener =
        UnixListener::bind_addr(&rivu_protocol::wire::address(directory.path()).unwrap()).unwrap();
    let shared = &runtime.handle.shared;
    let baseline = shared.published.read().observed.applied();
    let publication = shared.published.read().publication;
    let instance_id = shared.instance_id;
    let server = thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert!(matches!(
            read_test_request(&mut stream),
            WireRequest::Hello(_)
        ));
        write_test_response(
            &mut stream,
            WireResponse::Hello(HelloResponse {
                instance_id: instance_id.to_le_bytes(),
                state: wire_state(StateResponse::default()),
            }),
        );
        assert!(
            matches!(read_test_request(&mut stream), WireRequest::ReadState(request)
            if request.sections == StateSections::ALL && request.since == Some(baseline))
        );
        write_test_response(
            &mut stream,
            WireResponse::State(wire_state(StateResponse {
                revisions: rivu_protocol::response::StateRevisions {
                    playback: baseline.playback.wrapping_add(1),
                    ..baseline
                },
                ..Default::default()
            })),
        );
    });
    let mut session = rivu_client::client_session(directory.path());
    session.bind_instance(instance_id).unwrap();
    session.get_state(StateSections::default()).unwrap();
    let error = shared.refresh_state(&mut session).unwrap_err();
    assert!(error.to_string().contains("IPC state sections mismatch"));
    assert_eq!(shared.published.read().publication, publication);
    assert_eq!(shared.published.read().observed.applied(), baseline);
    server.join().unwrap();
}

#[test]
fn analysis_config_preserves_presentation_changes_but_fences_signal_changes() {
    let previous = ConfigSettings {
        visualization_signal: rivu_format::config::VisualizationSignal::After,
        ..Default::default()
    };
    let mut next = previous.clone();
    next.analysis_rate_hz = if previous.analysis_rate_hz == 60 {
        5
    } else {
        60
    };
    next.waveform_seek_enabled = !previous.waveform_seek_enabled;
    next.animation_fps = if previous.animation_fps == 60 { 30 } else { 60 };
    assert!(!analysis_invalidated_by_config(&previous, &next));

    for change in 0..5 {
        let mut next = previous.clone();
        match change {
            0 => {
                next.analysis_fft_size = if previous.analysis_fft_size == 512 {
                    1024
                } else {
                    512
                }
            }
            1 => {
                next.analysis_window =
                    if previous.analysis_window == rivu_format::config::AnalysisWindow::Hann {
                        rivu_format::config::AnalysisWindow::BlackmanHarris
                    } else {
                        rivu_format::config::AnalysisWindow::Hann
                    }
            }
            2 => next.visualization_signal = rivu_format::config::VisualizationSignal::Before,
            3 => next.visualization_enabled = !previous.visualization_enabled,
            _ => next.pipewire_auto_mix = !previous.pipewire_auto_mix,
        }
        assert!(
            analysis_invalidated_by_config(&previous, &next),
            "change {change}"
        );
    }

    for signal in [
        rivu_format::config::VisualizationSignal::Before,
        rivu_format::config::VisualizationSignal::After,
    ] {
        let previous = ConfigSettings {
            visualization_signal: signal,
            ..previous.clone()
        };
        let mut next = previous.clone();
        next.equalizer.enabled = !previous.equalizer.enabled;
        assert_eq!(
            analysis_invalidated_by_config(&previous, &next),
            signal == rivu_format::config::VisualizationSignal::After
        );
        let mut next = previous.clone();
        next.processing_bypassed = !previous.processing_bypassed;
        assert_eq!(
            analysis_invalidated_by_config(&previous, &next),
            signal == rivu_format::config::VisualizationSignal::After
        );
    }
}

#[test]
fn local_failure_can_be_dismissed_without_a_core_error() {
    let (_directory, runtime) = fixture();
    let shared = &runtime.handle.shared;
    shared.error("Command not admitted".into(), false);
    assert!(runtime.handle.gui_snapshot().system.last_error.is_some());
    let before = rivu_client::get_state(runtime.handle.data_dir(), StateSections::ALL).unwrap();
    assert!(before.system.as_ref().unwrap().last_error.is_none());
    let ack = futures::executor::block_on(runtime.handle.request_command(Command::DismissError));
    assert!(ack.is_success());
    assert!(runtime.handle.gui_snapshot().system.last_error.is_none());
    let after = rivu_client::get_state(runtime.handle.data_dir(), StateSections::ALL).unwrap();
    assert!(after.system.unwrap().last_error.is_none());
}

/// Pause only real IPC scheduling; no Core operation or response is replaced.
struct ExecutorPause {
    release: async_channel::Sender<()>,
    worker: Option<async_executor::Task<()>>,
}

impl ExecutorPause {
    fn new(runtime: &crate::test_support::CoreRuntime) -> Self {
        let (release, blocked) = async_channel::bounded(1);
        let (entered, started) = std::sync::mpsc::sync_channel(1);
        let worker = runtime.executor().spawn(async move {
            entered.send(()).unwrap();
            let _ = blocked.recv_blocking();
        });
        let pause = Self {
            release,
            worker: Some(worker),
        };
        started
            .recv_timeout(Duration::from_secs(5))
            .expect("real IPC executor did not pause");
        pause
    }
}

impl Drop for ExecutorPause {
    fn drop(&mut self) {
        let _ = self.release.try_send(());
        if let Some(worker) = self.worker.take() {
            async_io::block_on(worker);
        }
    }
}

struct PausedQuery {
    pause: ExecutorPause,
    notice: QueryResponse,
    completion: std::sync::mpsc::Receiver<QueryResponse>,
    worker: thread::JoinHandle<()>,
}

fn paused_query(runtime: &crate::test_support::CoreRuntime) -> PausedQuery {
    let pause = ExecutorPause::new(runtime);
    let (notice, notices) = std::sync::mpsc::sync_channel(1);
    let handle = runtime.handle.clone().with_query_timeout(move |response| {
        let _ = notice.try_send(response);
    });
    let (finished, completion) = std::sync::mpsc::sync_channel(1);
    let worker = thread::spawn(move || {
        let response = futures::executor::block_on(handle.query_with_ticket(
            Query::Track { track_id: i64::MAX },
            None,
            Duration::from_millis(10),
            false,
        ));
        finished.send(response).unwrap();
    });
    let notice = notices
        .recv_timeout(Duration::from_secs(5))
        .expect("logical timeout was not reported");
    PausedQuery {
        pause,
        notice,
        completion,
        worker,
    }
}

#[test]
fn logical_timeout_retains_real_ipc_wait_until_reply_and_discards_late_success() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    let (_directory, runtime) = fixture();
    let PausedQuery {
        pause,
        notice,
        completion,
        worker,
    } = paused_query(&runtime);
    assert!(matches!(notice.result, Err(QueryError::Message(_))));
    assert!(matches!(
        completion.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    drop(pause);
    let response = completion
        .recv_timeout(Duration::from_secs(5))
        .expect("retained real IPC wait did not retire");
    worker.join().unwrap();
    assert_eq!(response.result.err(), notice.result.err());
    assert!(matches!(
        runtime
            .handle
            .query(Query::Track { track_id: i64::MAX })
            .result,
        Ok(rivu_protocol::response::ViewResponse::Track(None))
    ));
}

#[test]
fn runtime_drop_cancels_a_retained_ipc_wait_while_core_remains_alive() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    let (directory, mut runtime) = fixture();
    let PausedQuery {
        pause,
        notice: timed_out,
        completion,
        worker,
    } = paused_query(&runtime);
    assert!(matches!(
        completion.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    runtime.disconnect_frontend();
    let response = completion
        .recv_timeout(Duration::from_secs(5))
        .expect("runtime drop did not retire retained wait");
    worker.join().unwrap();
    assert!(matches!(timed_out.result, Err(QueryError::Message(_))));
    assert_eq!(response.result.err(), timed_out.result.err());
    drop(pause);
    let state = rivu_client::get_state(directory.path(), StateSections::ALL).unwrap();
    assert!(!state.system.unwrap().shutting_down);
}

#[test]
fn logical_timeout_retires_only_the_request_owner_and_keeps_its_reply_receiver() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    use futures::FutureExt;

    let (_directory, runtime) = fixture();
    let (sender, requests) = async_channel::bounded(1);
    let (notice, notices) = async_channel::bounded(1);
    let mut handle = runtime.handle.clone().with_query_timeout(move |response| {
        notice.try_send(response).unwrap();
    });
    handle.queries = sender;
    let mut source = QueryEpoch::default();
    let ticket = source.ticket();
    // Hold admission so the revision change deterministically follows
    // submission but precedes the logical deadline.
    let (occupied_reply, _occupied_receiver) = oneshot::channel();
    assert!(
        handle
            .queries
            .try_send(ReadRequest::Query(QueryRequest {
                query: Query::LibraryStats,
                refresh_state: false,
                ticket: None,
                owner: QueryEpoch::default().ticket(),
                reply: occupied_reply,
            }))
            .is_ok()
    );
    let query = Query::Track { track_id: 42 };
    let submitted = query.stamp(handle.gui_snapshot().query_revisions_for(&query));
    let mut pending =
        Box::pin(handle.query_with_ticket(query, Some(ticket.clone()), Duration::ZERO, false));
    assert!(pending.as_mut().now_or_never().is_none());
    publish_track_metadata(&handle.shared, 42);
    drop(requests.try_recv().unwrap());
    let (response, timed_out) = futures::executor::block_on(async {
        futures::join!(pending, async {
            let ReadRequest::Query(request) = requests.recv().await.unwrap() else {
                panic!("expected query request");
            };
            let timed_out = notices.recv().await.unwrap();
            assert!(!request.owner.is_current());
            assert!(
                ticket.is_current(),
                "one timed-out page cannot cancel its source owner"
            );
            assert!(
                !request.reply.is_canceled(),
                "timeout must retain physical completion"
            );
            // Force a conditional refresh during the retained wait, independent
            // of watcher scheduling. Playback must not replace track metadata.
            handle
                .request_command(Command::Volume { value: 0.31 })
                .await
                .observed_result()
                .unwrap();
            request
                .reply
                .send(QueryResponse {
                    revisions: Default::default(),
                    result: Err(QueryError::Cancelled),
                })
                .unwrap();
            timed_out
        },)
    });
    let query = Query::Track { track_id: 42 };
    assert_ne!(query.stamp(response.revisions), submitted);
    assert_eq!(
        query.stamp(response.revisions),
        query.stamp(handle.gui_snapshot().query_revisions_for(&query))
    );
    assert!(matches!(response.result, Err(QueryError::Message(_))));
    assert_eq!(response.result.err(), timed_out.result.err());
    assert!(ticket.is_current());
}

#[test]
fn query_worker_cancels_dropped_reply_and_retired_ticket_before_reusing_its_session() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    use futures::FutureExt;
    use rivu_protocol::{
        response::ViewResponse,
        test_support::{complete_test_handshake, read_test_request, reply_test_query},
        wire::{WireQuery, WireRequest},
    };
    use rivu_utils::test_support::socket_test_directory;
    use std::os::unix::net::UnixListener;

    let (_fixture_directory, runtime) = fixture();
    let directory = socket_test_directory();
    let listener =
        UnixListener::bind_addr(&rivu_protocol::wire::address(directory.path()).unwrap()).unwrap();
    let (started, active) = std::sync::mpsc::sync_channel(1);
    let (cancel_seen, cancelled) = std::sync::mpsc::sync_channel(1);
    let (release, resume) = std::sync::mpsc::sync_channel(1);
    let server = thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        complete_test_handshake(&mut stream);
        let mut previous_id = None;
        for track_id in 0..3 {
            let WireRequest::Query(query) = read_test_request(&mut stream) else {
                panic!("expected retained GUI query");
            };
            assert_ne!(previous_id, Some(query.id));
            previous_id = Some(query.id);
            assert!(matches!(query.query, WireQuery::Track { track_id: id } if id == track_id));
            if track_id < 2 {
                started.send(()).unwrap();
                assert!(matches!(
                    read_test_request(&mut stream),
                    WireRequest::CancelRead(id) if id == query.id
                ));
                cancel_seen.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            reply_test_query(
                &mut stream,
                QueryResponse {
                    revisions: Default::default(),
                    result: if track_id < 2 {
                        Err(QueryError::Cancelled)
                    } else {
                        Ok(ViewResponse::Track(None))
                    },
                },
            );
        }
    });
    let mut handle = runtime.handle.clone();
    let (sender, receiver) = async_channel::bounded(4);
    handle.queries = sender;
    let shared = Arc::clone(&handle.shared);
    let mut session = client_session_with_cancel(directory.path(), shared.stop.clone());
    session.bind_instance(1).unwrap();
    let worker = thread::spawn(move || query_worker(shared, session, receiver));

    let mut abandoned = Box::pin(handle.query_for_gui(Query::Track { track_id: 0 }));
    assert!(abandoned.as_mut().now_or_never().is_none());
    active.recv_timeout(Duration::from_secs(5)).unwrap();
    drop(abandoned);
    cancelled.recv_timeout(Duration::from_secs(5)).unwrap();

    let mut owner = QueryEpoch::default();
    let query = Query::Track { track_id: 1 };
    let submitted = query.stamp(handle.gui_snapshot().query_revisions_for(&query));
    let mut replaced = Box::pin(handle.query_if_current(query, owner.ticket()));
    assert!(replaced.as_mut().now_or_never().is_none());
    release.send(()).unwrap();
    active.recv_timeout(Duration::from_secs(5)).unwrap();
    owner.cancel();
    cancelled.recv_timeout(Duration::from_secs(5)).unwrap();
    // Logical retirement must not free this worker before the server's
    // physical completion, even though its result is already obsolete.
    assert!(replaced.as_mut().now_or_never().is_none());
    publish_track_metadata(&handle.shared, 1);
    release.send(()).unwrap();
    let response = futures::executor::block_on(replaced);
    assert!(matches!(response.result, Err(QueryError::Cancelled)));
    let query = Query::Track { track_id: 1 };
    assert_ne!(query.stamp(response.revisions), submitted);
    assert_eq!(
        query.stamp(response.revisions),
        query.stamp(handle.gui_snapshot().query_revisions_for(&query))
    );
    assert!(matches!(
        futures::executor::block_on(handle.query_for_gui(Query::Track { track_id: 2 })).result,
        Ok(ViewResponse::Track(None))
    ));
    handle.queries.close();
    worker.join().unwrap();
    server.join().unwrap();
}
