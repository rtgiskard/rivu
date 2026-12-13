use super::*;
use rivu_protocol::response::TaskLookup;

impl Core {
    /// Default-encoded frozen-run export, as `rivu processing graph export` requests it.
    fn processing_graph_export(&mut self, id: u64, node: GraphPort, path: PathBuf) -> Result<u64> {
        self.audio_export(AudioExportRequest {
            source: AudioExportSource::Frozen { id, target: node },
            path,
            encoding: AudioExportEncoding::default(),
            monitor_eq: None,
        })
    }
}

pub(super) fn source(directory: &Path) -> Vec<f32> {
    let samples = (0..4096)
        .flat_map(|i| {
            let v = (i as f32 * 0.07).sin() * 1.2;
            [v, -v * 0.5]
        })
        .collect::<Vec<_>>();
    rivu_audio::test_support::write_float_wav(
        &directory.join("1.wav"),
        2,
        48000,
        samples.iter().copied(),
    )
    .unwrap();
    samples
}

// Processing retains the last 32 terminal receipts, independently of scan history.
fn evict_processing_receipt(core: &mut Core, id: u64) {
    for _ in 0..32 {
        if !core.processing.history().any(|status| status.id == id) {
            return;
        }
        core.start_processing(1, ProcessingOperation::Speech, None)
            .unwrap();
        complete(core);
    }
    assert!(!core.processing.history().any(|status| status.id == id));
}

fn next_processing_event(core: &mut Core, timeout: Duration) -> Result<rivu_processing::Event> {
    core.processing.receiver.recv_timeout(timeout)
}

fn completion(core: &mut Core) -> rivu_processing::Event {
    loop {
        let event = next_processing_event(core, Duration::from_secs(10)).unwrap();
        if matches!(event, rivu_processing::Event::Finished { .. }) {
            return event;
        }
    }
}
fn complete(core: &mut Core) {
    loop {
        let event = next_processing_event(core, Duration::from_secs(10)).unwrap();
        core.processing_event(event);
        if core.processing.active_id().is_none() {
            break;
        }
    }
}

fn terminal_wait(core: &mut Core, id: u64) -> ProcessingTaskStatus {
    let (handle, requests) = super::task_wait::wait_handle(core);
    let mut wait = Box::pin(handle.wait_task(TaskTarget::Processing { id }));
    assert!(wait.as_mut().now_or_never().is_none());
    super::task_wait::dispatch_wait(core, &requests);
    let TaskOutcome::Processing(status) = wait.as_mut().now_or_never().unwrap().unwrap() else {
        panic!("expected processing outcome");
    };
    *status
}

fn pcm_samples(pcm: &audio::PcmAudio) -> Vec<f32> {
    let mut samples = vec![0.0; pcm.frames() as usize * usize::from(pcm.channels())];
    assert_eq!(pcm.read_frames(0, &mut samples) as u64, pcm.frames());
    samples
}

fn populate_stems(result: &mut rivu_processing::ProcessingResult) {
    let stem = result.outputs.denoised.clone().unwrap();
    result.outputs.vocals = Some(stem.clone());
    result.outputs.accompaniment = Some(stem);
    let status = result.status.outputs.as_mut().unwrap();
    status.vocals = true;
    status.accompaniment = true;
}

fn prepare_mix_with(
    core: &mut Core,
    set_stems: impl FnOnce(&mut rivu_processing::ProcessingResult),
) {
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    let mut event = completion(core);
    let rivu_processing::Event::Finished {
        result: Ok(result), ..
    } = &mut event
    else {
        panic!("native processing did not produce PCM");
    };
    set_stems(result);
    core.processing_event(event);
}

fn prepare_mix(core: &mut Core) {
    // Ownership and backpressure cases do not need a second PCM allocation.
    prepare_mix_with(core, populate_stems);
}

fn begin_mix(core: &mut Core, id: u64) {
    core.processing
        .start_mix(id, core.transport.generation, 0.0, 0.0)
        .unwrap();
}

#[test]
fn original_audio_export_is_a_fixed_source_snapshot_and_not_an_audition() {
    let (directory, mut core) = fixture();
    let original = source(directory.path());
    let destination = directory.path().join("original export.wav");
    let request = AudioExportRequest {
        source: AudioExportSource::Original { track_id: 1 },
        path: destination.clone(),
        encoding: AudioExportEncoding::default(),
        monitor_eq: None,
    };
    let id = core.audio_export(request.clone()).unwrap();
    let event = completion(&mut core);
    assert!(!destination.exists());
    assert_eq!(
        core.processing_status(id).unwrap().settings.audio_export,
        Some(request.clone())
    );
    core.processing_event(event);
    let status = core.processing_status(id).unwrap();
    assert_eq!(status.phase, ProcessingPhase::Complete);
    assert_eq!(status.graph_exported_path, Some(destination.clone()));
    assert_eq!(status.settings.audio_export, Some(request));
    assert!(!status.graph_actions_available);
    let mut reader = hound::WavReader::open(destination).unwrap();
    assert_eq!(
        reader
            .samples::<f32>()
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        original
    );
    assert!(core.processing.results().is_empty());
}

#[test]
fn retained_audio_export_writes_selected_output() {
    use rivu_protocol::model::ProcessingExportOutput;
    let (directory, mut core) = fixture();
    source(directory.path());
    prepare_mix_with(&mut core, |result| {
        populate_stems(result);
        let vocal = result.outputs.vocals.as_ref().unwrap();
        let mut backing = audio::PcmBuilder::new(
            vocal.sample_rate(),
            Arc::clone(vocal.layout()),
            audio::PcmBudget::new(65536),
        )
        .unwrap();
        for _ in 0..vocal.frames() {
            backing.push(&[0.75, -0.75]).unwrap();
        }
        result.outputs.accompaniment = Some(backing.finish().unwrap());
    });
    let result = core.processing.results().back().unwrap();
    let expected = pcm_samples(result.outputs.accompaniment.as_ref().unwrap());
    let destination = directory.path().join("accompaniment.wav");
    let request = AudioExportRequest {
        source: AudioExportSource::Result {
            id: result.id,
            output: ProcessingExportOutput::Accompaniment,
        },
        path: destination.clone(),
        encoding: AudioExportEncoding::default(),
        monitor_eq: None,
    };
    let id = core.audio_export(request.clone()).unwrap();
    let event = completion(&mut core);
    assert!(!destination.exists());
    core.processing_event(event);
    assert_eq!(
        core.processing_status(id).unwrap().phase,
        ProcessingPhase::Complete
    );
    let status = core.processing_status(id).unwrap();
    assert!(status.graph_run_id.is_none());
    assert!(status.settings.graph.is_none());
    assert!(status.settings.graph_target.is_none());
    let mut reader = hound::WavReader::open(&destination).unwrap();
    assert_eq!(
        reader
            .samples::<f32>()
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        expected
    );
    assert!(
        core.audio_export(request)
            .unwrap_err()
            .to_string()
            .contains("already exists")
    );
}

#[test]
fn current_graph_audio_export_rejects_stale_revision_before_starting() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let destination = directory.path().join("stale.wav");
    let revision = core.preferences.settings().processing_graph.revision;
    let error = core
        .audio_export(AudioExportRequest {
            source: AudioExportSource::Graph {
                track_id: 1,
                target: GraphPort { node: 2, port: 0 },
                revision: revision + 1,
            },
            path: destination.clone(),
            encoding: AudioExportEncoding::default(),
            monitor_eq: None,
        })
        .unwrap_err();
    assert!(error.to_string().contains("graph changed"));
    assert!(core.processing.active_id().is_none());
    assert!(!destination.exists());
}

#[test]
fn original_audio_export_cancelled_after_encoding_does_not_publish() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let destination = directory.path().join("cancelled original.wav");
    let id = core
        .audio_export(AudioExportRequest {
            source: AudioExportSource::Original { track_id: 1 },
            path: destination.clone(),
            encoding: AudioExportEncoding::default(),
            monitor_eq: None,
        })
        .unwrap();
    let event = completion(&mut core);
    core.cancel_processing(id).unwrap();
    core.processing_event(event);
    assert!(!destination.exists());
    assert_eq!(
        core.processing_status(id).unwrap().phase,
        ProcessingPhase::Cancelled
    );
    assert!(
        core.processing_status(id)
            .unwrap()
            .graph_exported_path
            .is_none()
    );
}

#[test]
fn processing_progress_is_authoritative_without_waking_terminal_state_interest() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let id = core
        .start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    core.publish();
    let (handle, _requests) = super::task_wait::wait_handle(&core);
    let terminal_sections = StateSections {
        processing: false,
        ..StateSections::ALL
    };
    let terminal = handle.subscribe_revisions(RevisionInterest::Sections(terminal_sections));
    let processing = handle.subscribe_revisions(RevisionInterest::Sections(StateSections {
        processing: true,
        ..Default::default()
    }));
    let full = handle.state(StateSections::ALL);
    assert!(full.processing.as_ref().unwrap().task.is_some());
    let before = full.revisions;
    let mut observed = rivu_protocol::response::ObservedState::new(1);
    observed.apply(1, full);
    let retained = observed.snapshot().processing.clone();

    core.processing
        .progress(id, 1, None, ProcessingPhase::Rendering);
    core.publish();
    assert_eq!(terminal.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(processing.try_recv(), Ok(()));
    assert_eq!(
        handle.state_revisions().changed_since(before),
        StateSections {
            processing: true,
            ..Default::default()
        }
    );
    let update = handle.state(StateSections {
        processing: true,
        ..Default::default()
    });
    assert!(update.system.is_none());
    observed.apply(1, update);
    assert_ne!(observed.snapshot().processing, retained);

    core.state.processing = None;
    core.publish();
    assert_eq!(terminal.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(processing.try_recv(), Err(mpsc::TryRecvError::Empty));
    observed.apply(
        1,
        handle.state(StateSections {
            processing: true,
            ..Default::default()
        }),
    );
    assert!(observed.snapshot().processing.is_some());

    core.state.system.shutting_down = true;
    core.publish();
    assert_eq!(terminal.try_recv(), Ok(()));
    assert!(
        handle
            .state(terminal_sections)
            .system
            .unwrap()
            .shutting_down
    );
}

fn mix_completion(core: &mut Core) -> rivu_processing::Event {
    let event = next_processing_event(core, Duration::from_secs(10)).unwrap();
    assert!(matches!(event, rivu_processing::Event::MixFinished { .. }));
    event
}

#[test]
fn mix_terminal_replaces_history_and_survives_current_and_history_eviction() {
    let (directory, mut core) = fixture();
    source(directory.path());
    prepare_mix(&mut core);
    let frozen = core.processing_status(1).unwrap();
    begin_mix(&mut core, 1);
    let event = mix_completion(&mut core);
    core.processing.cancel(1).unwrap();
    core.processing_event(event);
    let cancelled = core.processing_status(1).unwrap();
    assert_eq!(cancelled.phase, ProcessingPhase::Cancelled);
    assert_eq!(terminal_wait(&mut core, 1), cancelled);
    assert_eq!(cancelled.outputs, frozen.outputs);
    assert_eq!(cancelled.settings, frozen.settings);
    assert_eq!(core.processing.history().len(), 1);

    // A later successful Mix replaces the same receipt, rather than leaving the
    // old cancellation in history or creating another receipt for the same ID.
    begin_mix(&mut core, 1);
    complete(&mut core);
    let complete_status = core.processing_status(1).unwrap();
    assert_eq!(complete_status.phase, ProcessingPhase::Complete);
    assert!(complete_status.error.is_none());
    assert_eq!(core.processing.history().len(), 1);
    assert_eq!(core.processing.history().next().unwrap(), &complete_status);

    // Cancel once more so falling back to the original Complete is observable.
    begin_mix(&mut core, 1);
    let event = mix_completion(&mut core);
    core.processing.cancel(1).unwrap();
    core.processing_event(event);
    let latest = core.processing_status(1).unwrap();
    let pcm = core.processing.results()[0]
        .outputs
        .vocals
        .as_ref()
        .unwrap()
        .clone();
    core.processing
        .select_cached_audition(1, core.transport.generation, pcm, None);
    core.start_processing(1, ProcessingOperation::Speech, None)
        .unwrap();
    assert_eq!(core.processing_status(1).unwrap(), latest);
    assert_eq!(terminal_wait(&mut core, 1), latest);
    complete(&mut core);
    evict_processing_receipt(&mut core, 1);
    assert_eq!(core.processing.results().len(), 1);
    assert_eq!(core.processing_status(1).unwrap(), latest);
    assert_eq!(terminal_wait(&mut core, 1), latest);
}

#[test]
fn native_and_mix_worker_panics_commit_failure_finish_waits_and_release_admission() {
    for mixing in [false, true] {
        let (directory, mut core) = fixture();
        source(directory.path());
        if mixing {
            prepare_mix(&mut core);
            core.processing.panic_after_mix = true;
            begin_mix(&mut core, 1);
        } else {
            core.processing.panic_after_processing = true;
            core.start_processing(1, ProcessingOperation::Denoise, None)
                .unwrap();
        }
        let event = if mixing {
            mix_completion(&mut core)
        } else {
            completion(&mut core)
        };
        let (handle, requests) = super::task_wait::wait_handle(&core);
        let mut wait = Box::pin(handle.wait_task(TaskTarget::Processing { id: 1 }));
        assert!(wait.as_mut().now_or_never().is_none());
        core.business_event(dispatch::BusinessEvent::Request(
            requests.try_recv().unwrap(),
        ));
        // The real worker has unwound and sent its error, but the owner still
        // holds admission and must commit before any waiter can finish.
        assert!(wait.as_mut().now_or_never().is_none());
        core.processing_event(event);
        let TaskOutcome::Processing(status) = wait.as_mut().now_or_never().unwrap().unwrap() else {
            panic!("expected failed processing outcome");
        };
        assert_eq!(status.phase, ProcessingPhase::Failed);
        assert!(status.error.is_some());
        assert!(core.processing.active_id().is_none());
        assert_eq!(terminal_wait(&mut core, 1), *status);
        if mixing {
            assert!(core.processing.audition_id().is_none());
            assert!(core.processing_status(1).unwrap().outputs.unwrap().vocals);
        } else {
            assert!(core.processing.results().is_empty());
        }
        core.start_processing(1, ProcessingOperation::Denoise, None)
            .unwrap();
        let mut status = *status;
        status.outputs = None;
        status.graph_outputs.clear();
        assert_eq!(core.processing_status(1).unwrap(), status);
        complete(&mut core);
        assert_eq!(
            core.processing_status(2).unwrap().phase,
            ProcessingPhase::Complete
        );
        assert_eq!(terminal_wait(&mut core, 1), status);
    }
}

#[test]
fn shutdown_mix_retires_queued_output_and_keeps_latest_retained_outcome() {
    let (directory, mut core) = fixture();
    source(directory.path());
    prepare_mix(&mut core);
    let frozen = core.processing_status(1).unwrap();
    let retained_bytes = core.processing.memory_bytes();
    begin_mix(&mut core, 1);
    let event = mix_completion(&mut core);
    assert!(matches!(
        &event,
        rivu_processing::Event::MixFinished { result: Ok(_), .. }
    ));
    assert!(core.processing.sender.try_send(event).is_ok());
    core.shutdown_processing();
    assert_eq!(core.processing.memory_bytes(), retained_bytes);
    let cancelled = core.processing_status(1).unwrap();
    assert_eq!(cancelled.phase, ProcessingPhase::Cancelled);
    assert_eq!(cancelled.outputs, frozen.outputs);
    assert_eq!(cancelled.settings, frozen.settings);
    assert_eq!(core.processing.history().len(), 1);
    core.state.processing = None;
    assert_eq!(terminal_wait(&mut core, 1), cancelled);
    core.publish();
    assert_eq!(terminal_wait(&mut core, 1), cancelled);
}

fn recording_final_snapshot(
    core: &mut Core,
    snapshot: audio::AudioSnapshot,
) -> Receiver<AudioCommand> {
    let (commands, receive) = async_channel::bounded(64);
    let previous = core.engine.replace_commands(commands);
    let (record, recorded) = crossbeam_channel::unbounded();
    thread::spawn(move || {
        let _previous = previous;
        while let Ok(command) = receive.recv_blocking() {
            match command.command {
                AudioCommand::StopAndSnapshot(reply) => {
                    let (recorded_reply, _) = oneshot::channel();
                    let _ = record.send(AudioCommand::StopAndSnapshot(recorded_reply));
                    let _ = reply.send(snapshot);
                }
                command => {
                    let _ = record.send(command);
                }
            }
        }
    });
    recorded
}

#[test]
fn offline_job_preserves_native_float_frames_and_does_not_add_library_entries() {
    let (directory, mut core) = fixture();
    let expected = source(directory.path());
    let before = core.store.track_count().unwrap();
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    assert!(
        core.start_processing(1, ProcessingOperation::Denoise, None)
            .is_err()
    );
    complete(&mut core);
    let status = core.processing_status(1).unwrap();
    assert_eq!(status.phase, ProcessingPhase::Complete);
    assert_eq!(status.frames, Some(4096));
    assert!(status.outputs.unwrap().denoised);
    let actual = pcm_samples(
        core.processing.results()[0]
            .outputs
            .denoised
            .as_ref()
            .unwrap(),
    );
    assert_eq!(actual, expected);
    assert_eq!(core.store.track_count().unwrap(), before);
    assert_eq!(
        core.processing
            .status(core.processing.results()[0].id)
            .unwrap()
            .settings
            .denoise,
        core.preferences.settings().denoise
    );
}
#[test]
fn cancellation_after_physical_completion_still_prevents_publication() {
    let (directory, mut core) = fixture();
    source(directory.path());
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    let event = completion(&mut core);
    core.processing.cancel(1).unwrap();
    core.processing_event(event);
    assert_eq!(
        core.processing_status(1).unwrap().phase,
        ProcessingPhase::Cancelled
    );
    assert!(core.processing.results().is_empty());
}

#[test]
fn uncertain_database_rejects_held_processing_completion_before_source_read_or_export() {
    let (directory, mut core) = fixture_with_database(Some(10.0));
    source(directory.path());
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    let mut event = completion(&mut core);
    let destination = directory.path().join("must-not-publish.wav");
    if let rivu_processing::Event::Finished {
        result: Ok(result), ..
    } = &mut event
    {
        let temporary = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
        std::fs::write(temporary.path(), b"staged export").unwrap();
        result.pending_export = Some((temporary, destination.clone()));
    } else {
        panic!("expected successful physical processing completion");
    }
    core.database_outcome_uncertain();
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection
        .execute_batch("ALTER TABLE tracks RENAME TO quarantined_tracks")
        .unwrap();
    core.processing_event(event);
    let status = core.processing_status(1).unwrap();
    assert_eq!(status.phase, ProcessingPhase::Failed);
    assert!(
        status
            .error
            .as_deref()
            .unwrap()
            .contains("Database outcome is uncertain")
    );
    assert!(core.processing.active_id().is_none());
    assert!(core.processing.results().is_empty());
    assert!(!destination.exists());
}

#[test]
fn retained_pcm_and_statuses_are_bounded() {
    let (directory, mut core) = fixture();
    source(directory.path());
    for _ in 0..34 {
        core.start_processing(1, ProcessingOperation::Denoise, None)
            .unwrap();
        complete(&mut core);
    }
    assert_eq!(core.processing.results().len(), 4);
    assert_eq!(core.processing.history().len(), 32);
    assert!(core.processing_status(1).is_none());
    assert!(core.processing_status(3).unwrap().outputs.is_none());
    assert!(
        core.audition_processing(1, AuditionMode::Denoised, 0.0, 0.0)
            .is_err()
    );
    // Join physical reclamation without dropping the four retained results.
    core.processing.shutdown();
    let retained_bytes: u64 = core
        .processing
        .results()
        .iter()
        .filter_map(|result| result.outputs.denoised.as_ref())
        .map(audio::PcmAudio::retained_bytes)
        .sum();
    assert_eq!(core.processing.memory_bytes(), retained_bytes);
    assert_eq!(
        core.processing
            .results()
            .iter()
            .filter(|result| result.outputs.denoised.is_some())
            .count(),
        1
    );
}
#[test]
fn equalizer_preset_import_bounds_bytes_and_rejects_non_regular_inputs() {
    let (directory, mut core) = fixture();
    let path = directory.path().join("preset.json");
    let preset = rivu_dsp::equalizer::config::EqualizerConfig {
        preamp_db: -3.0,
        ..Default::default()
    };
    let mut bytes = serde_json::to_vec(&preset).unwrap();
    bytes.resize(65536, b' ');
    std::fs::write(&path, &bytes).unwrap();
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::ImportPreset {
            path: path.clone(),
            name: "bounded".into(),
            overwrite: false,
        },
    )
    .unwrap();
    let imported = core
        .preferences
        .settings()
        .equalizer_presets
        .iter()
        .find(|preset| preset.name == "bounded")
        .unwrap();
    assert_eq!(imported.config, preset);
    let accepted = (*core.preferences.settings()).clone();
    bytes.push(b' ');
    std::fs::write(&path, bytes).unwrap();
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::ImportPreset {
            path: path.clone(),
            name: "oversized".into(),
            overwrite: false,
        },
    )
    .unwrap_err();
    assert_eq!((*core.preferences.settings()), accepted);

    std::fs::remove_file(&path).unwrap();
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: name is a live NUL-terminated path; mkfifo retains no pointer.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let (completed, receive) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = core.equalizer_edit(
            core.state.revisions.configuration,
            EqualizerEdit::ImportPreset {
                path,
                name: "pipe".into(),
                overwrite: false,
            },
        );
        completed
            .send(((*core.preferences.settings()).clone(), result))
            .unwrap();
    });
    // Do not join on timeout: a regression must fail rather than hang the suite.
    let (config, result) = receive.recv_timeout(Duration::from_secs(2)).unwrap();
    worker.join().unwrap();
    result.unwrap_err();
    assert_eq!(config, accepted);
}

#[test]
fn equalizer_preset_export_publishes_complete_json_without_clobbering() {
    let (directory, mut core) = fixture();
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::PreampDb(-4.0),
    )
    .unwrap();
    let expected = core.preferences.settings().equalizer.clone();
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::SavePreset {
            name: "Reference".into(),
            overwrite: false,
        },
    )
    .unwrap();
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::PreampDb(-9.0),
    )
    .unwrap();
    let configuration = (*core.preferences.settings()).clone();
    let saved = std::fs::read(&core.state.configuration.config_path).unwrap();
    let exports = directory.path().join("exports");
    std::fs::create_dir(&exports).unwrap();
    let path = exports.join("preset.json");
    let export = |path| EqualizerEdit::ExportPreset {
        path,
        name: "Reference".into(),
    };
    core.equalizer_edit(core.state.revisions.configuration, export(path.clone()))
        .unwrap();
    let exported: rivu_dsp::equalizer::config::EqualizerConfig =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(exported, expected);
    assert_eq!(std::fs::read_dir(&exports).unwrap().count(), 1);

    std::fs::write(&path, b"created by another owner").unwrap();
    core.equalizer_edit(core.state.revisions.configuration, export(path.clone()))
        .unwrap_err();
    assert_eq!(std::fs::read(&path).unwrap(), b"created by another owner");
    assert_eq!(std::fs::read_dir(&exports).unwrap().count(), 1);
    let missing = exports.join("missing/preset.json");
    core.equalizer_edit(core.state.revisions.configuration, export(missing.clone()))
        .unwrap_err();
    assert!(!missing.parent().unwrap().exists());
    assert_eq!(std::fs::read_dir(&exports).unwrap().count(), 1);
    assert!(Arc::ptr_eq(core.preferences.settings(), &configuration));
    assert_eq!(
        std::fs::read(&core.state.configuration.config_path).unwrap(),
        saved
    );
}

#[cfg(target_os = "linux")]
#[test]
fn equalizer_preset_export_write_failure_leaves_no_final_or_temporary_file() {
    // File-size limits and signal dispositions are process-wide.
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }

    let (directory, mut core) = fixture();
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::SavePreset {
            name: "Reference".into(),
            overwrite: false,
        },
    )
    .unwrap();
    let exports = directory.path().join("exports");
    std::fs::create_dir(&exports).unwrap();
    let path = exports.join("preset.json");
    // SAFETY: pointers refer to initialized limits, and these process-wide
    // changes are confined to the child and restored immediately after export.
    let (limits, signal) = unsafe {
        let mut limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut limits), 0);
        let signal = libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        assert_ne!(signal, libc::SIG_ERR);
        let limited = libc::rlimit {
            rlim_cur: limits.rlim_cur.min(16),
            rlim_max: limits.rlim_max,
        };
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limited), 0);
        (limits, signal)
    };
    let result = core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::ExportPreset {
            path: path.clone(),
            name: "Reference".into(),
        },
    );
    // SAFETY: restore the limits and signal disposition captured above.
    unsafe {
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limits), 0);
        assert_ne!(libc::signal(libc::SIGXFSZ, signal), libc::SIG_ERR);
    }
    assert!(result.is_err());
    assert!(!path.exists());
    assert_eq!(std::fs::read_dir(&exports).unwrap().count(), 0);
}

#[test]
fn monitor_equalizer_edits_reject_stale_configuration_before_mutation() {
    let (_directory, mut core) = fixture();
    let _commands = recording_audio(&mut core);
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::AddBands { count: 2 },
    )
    .unwrap();
    core.publish();
    let stale_revision = core.state.revisions.configuration;
    core.equalizer_edit(stale_revision, EqualizerEdit::RemoveBand { index: 0 })
        .unwrap();
    core.publish();
    let current_revision = core.state.revisions.configuration;
    assert_ne!(current_revision, stale_revision);
    let baseline = Arc::clone(core.preferences.settings());
    let saved = std::fs::read(&core.state.configuration.config_path).unwrap();
    let edit = || EqualizerEdit::BandField {
        index: 0,
        field: EqBandEdit::GainDb(3.0),
    };
    let error = core.equalizer_edit(stale_revision, edit()).unwrap_err();
    assert!(error.to_string().contains("configuration changed"));
    assert!(Arc::ptr_eq(core.preferences.settings(), &baseline));
    assert_eq!(
        std::fs::read(&core.state.configuration.config_path).unwrap(),
        saved
    );
    core.equalizer_edit(current_revision, edit()).unwrap();
    assert_eq!(core.preferences.settings().equalizer.bands.len(), 1);
    assert_eq!(core.preferences.settings().equalizer.bands[0].gain_db, 3.0);
}

#[test]
fn equalizer_and_denoise_edits_merge_on_the_core_owner() {
    let (_directory, mut core) = fixture();
    let _commands = recording_audio(&mut core);
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::AddBand {
            band: rivu_dsp::equalizer::config::EqBand::default(),
        },
    )
    .unwrap();
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::BandField {
            index: 0,
            field: EqBandEdit::GainDb(3.0),
        },
    )
    .unwrap();
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::BandField {
            index: 0,
            field: EqBandEdit::FrequencyHz(2500.0),
        },
    )
    .unwrap();
    assert_eq!(core.preferences.settings().equalizer.bands[0].gain_db, 3.0);
    core.denoise_edit(DenoisePatch {
        strength: Some(2.0),
        spectral_gain_floor_db: Some(-18.5),
        ..Default::default()
    })
    .unwrap();
    core.denoise_edit(DenoisePatch {
        wet: Some(0.25),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(core.preferences.settings().denoise.strength, 2.0);
    assert_eq!(core.preferences.settings().denoise.wet, 0.25);
    assert_eq!(
        core.preferences.settings().denoise.spectral_gain_floor_db,
        -18.5
    );
}

#[test]
fn processing_toggle_intents_compose_with_stale_projection_and_absolute_edits() {
    for initial in [false, true] {
        for target in [
            ProcessingToggle::Bypass,
            ProcessingToggle::Hum,
            ProcessingToggle::Impulse,
            ProcessingToggle::SpeechPostFilter,
        ] {
            let (_directory, mut core) = fixture();
            let _commands = recording_audio(&mut core);
            let absolute = |value| match target {
                ProcessingToggle::Bypass => Command::ProcessingBypass { bypassed: value },
                ProcessingToggle::Hum => Command::DenoiseEdit {
                    patch: Box::new(DenoisePatch {
                        hum_enabled: Some(value),
                        ..Default::default()
                    }),
                },
                ProcessingToggle::Impulse => Command::DenoiseEdit {
                    patch: Box::new(DenoisePatch {
                        impulse_enabled: Some(value),
                        ..Default::default()
                    }),
                },
                ProcessingToggle::SpeechPostFilter => Command::NeuralEdit {
                    patch: Box::new(NeuralPatch {
                        speech_post_filter: Some(value),
                        ..Default::default()
                    }),
                },
            };
            core.command(absolute(initial)).unwrap();
            core.publish();
            let projected = core.shared.read().configuration.config.clone();
            let baseline = core.preferences.settings().clone();
            // Both intents were queued against exactly the same projection.
            let queued = [
                Command::ToggleProcessing { target },
                Command::ToggleProcessing { target },
            ];
            for command in queued {
                core.command(command).unwrap();
            }
            assert_eq!(core.preferences.settings(), &baseline);
            assert_eq!(core.shared.read().configuration.config, projected);
            assert_eq!(
                Config::load(&core.state.configuration.config_path).unwrap(),
                *baseline
            );

            // The absolute edit resets the value between the relative intents.
            for command in [
                Command::ToggleProcessing { target },
                absolute(initial),
                Command::ToggleProcessing { target },
            ] {
                core.command(command).unwrap();
            }
            let current = core.preferences.settings();
            let value = match target {
                ProcessingToggle::Bypass => current.processing_bypassed,
                ProcessingToggle::Hum => current.denoise.hum.enabled,
                ProcessingToggle::Impulse => current.denoise.impulse.enabled,
                ProcessingToggle::SpeechPostFilter => current.neural.speech_post_filter,
            };
            assert_eq!(value, !initial);
            let expected = current.clone();
            core.command(absolute(!initial)).unwrap();
            core.command(absolute(!initial)).unwrap();
            assert_eq!(core.preferences.settings(), &expected);
            assert_eq!(core.shared.read().configuration.config, projected);
            assert_eq!(
                Config::load(&core.state.configuration.config_path).unwrap(),
                *expected
            );
        }
    }
}

#[test]
fn processing_toggle_audio_rejection_does_not_commit_or_consume_the_toggle() {
    let (_directory, mut core) = fixture();
    let _commands = recording_audio(&mut core);
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::Enabled(true),
    )
    .unwrap();
    core.publish();
    let baseline = core.preferences.settings().clone();
    let saved = std::fs::read(&core.state.configuration.config_path).unwrap();
    let (commands, receive) = async_channel::bounded(1);
    commands
        .try_send(audio::QueuedAudioCommand::test_unfenced(
            AudioCommand::Volume(0.5),
        ))
        .unwrap();
    let _previous_commands = core.engine.replace_commands(commands);
    core.command(Command::ToggleProcessing {
        target: ProcessingToggle::Bypass,
    })
    .unwrap_err();
    assert_eq!(core.preferences.settings(), &baseline);
    assert_eq!(
        std::fs::read(&core.state.configuration.config_path).unwrap(),
        saved
    );
    assert!(matches!(
        receive.try_recv().unwrap().command,
        AudioCommand::Volume(0.5)
    ));
    assert!(receive.try_recv().is_err());
    core.command(Command::ToggleProcessing {
        target: ProcessingToggle::Bypass,
    })
    .unwrap();
    assert_eq!(
        core.preferences.settings().processing_bypassed,
        !baseline.processing_bypassed
    );
    assert!(matches!(receive.try_recv().unwrap().command,
        AudioCommand::Equalizer(config) if !config.enabled));
}
#[test]
fn page_parameter_patches_reject_all_fields_without_writing_partial_values() {
    use rivu_protocol::model::NeuralPatch;
    let (_directory, mut core) = fixture();
    let _commands = recording_audio(&mut core);
    core.denoise_edit(DenoisePatch {
        strength: Some(2.0),
        wet: Some(0.25),
        ..Default::default()
    })
    .unwrap();
    let baseline = (*core.preferences.settings()).clone();
    let saved = std::fs::read(&core.state.configuration.config_path).unwrap();
    assert!(
        core.denoise_edit(DenoisePatch {
            strength: Some(3.0),
            wet: Some(2.0),
            ..Default::default()
        })
        .is_err()
    );
    assert_eq!((*core.preferences.settings()), baseline);
    assert_eq!(
        std::fs::read(&core.state.configuration.config_path).unwrap(),
        saved
    );
    assert!(
        core.neural_edit(NeuralPatch {
            threads: Some(2),
            speech_wet_mix: Some(2.0),
            ..Default::default()
        })
        .is_err()
    );
    assert_eq!((*core.preferences.settings()), baseline);
    assert_eq!(
        std::fs::read(&core.state.configuration.config_path).unwrap(),
        saved
    );
    core.neural_edit(NeuralPatch {
        threads: Some(2),
        speech_wet_mix: Some(0.5),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(core.preferences.settings().neural.threads, 2);
    assert_eq!(core.preferences.settings().neural.speech_wet_mix, 0.5);
    assert_eq!(core.preferences.settings().denoise, baseline.denoise);
}

#[test]
fn preset_creation_and_replacement_have_explicit_non_upsert_preconditions() {
    let (directory, mut core) = fixture();
    let _commands = recording_audio(&mut core);
    let name = "Reference".to_owned();
    assert!(
        core.equalizer_edit(
            core.state.revisions.configuration,
            EqualizerEdit::SavePreset {
                name: name.clone(),
                overwrite: true
            }
        )
        .is_err()
    );
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::SavePreset {
            name: name.clone(),
            overwrite: false,
        },
    )
    .unwrap();
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::PreampDb(-6.0),
    )
    .unwrap();
    let baseline = (*core.preferences.settings()).clone();
    let saved = std::fs::read(&core.state.configuration.config_path).unwrap();
    assert!(
        core.equalizer_edit(
            core.state.revisions.configuration,
            EqualizerEdit::SavePreset {
                name: name.clone(),
                overwrite: false
            }
        )
        .is_err()
    );
    assert_eq!((*core.preferences.settings()), baseline);
    assert_eq!(
        std::fs::read(&core.state.configuration.config_path).unwrap(),
        saved
    );
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::SavePreset {
            name: name.clone(),
            overwrite: true,
        },
    )
    .unwrap();
    assert_eq!(
        core.preferences
            .settings()
            .equalizer_presets
            .iter()
            .find(|preset| preset.name == name)
            .unwrap()
            .config
            .preamp_db,
        -6.0
    );
    let path = directory.path().join("preset.json");
    let mut imported = core.preferences.settings().equalizer.clone();
    imported.preamp_db = -9.0;
    std::fs::write(&path, serde_json::to_vec(&imported).unwrap()).unwrap();
    let baseline = (*core.preferences.settings()).clone();
    assert!(
        core.equalizer_edit(
            core.state.revisions.configuration,
            EqualizerEdit::ImportPreset {
                path: path.clone(),
                name: name.clone(),
                overwrite: false
            }
        )
        .is_err()
    );
    assert!(
        core.equalizer_edit(
            core.state.revisions.configuration,
            EqualizerEdit::ImportPreset {
                path: path.clone(),
                name: "Missing".to_owned(),
                overwrite: true
            }
        )
        .is_err()
    );
    assert_eq!((*core.preferences.settings()), baseline);
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::ImportPreset {
            path,
            name: name.clone(),
            overwrite: true,
        },
    )
    .unwrap();
    let mut expected = baseline.equalizer_presets.clone();
    expected
        .iter_mut()
        .find(|preset| preset.name == name)
        .unwrap()
        .config = imported;
    assert_eq!(core.preferences.settings().equalizer_presets, expected);
}

#[test]
fn empty_equalizer_batches_use_log_uniform_neutral_cell_centers() {
    use rivu_dsp::equalizer::config::{EqBand, MAX_BANDS};
    for count in [1, 6, MAX_BANDS] {
        let (_directory, mut core) = fixture();
        let (commands, _receive) = async_channel::bounded(64);
        let _idle_commands = core.engine.replace_commands(commands);
        core.equalizer_edit(
            core.state.revisions.configuration,
            EqualizerEdit::AddBands { count },
        )
        .unwrap();
        let equalizer = &core.preferences.settings().equalizer;
        assert_eq!(equalizer.bands.len(), count);
        for (index, band) in equalizer.bands.iter().enumerate() {
            let expected_hz = 20.0 * 1000.0_f64.powf((index as f64 + 0.5) / count as f64);
            assert!((band.frequency_hz - expected_hz).abs() < 1e-8);
            assert_eq!(
                band,
                &EqBand {
                    frequency_hz: band.frequency_hz,
                    ..Default::default()
                }
            );
        }
        assert_eq!(
            Config::load(&core.state.configuration.config_path).unwrap(),
            *(*core.preferences.settings())
        );
    }
}

#[test]
fn equalizer_batches_fill_largest_log_gaps_without_rewriting_edited_bands() {
    use rivu_dsp::equalizer::config::{ChannelTarget, EqBand, EqualizerConfig, FilterKind};
    let (_directory, mut core) = fixture();
    let _commands = recording_audio(&mut core);
    let original = EqualizerConfig {
        enabled: false,
        preamp_db: -4.0,
        output_gain_db: 2.0,
        bands: vec![
            EqBand {
                kind: FilterKind::LowShelf,
                frequency_hz: 2000.0,
                gain_db: 4.0,
                q: 1.3,
                shelf_slope: 0.5,
                solo: true,
                channels: ChannelTarget::Selected(vec![0]),
                ..Default::default()
            },
            EqBand {
                enabled: false,
                kind: FilterKind::Notch,
                frequency_hz: 100.0,
                gain_db: -5.0,
                q: 2.0,
                stages: 2,
                ..Default::default()
            },
        ],
    };
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::Replace {
            config: original.clone(),
        },
    )
    .unwrap();
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::AddBands { count: 2 },
    )
    .unwrap();
    let equalizer = &core.preferences.settings().equalizer;
    assert_eq!(&equalizer.bands[..2], original.bands.as_slice());
    assert_eq!(equalizer.enabled, original.enabled);
    assert_eq!(equalizer.preamp_db, original.preamp_db);
    assert_eq!(equalizer.output_gain_db, original.output_gain_db);
    assert_eq!(equalizer.bands.len(), 4);
    for (band, expected_hz) in equalizer.bands[2..]
        .iter()
        .zip([200_000.0_f64.sqrt(), 40_000_000.0_f64.sqrt()])
    {
        assert!((band.frequency_hz - expected_hz).abs() < 1e-8);
        assert_eq!(
            band,
            &EqBand {
                frequency_hz: band.frequency_hz,
                ..Default::default()
            }
        );
    }
}

#[test]
fn resizing_equalizer_preserves_prefix_and_rejects_invalid_counts_atomically() {
    use rivu_dsp::equalizer::config::{EqBand, MAX_BANDS};
    let (_directory, mut core) = fixture();
    let (commands, receive) = async_channel::bounded(64);
    let _idle_commands = core.engine.replace_commands(commands);
    let first = EqBand {
        frequency_hz: 731.25,
        gain_db: -3.5,
        ..Default::default()
    };
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::AddBand {
            band: first.clone(),
        },
    )
    .unwrap();
    receive.try_recv().unwrap();
    for count in [3, 1, MAX_BANDS, 0] {
        core.equalizer_edit(
            core.state.revisions.configuration,
            EqualizerEdit::ResizeBands { count },
        )
        .unwrap();
        let eq = &core.preferences.settings().equalizer;
        assert_eq!(eq.bands.len(), count);
        if count > 0 {
            assert_eq!(eq.bands[0], first);
        }
        assert!(matches!(
            receive.try_recv().unwrap().command,
            AudioCommand::Equalizer(_)
        ));
        assert!(receive.try_recv().is_err());
        let saved: toml::Value = toml::from_str(
            &std::fs::read_to_string(&core.state.configuration.config_path).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["equalizer"]["bands"].as_array().unwrap().len(), count);
    }
    let baseline = (*core.preferences.settings()).clone();
    let saved = std::fs::read(&core.state.configuration.config_path).unwrap();
    for count in [MAX_BANDS + 1, usize::MAX] {
        assert!(
            core.equalizer_edit(
                core.state.revisions.configuration,
                EqualizerEdit::ResizeBands { count }
            )
            .is_err()
        );
        assert_eq!((*core.preferences.settings()), baseline);
        assert_eq!(
            std::fs::read(&core.state.configuration.config_path).unwrap(),
            saved
        );
        assert!(receive.try_recv().is_err());
    }
}

#[test]
fn invalid_equalizer_batch_counts_preserve_memory_disk_and_audio_atomically() {
    use rivu_dsp::equalizer::config::MAX_BANDS;
    let (_directory, mut core) = fixture();
    let (commands, receive) = async_channel::bounded(64);
    let _idle_commands = core.engine.replace_commands(commands);
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::AddBand {
            band: rivu_dsp::equalizer::config::EqBand::default(),
        },
    )
    .unwrap();
    assert!(matches!(
        receive.try_recv().unwrap().command,
        AudioCommand::Equalizer(_)
    ));
    let baseline = (*core.preferences.settings()).clone();
    let saved = std::fs::read(&core.state.configuration.config_path).unwrap();
    for count in [0, MAX_BANDS, MAX_BANDS + 1, usize::MAX] {
        assert!(
            core.equalizer_edit(
                core.state.revisions.configuration,
                EqualizerEdit::AddBands { count }
            )
            .is_err()
        );
        assert_eq!((*core.preferences.settings()), baseline);
        assert_eq!(
            std::fs::read(&core.state.configuration.config_path).unwrap(),
            saved
        );
        assert!(receive.try_recv().is_err());
    }
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::AddBands {
            count: MAX_BANDS - 1,
        },
    )
    .unwrap();
    assert_eq!(core.preferences.settings().equalizer.bands.len(), MAX_BANDS);
    assert!(matches!(
        receive.try_recv().unwrap().command,
        AudioCommand::Equalizer(_)
    ));
    let baseline = (*core.preferences.settings()).clone();
    let saved = std::fs::read(&core.state.configuration.config_path).unwrap();
    assert!(
        core.equalizer_edit(
            core.state.revisions.configuration,
            EqualizerEdit::AddBands { count: 1 }
        )
        .is_err()
    );
    assert_eq!((*core.preferences.settings()), baseline);
    assert_eq!(
        std::fs::read(&core.state.configuration.config_path).unwrap(),
        saved
    );
    assert!(receive.try_recv().is_err());
}

#[test]
fn equalizer_batch_generation_uses_current_track_rate_or_unknown_rate_fallback() {
    use rivu_dsp::equalizer::config::{MAX_BANDS, MAX_FREQUENCY_RATE_RATIO};
    for sample_rate in [0, 8000, 22050, 48000, 192000] {
        let (_directory, mut core) = fixture();
        let _commands = recording_audio(&mut core);
        let mut track = core.track(1).unwrap();
        track.sample_rate = sample_rate;
        core.state.current_track = Some(Arc::new(track));
        let maximum_hz = if sample_rate == 0 {
            20_000.0
        } else {
            20_000.0_f64.min(f64::from(sample_rate) * MAX_FREQUENCY_RATE_RATIO)
        };
        core.equalizer_edit(
            core.state.revisions.configuration,
            EqualizerEdit::AddBands { count: MAX_BANDS },
        )
        .unwrap();
        for (index, band) in core
            .preferences
            .settings()
            .equalizer
            .bands
            .iter()
            .enumerate()
        {
            let expected_hz =
                20.0 * (maximum_hz / 20.0).powf((index as f64 + 0.5) / MAX_BANDS as f64);
            assert!((band.frequency_hz - expected_hz).abs() < 1e-8);
            assert!((20.0..=maximum_hz).contains(&band.frequency_hz));
        }
    }
}

#[test]
fn rate_bounded_gap_filling_preserves_existing_out_of_range_bands() {
    use rivu_dsp::equalizer::config::{EqBand, MAX_FREQUENCY_RATE_RATIO};
    let (_directory, mut core) = fixture();
    let _commands = recording_audio(&mut core);
    let mut track = core.track(1).unwrap();
    track.sample_rate = 8000;
    core.state.current_track = Some(Arc::new(track));
    let original = EqBand {
        frequency_hz: 18_000.0,
        gain_db: 5.0,
        ..Default::default()
    };
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::AddBand {
            band: original.clone(),
        },
    )
    .unwrap();
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::AddBands { count: 3 },
    )
    .unwrap();
    let bands = &core.preferences.settings().equalizer.bands;
    assert_eq!(bands[0], original);
    let maximum_hz = 8000.0 * MAX_FREQUENCY_RATE_RATIO;
    assert!((bands[1].frequency_hz - (20.0 * maximum_hz).sqrt()).abs() < 1e-8);
    assert!(
        bands[1..].iter().all(|band| {
            (20.0..=maximum_hz).contains(&band.frequency_hz) && band.gain_db == 0.0
        })
    );
}

#[test]
fn unusable_equalizer_batch_frequency_range_is_rejected_atomically() {
    let (_directory, mut core) = fixture();
    let (commands, receive) = async_channel::bounded(64);
    let _idle_commands = core.engine.replace_commands(commands);
    let mut track = core.track(1).unwrap();
    track.sample_rate = 40;
    core.state.current_track = Some(Arc::new(track));
    let baseline = (*core.preferences.settings()).clone();
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::AddBands { count: 3 },
    )
    .unwrap_err();
    assert_eq!((*core.preferences.settings()), baseline);
    assert!(!core.state.configuration.config_path.exists());
    assert!(receive.try_recv().is_err());
}

#[test]
fn audition_preserves_queue_source_identity_and_cumulative_heard_stats() {
    let (directory, mut core) = fixture();
    source(directory.path());
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    complete(&mut core);
    let commands = recording_audio(&mut core);
    let queue_id = core.store.queue_id_at(0).unwrap().unwrap();
    core.start(queue_id, QueueHistory::Preserve).unwrap();
    loop {
        if matches!(
            commands.recv_timeout(Duration::from_secs(2)).unwrap(),
            AudioCommand::Load { .. }
        ) {
            break;
        }
    }
    core.transport.session.as_mut().unwrap().started = true;
    core.transport.session.as_mut().unwrap().heard = 2.5;
    core.transport.session.as_mut().unwrap().counted = true;
    core.state.playback.position = 0.04;
    let generation = core.transport.generation;
    let commands = recording_final_snapshot(
        &mut core,
        audio::AudioSnapshot {
            generation,
            position_seconds: 0.065,
            listened_seconds: 2.52,
        },
    );
    let source = core.state.current_track.clone();
    core.audition_processing(1, AuditionMode::Denoised, 0.0, 0.0)
        .unwrap();
    let command = loop {
        let command = commands.recv_timeout(Duration::from_secs(2)).unwrap();
        if matches!(command, AudioCommand::Audition { .. }) {
            break command;
        }
    };
    assert!(matches!(
        command,
        AudioCommand::Audition {
            range: None,
            pcm: Some(_),
            start_seconds: 0.065,
            listened_seconds: 2.52,
            source_info: Some(_),
            ..
        }
    ));
    assert_eq!(core.state.playback.position, 0.065);
    assert_eq!(core.state.current_track, source);
    assert_eq!(core.state.queue.current_id, Some(queue_id));
    assert!(core.transport.session.as_ref().unwrap().counted);
}

#[test]
fn repeated_cached_audition_rejections_preserve_selection_under_reclamation_backpressure() {
    let (directory, mut core) = fixture();
    source(directory.path());
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    complete(&mut core);
    let _commands = recording_audio(&mut core);
    core.audition_processing(1, AuditionMode::Denoised, 0.0, 0.0)
        .unwrap();
    let selected = core.processing.audition_projection();
    let generation = core.transport.generation;
    let retained = pcm_samples(
        core.processing.results()[0]
            .outputs
            .denoised
            .as_ref()
            .unwrap(),
    );
    let memory = core.processing.memory_bytes();
    let release = core.processing.hold_reclamation();
    let (commands, receive) = async_channel::bounded(1);
    let previous = core.engine.replace_commands(commands);
    for _ in 0..64 {
        assert!(
            core.command(Command::AuditionProcessing {
                id: 1,
                mode: AuditionMode::Denoised,
                vocal_gain_db: 0.0,
                accompaniment_gain_db: 0.0,
            })
            .is_err()
        );
    }
    assert!(receive.try_recv().is_err());
    assert_eq!(core.transport.generation, generation);
    assert_eq!(core.processing.audition_projection(), selected);
    assert_eq!(core.processing.memory_bytes(), memory);
    assert_eq!(
        pcm_samples(
            core.processing.results()[0]
                .outputs
                .denoised
                .as_ref()
                .unwrap()
        ),
        retained
    );
    core.engine.replace_commands(previous);
    release.send(()).unwrap();
}

#[test]
fn rejected_mix_audition_retires_new_pcm_without_releasing_retained_stems() {
    let (directory, mut core) = fixture();
    source(directory.path());
    prepare_mix(&mut core);
    let _commands = recording_audio(&mut core);
    let retained = core.processing.memory_bytes();
    let original_status = core.state.playback.status;
    let original_selection = core.state.queue.current_id;
    let original_generation = core.transport.generation;
    core.audition_processing(1, AuditionMode::Mix, 0.0, 0.0)
        .unwrap();
    let event = next_processing_event(&mut core, Duration::from_secs(10)).unwrap();
    assert!(matches!(
        event,
        rivu_processing::Event::MixFinished { result: Ok(_), .. }
    ));
    let rendered = core.processing.memory_bytes();
    assert!(rendered > retained);
    let release = core.processing.hold_reclamation();
    let (commands, receive) = async_channel::bounded(1);
    let previous = core.engine.replace_commands(commands);
    core.processing_event(event);
    assert_eq!(
        core.processing_status(1).unwrap().phase,
        ProcessingPhase::Failed
    );
    assert!(core.processing.audition_projection().is_none());
    assert!(receive.try_recv().is_err());
    assert_eq!(core.state.playback.status, original_status);
    assert_eq!(core.state.queue.current_id, original_selection);
    assert_eq!(core.transport.generation, original_generation);
    assert_eq!(core.processing.memory_bytes(), rendered);
    core.engine.replace_commands(previous);
    release.send(()).unwrap();
    core.shutdown_processing();
    assert_eq!(core.processing.memory_bytes(), retained);
    assert!(core.processing.results()[0].outputs.vocals.is_some());
    assert!(core.processing.results()[0].outputs.accompaniment.is_some());
}

#[test]
fn manifest_patch_distinguishes_json_clear_and_preserves_binary_absence() {
    let patch: NeuralPatch = serde_json::from_str(r#"{"speech_manifest":null}"#).unwrap();
    assert_eq!(patch.speech_manifest, Some(None));
    assert_eq!(patch.separation_manifest, None);
    let bytes = postcard::to_allocvec(&NeuralPatch::default()).unwrap();
    let patch: NeuralPatch = postcard::from_bytes(&bytes).unwrap();
    assert_eq!(patch.speech_manifest, None);
}

fn request_neural_activation(core: &mut Core, command: Command) -> oneshot::Receiver<CoreResponse> {
    let (reply, response) = oneshot::channel();
    assert!(
        core.business_event(dispatch::BusinessEvent::Request(Request {
            operation: Operation::Command(command),
            reply: Some(reply),
        }))
    );
    response
}

fn finish_neural_activation(
    core: &mut Core,
    mut response: oneshot::Receiver<CoreResponse>,
) -> CommandReceipt {
    let (_sender, requests) = mpsc::bounded(1);
    drive_until(core, requests, |event| {
        matches!(event, dispatch::BusinessEvent::NeuralActivation(_))
    });
    let Some(CoreResponse::Ack(receipt)) = response.try_recv().unwrap() else {
        panic!("expected activation receipt");
    };
    receipt
}

fn neural_activation_ack(core: &mut Core, command: Command) -> CommandReceipt {
    let response = request_neural_activation(core, command);
    finish_neural_activation(core, response)
}

fn write_activation_manifest(manifest: &Path, operation: &str, worker: &Path, interpreter: &Path) {
    std::fs::write(
        manifest,
        serde_json::json!({
            "operation": operation,
            "runtime": {
                "worker": worker.canonicalize().unwrap(),
                "model_manifest": manifest,
                "interpreter": std::path::absolute(interpreter).unwrap(),
            },
        })
        .to_string(),
    )
    .unwrap();
}

#[test]
fn neural_activation_rejects_stale_worker_and_keeps_the_first_model_usable() {
    let (directory, mut core) = fixture();
    let path = directory.path().canonicalize().unwrap();
    let worker = path.join("speech.sh");
    let manifest = path.join("speech.json");
    let interpreter = PathBuf::from("/bin/sh");
    std::fs::write(&worker, "cat >/dev/null && cat \"$0.frame\"\n").unwrap();
    write_activation_manifest(&manifest, "speech", &worker, &interpreter);
    let expected = source(directory.path());
    let response = serde_json::to_vec(&serde_json::json!({
        "version": 4, "task_id": "1", "type": "complete",
        "sample_rate": 48000, "channels": 2, "frames": expected.len() / 2,
        "outputs": {"speech": "input"},
        "model": {"id": "speech-fixture", "sha256": "a".repeat(64)},
    }))
    .unwrap();
    let mut frame = vec![0];
    frame.extend_from_slice(&(response.len() as u32).to_le_bytes());
    frame.extend_from_slice(&response);
    std::fs::write(worker.with_extension("sh.frame"), frame).unwrap();

    let separation = path.join("separation.json");
    let other_worker = path.join("separation.sh");
    std::fs::write(&other_worker, "exit 1\n").unwrap();
    write_activation_manifest(&separation, "separate", &other_worker, &interpreter);
    let speech = Command::NeuralActivate {
        activation: Box::new(NeuralActivation::Speech {
            manifest,
            runtime: Some(NeuralRuntime {
                worker,
                interpreter: interpreter.clone(),
            }),
        }),
    };
    let separate = Command::NeuralActivate {
        activation: Box::new(NeuralActivation::Separation {
            manifest: separation.clone(),
            runtime: NeuralRuntime {
                worker: other_worker.clone(),
                interpreter: interpreter.clone(),
            },
        }),
    };
    core.command(Command::NeuralEdit {
        patch: Box::new(NeuralPatch {
            speech_wet_mix: Some(0.0),
            ..Default::default()
        }),
    })
    .unwrap();
    let speech = request_neural_activation(&mut core, speech);
    let queued_separate = request_neural_activation(&mut core, separate.clone());
    assert!(finish_neural_activation(&mut core, speech).is_success());
    let baseline = Arc::clone(core.preferences.settings());
    let config_path = core.state.configuration.config_path.clone();
    let saved = std::fs::read(&config_path).unwrap();
    let receipt = finish_neural_activation(&mut core, queued_separate);
    assert!(
        receipt
            .error()
            .unwrap()
            .contains("replace the shared worker")
    );
    assert!(Arc::ptr_eq(core.preferences.settings(), &baseline));
    assert_eq!(std::fs::read(&config_path).unwrap(), saved);

    let id = core
        .start_processing(1, ProcessingOperation::Speech, None)
        .unwrap();
    complete(&mut core);
    let status = core.processing_status(id).unwrap();
    assert_eq!(status.phase, ProcessingPhase::Complete, "{status:?}");
    assert_eq!(status.model_id.as_deref(), Some("speech-fixture"));
    let result = core.processing.results()[0]
        .outputs
        .denoised
        .as_ref()
        .unwrap();
    assert_eq!(pcm_samples(result), expected);

    let separate = request_neural_activation(&mut core, separate);
    let patch = serde_json::from_str(r#"{"speech_manifest":null,"threads":4}"#).unwrap();
    core.command(Command::NeuralEdit { patch }).unwrap();
    assert!(finish_neural_activation(&mut core, separate).is_success());
    let neural = &core.preferences.settings().neural;
    assert_eq!(neural.speech_manifest, None);
    assert_eq!(neural.speech_interpreter, interpreter);
    assert_eq!(neural.separation_manifest, Some(separation));
    assert_eq!(neural.worker, other_worker);
    assert_eq!(neural.threads, 4);
}

#[test]
fn neural_activation_allows_the_same_worker_and_native_speech() {
    let (directory, mut core) = fixture();
    let directory = directory.path().canonicalize().unwrap();
    let worker = directory.join("worker.py");
    let alias = directory.join("alias.py");
    let replacement = directory.join("other.py");
    let speech = directory.join("speech.json");
    let other_speech = directory.join("other_speech.json");
    let native = directory.join("native.json");
    let separation = directory.join("separation.json");
    let other_separation = directory.join("other_separation.json");
    let speech_interpreter = Path::new("/bin/sh");
    let separation_interpreter = Path::new("/bin/cat");
    std::fs::write(&worker, "").unwrap();
    std::fs::write(&replacement, "").unwrap();
    std::os::unix::fs::symlink(&worker, &alias).unwrap();
    write_activation_manifest(&speech, "speech", &worker, speech_interpreter);
    write_activation_manifest(&separation, "separate", &worker, separation_interpreter);
    write_activation_manifest(&other_speech, "speech", &replacement, speech_interpreter);
    write_activation_manifest(
        &other_separation,
        "separate",
        &replacement,
        separation_interpreter,
    );
    std::fs::write(&native, r#"{"operation":"speech","backend":"onnx"}"#).unwrap();

    let activate_speech = |manifest, runtime| Command::NeuralActivate {
        activation: Box::new(NeuralActivation::Speech { manifest, runtime }),
    };
    let activate_separation = |manifest, worker| Command::NeuralActivate {
        activation: Box::new(NeuralActivation::Separation {
            manifest,
            runtime: NeuralRuntime {
                worker,
                interpreter: separation_interpreter.into(),
            },
        }),
    };
    let speech_response = request_neural_activation(
        &mut core,
        activate_speech(
            speech.clone(),
            Some(NeuralRuntime {
                worker,
                interpreter: speech_interpreter.into(),
            }),
        ),
    );
    let shared_separation = request_neural_activation(
        &mut core,
        activate_separation(separation.clone(), alias.clone()),
    );
    assert!(finish_neural_activation(&mut core, speech_response).is_success());
    assert!(finish_neural_activation(&mut core, shared_separation).is_success());
    let neural = &core.preferences.settings().neural;
    assert_eq!(neural.speech_manifest, Some(speech));
    assert_eq!(neural.separation_manifest.as_ref(), Some(&separation));
    assert_eq!(neural.worker, alias);

    let receipt = neural_activation_ack(
        &mut core,
        activate_speech(
            other_speech,
            Some(NeuralRuntime {
                worker: replacement.clone(),
                interpreter: speech_interpreter.into(),
            }),
        ),
    );
    assert!(
        receipt
            .error()
            .unwrap()
            .contains("replace the shared worker")
    );

    assert!(neural_activation_ack(&mut core, activate_speech(native.clone(), None)).is_success());
    let neural = &core.preferences.settings().neural;
    assert_eq!(neural.worker, alias);
    assert_eq!(neural.speech_interpreter.as_path(), speech_interpreter);
    assert!(
        neural_activation_ack(
            &mut core,
            activate_separation(other_separation.clone(), replacement.clone()),
        )
        .is_success()
    );
    let neural = &core.preferences.settings().neural;
    assert_eq!(neural.speech_manifest, Some(native));
    assert_eq!(neural.separation_manifest, Some(other_separation));
    assert_eq!(neural.worker, replacement);
}

#[test]
fn neural_activation_rejects_python_manifest_without_its_bound_runtime() {
    let (directory, mut core) = fixture();
    let directory = directory.path().canonicalize().unwrap();
    let manifest = directory.join("speech.json");
    let worker = directory.join("worker.py");
    let mismatched_worker = directory.join("other.py");
    let interpreter = Path::new("/bin/sh");
    for path in [&worker, &mismatched_worker] {
        std::fs::write(path, "").unwrap();
    }
    write_activation_manifest(&manifest, "speech", &worker, interpreter);
    let baseline = Arc::clone(core.preferences.settings());
    for (runtime, expected) in [
        (None, "does not match native speech activation"),
        (
            Some(NeuralRuntime {
                worker: mismatched_worker,
                interpreter: interpreter.into(),
            }),
            "differs from the provisioned model runtime",
        ),
    ] {
        let receipt = neural_activation_ack(
            &mut core,
            Command::NeuralActivate {
                activation: Box::new(NeuralActivation::Speech {
                    manifest: manifest.clone(),
                    runtime,
                }),
            },
        );
        assert!(receipt.error().unwrap().contains(expected));
        assert!(Arc::ptr_eq(core.preferences.settings(), &baseline));
        assert!(!core.state.configuration.config_path.exists());
    }
}

#[test]
fn audition_starts_original_queue_identity_without_creating_processed_tracks() {
    let (directory, mut core) = fixture();
    source(directory.path());
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    complete(&mut core);
    let before = core.store.track_count().unwrap();
    let commands = recording_audio(&mut core);
    core.audition_processing(1, AuditionMode::Denoised, 0.0, 0.0)
        .unwrap();
    assert_eq!(core.state.current_track.as_ref().unwrap().id, 1);
    assert_eq!(core.state.playback.status, PlaybackStatus::Paused);
    assert_eq!(core.store.track_count().unwrap(), before);
    let command = loop {
        let command = commands.recv_timeout(Duration::from_secs(2)).unwrap();
        if matches!(command, AudioCommand::Audition { .. }) {
            break command;
        }
    };
    assert!(matches!(
        command,
        AudioCommand::Audition {
            start_seconds: 0.0,
            listened_seconds: 0.0,
            paused: true,
            ..
        }
    ));
}

#[test]
fn decoder_hint_change_rejects_retained_auditions_before_starting_playback() {
    let (directory, mut core) = fixture();
    source(directory.path());
    core.edit_track(1, None, None, None, Some(DecoderHint::Auto), None)
        .unwrap();
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    complete(&mut core);
    core.command(Command::EditTrack {
        track_id: 1,
        title: None,
        artist: None,
        album: None,
        decoder_hint: Some(DecoderHint::Native),
        release_date: None,
    })
    .unwrap();
    let generation = core.transport.generation;
    let current = core.state.queue.current_id;
    for mode in [
        AuditionMode::Original,
        AuditionMode::Denoised,
        AuditionMode::Mix,
    ] {
        core.audition_processing(1, mode, 0.0, 0.0).unwrap_err();
        assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
        assert_eq!(core.state.queue.current_id, current);
        assert_eq!(core.transport.generation, generation);
        assert!(core.processing.active_id().is_none());
    }
}

#[test]
fn decoder_hint_change_before_mix_handoff_discards_the_rendered_mix() {
    let (directory, mut core) = fixture();
    source(directory.path());
    core.edit_track(1, None, None, None, Some(DecoderHint::Auto), None)
        .unwrap();
    prepare_mix(&mut core);
    let retained_bytes = core.processing.memory_bytes();
    let _commands = recording_audio(&mut core);
    core.audition_processing(1, AuditionMode::Mix, 0.0, 0.0)
        .unwrap();
    let event = next_processing_event(&mut core, Duration::from_secs(10)).unwrap();
    assert!(matches!(
        &event,
        rivu_processing::Event::MixFinished { result: Ok(_), .. }
    ));
    core.command(Command::EditTrack {
        track_id: 1,
        title: None,
        artist: None,
        album: None,
        decoder_hint: Some(DecoderHint::Native),
        release_date: None,
    })
    .unwrap();
    let generation = core.transport.generation;
    core.processing_event(event);
    assert_eq!(
        core.processing_status(1).unwrap().phase,
        ProcessingPhase::Failed
    );
    assert!(core.processing.audition_id().is_none());
    assert_eq!(core.transport.generation, generation);
    core.processing.shutdown();
    assert_eq!(core.processing.memory_bytes(), retained_bytes);
}

#[test]
fn background_mix_applies_actual_gains_without_clipping_or_new_track_identity() {
    let (directory, mut core) = fixture();
    let original = source(directory.path());
    prepare_mix_with(&mut core, |result| {
        populate_stems(result);
        let vocal = result.outputs.vocals.as_ref().unwrap();
        let mut backing = audio::PcmBuilder::new(
            vocal.sample_rate(),
            Arc::clone(vocal.layout()),
            audio::PcmBudget::new(65536),
        )
        .unwrap();
        for _ in 0..vocal.frames() {
            backing.push(&[0.75, -0.75]).unwrap();
        }
        result.outputs.accompaniment = Some(backing.finish().unwrap());
    });
    let _commands = recording_audio(&mut core);
    core.audition_processing(1, AuditionMode::Mix, -6.0, 0.0)
        .unwrap();
    let event = next_processing_event(&mut core, Duration::from_secs(10)).unwrap();
    assert!(matches!(event, rivu_processing::Event::MixFinished { .. }));
    core.processing_event(event);
    let mixed = core.processing.audition_pcm().unwrap();
    let actual = pcm_samples(&mixed);
    assert_eq!(actual.len(), original.len());
    let vocal_gain = 10.0_f32.powf(-6.0 / 20.0);
    for ((actual, vocal), backing) in actual
        .iter()
        .zip(&original)
        .zip([0.75, -0.75].into_iter().cycle())
    {
        assert!((actual - (vocal * vocal_gain + backing)).abs() < 2e-6);
    }
    assert!(actual.iter().any(|sample| sample.abs() > 1.0));
    assert_eq!(core.state.current_track.as_ref().unwrap().id, 1);
    core.processing_bypass(true, &mut None).unwrap();
    assert_eq!(core.processing.audition_id(), Some(1));
    core.processing_bypass(false, &mut None).unwrap();
    let resumed = core.processing.audition_pcm().unwrap();
    assert_eq!(pcm_samples(&resumed), actual);
}

#[test]
fn rejected_invalid_profile_preserves_retained_pcm_and_availability() {
    let (directory, mut core) = fixture();
    let expected = source(directory.path());
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    complete(&mut core);
    let retained = core.processing_status(1).unwrap();
    let bytes = core.processing.memory_bytes();
    assert!(
        core.start_processing(
            1,
            ProcessingOperation::Denoise,
            Some(NoiseSelection {
                start_seconds: 1.0,
                end_seconds: 0.0,
            })
        )
        .is_err()
    );
    assert!(core.processing.active_id().is_none());
    assert_eq!(core.processing.memory_bytes(), bytes);
    assert_eq!(core.processing_status(1).unwrap(), retained);
    assert_eq!(core.processing.history().next_back().unwrap(), &retained);
    assert_eq!(
        pcm_samples(
            core.processing.results()[0]
                .outputs
                .denoised
                .as_ref()
                .unwrap()
        ),
        expected
    );
    let _commands = recording_audio(&mut core);
    assert_eq!(
        core.audition_processing(1, AuditionMode::Denoised, 0.0, 0.0)
            .unwrap(),
        None
    );
}

#[test]
fn profile_mode_requires_an_explicit_noise_selection_and_preserves_frame_count() {
    let (directory, mut core) = fixture();
    source(directory.path());
    edit_preferences(&mut core, |config| {
        config.denoise.mode = rivu_dsp::denoise::DenoiseMode::Profile
    });
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    complete(&mut core);
    assert_eq!(
        core.processing_status(1).unwrap().phase,
        ProcessingPhase::Failed
    );
    core.start_processing(
        1,
        ProcessingOperation::Denoise,
        Some(NoiseSelection {
            start_seconds: 0.0,
            end_seconds: 0.06,
        }),
    )
    .unwrap();
    complete(&mut core);
    let status = core.processing_status(2).unwrap();
    assert_eq!(status.phase, ProcessingPhase::Complete);
    assert_eq!(status.frames, Some(4096));
}

#[test]
fn rendered_descriptor_rejects_symlink_target_round_trip() {
    use std::{os::unix::fs::symlink, sync::atomic::AtomicBool};
    let directory = tempfile::tempdir().unwrap();
    source(directory.path());
    let alternate = directory.path().join("alternate.wav");
    rivu_audio::test_support::write_float_wav(&alternate, 2, 48_000, [0.125; 128]).unwrap();
    let alias = directory.path().join("source.wav");
    symlink(directory.path().join("1.wav"), &alias).unwrap();
    let admitted = rivu_processing::SourceStamp::read(&alias).unwrap();
    std::fs::remove_file(&alias).unwrap();
    symlink(&alternate, &alias).unwrap();
    let renderer = audio::SourceRenderer::open(
        &alias,
        None,
        DecoderHint::Native,
        1,
        false,
        &AtomicBool::new(false),
    )
    .unwrap();
    let identity = renderer.format().source_identity;
    let rendered = renderer
        .render_pcm(audio::PcmBudget::new(1024 * 1024), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(rendered.frames(), 64);
    std::fs::remove_file(&alias).unwrap();
    symlink(directory.path().join("1.wav"), &alias).unwrap();
    assert_eq!(
        rivu_processing::SourceStamp::read(&alias).unwrap(),
        admitted
    );
    assert!(admitted.validate_rendered(identity).is_err());
}

#[test]
fn retained_audition_remains_queryable_after_terminal_history_eviction() {
    let (directory, mut core) = fixture();
    source(directory.path());
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    complete(&mut core);
    let _commands = recording_audio(&mut core);
    core.audition_processing(1, AuditionMode::Denoised, 0.0, 0.0)
        .unwrap();
    let retained = pcm_samples(
        core.processing.results()[0]
            .outputs
            .denoised
            .as_ref()
            .unwrap(),
    );
    for _ in 0..33 {
        core.start_processing(1, ProcessingOperation::Denoise, None)
            .unwrap();
        complete(&mut core);
    }
    assert!(!core.processing.history().any(|status| status.id == 1));
    let TaskLookup::Found(TaskOutcome::Processing(task)) =
        core.lookup_task(TaskTarget::Processing { id: 1 })
    else {
        panic!("Retained audition disappeared from its query");
    };
    assert_eq!(task.phase, ProcessingPhase::Complete);
    assert!(task.outputs.unwrap().denoised);
    let result = core
        .processing
        .results()
        .iter()
        .find(|result| result.id == 1)
        .unwrap();
    assert_eq!(
        pcm_samples(result.outputs.denoised.as_ref().unwrap()),
        retained
    );
    core.audition_processing(1, AuditionMode::Original, 0.0, 0.0)
        .unwrap();
}

fn assert_no_neural_interpreter_children() {
    let mut status = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
    // SAFETY: status is writable; WNOHANG cannot block and WNOWAIT never reaps.
    // This isolated runner has no direct child other than the interpreter.
    let observed = unsafe {
        libc::waitid(
            libc::P_ALL,
            0,
            status.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    let error = std::io::Error::last_os_error();
    assert_eq!(observed, -1, "interpreter remained live or unreaped");
    assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
}

fn neural_retirement_lifeline() -> (
    std::os::unix::net::UnixStream,
    std::os::unix::net::UnixStream,
) {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    let mut action = std::mem::MaybeUninit::<libc::sigaction>::uninit();
    // SAFETY: a null action only queries the current disposition.
    assert_eq!(
        unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), action.as_mut_ptr()) },
        0
    );
    // SAFETY: sigaction initialized action on success.
    let action = unsafe { action.assume_init() };
    assert_eq!(
        action.sa_sigaction,
        libc::SIG_DFL,
        "SIGCHLD must not be reaped independently"
    );
    assert_eq!(action.sa_flags & libc::SA_NOCLDWAIT, 0);
    assert_no_neural_interpreter_children();

    let (inherited, peer) = UnixStream::pair().unwrap();
    // UnixStream::pair sets CLOEXEC on both ends. Only the worker endpoint may
    // survive exec; the un-cloned peer stays owned exclusively by this runner.
    // SAFETY: inherited owns a valid descriptor throughout these fcntl calls.
    let flags = unsafe { libc::fcntl(inherited.as_raw_fd(), libc::F_GETFD) };
    assert_ne!(flags, -1);
    // SAFETY: peer owns a valid descriptor and must never be inherited.
    let peer_flags = unsafe { libc::fcntl(peer.as_raw_fd(), libc::F_GETFD) };
    assert_ne!(peer_flags, -1);
    assert_ne!(peer_flags & libc::FD_CLOEXEC, 0);
    assert_eq!(
        unsafe {
            libc::fcntl(
                inherited.as_raw_fd(),
                libc::F_SETFD,
                flags & !libc::FD_CLOEXEC,
            )
        },
        0
    );
    (inherited, peer)
}

#[test]
fn neural_cancellation_reaps_interpreter_that_closed_stdout_without_exiting() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    neural_cancellation_fixture("exec 1>&-", "IFS= read -r lifeline", "stdout EOF");
}

#[test]
fn neural_cancellation_wakes_silent_interpreter_without_pipe_events() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    neural_cancellation_fixture("", "IFS= read -r lifeline", "silent interpreter");
}

#[test]
fn neural_cancellation_wakes_after_both_output_pipes_close() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    neural_cancellation_fixture(
        "exec 1>&- 2>&-",
        "IFS= read -r lifeline",
        "both output EOFs",
    );
}

#[test]
fn neural_cancellation_remains_bounded_under_stderr_backpressure() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    // More than Linux's maximum default pipe capacity before the ready marker:
    // cancellation cannot pass this fixture without exercising the stderr drain.
    neural_cancellation_fixture(
        "i=0; while [ \"$i\" -lt 256 ]; do printf '%8192s' x >&2; i=$((i + 1)); done",
        "while :; do printf '%8192s' x >&2; done",
        "continuous stderr backpressure",
    );
}

fn neural_cancellation_fixture(close_outputs: &str, wait: &str, description: &str) {
    use std::os::fd::AsRawFd;

    let (directory, mut core) = fixture();
    // Declared after Core: failures close the lifeline before Core joins.
    let lifeline = neural_retirement_lifeline();
    let inherited_fd = lifeline.0.as_raw_fd();
    source(directory.path());
    let worker = directory.path().join("close_stdout.sh");
    std::fs::write(
        &worker,
        format!(
            ": <&{inherited_fd} || exit 1\n{close_outputs}\nprintf ready > \"${{0%/*}}/worker.ready\"\n{wait} <&{inherited_fd}\n"
        ),
    )
    .unwrap();
    let manifest = directory.path().join("manifest.json");
    std::fs::write(&manifest, "{}").unwrap();
    edit_preferences(&mut core, |config| {
        config.neural.worker = worker;
        config.neural.speech_interpreter = "/bin/sh".into();
        config.neural.speech_manifest = Some(manifest);
    });
    core.command(Command::StartProcessing {
        track_id: 1,
        operation: ProcessingOperation::Speech,
        profile: None,
    })
    .unwrap();
    let ready = directory.path().join("worker.ready");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if matches!(std::fs::read_to_string(&ready), Ok(contents) if contents == "ready") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Interpreter did not reach the {description} fixture"
        );
        thread::yield_now();
    }
    core.command(Command::CancelProcessing { id: 1 }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let event = loop {
        match core
            .processing
            .receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(event @ rivu_processing::Event::Finished { .. }) => break Some(event),
            Ok(event) => core.processing_event(event),
            Err(_) => break None,
        }
    };
    assert!(event.is_some(), "Cancellation stalled with {description}");
    // Observe before applying Finished or retiring Core, without reaping a
    // zombie or releasing the lifeline that keeps a live interpreter blocked.
    assert_no_neural_interpreter_children();
    core.processing_event(event.unwrap());
    assert_eq!(
        core.processing_status(1).unwrap().phase,
        ProcessingPhase::Cancelled
    );
}

#[test]
fn neural_unwind_reaps_live_interpreter_before_failure_event_and_owner_retirement() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    use std::os::fd::AsRawFd;

    let (directory, mut core) = fixture();
    // Keep both ends through async spawn and assertions. Unwind closes these
    // before Core joins; runner death also closes the sole peer immediately.
    let lifeline = neural_retirement_lifeline();
    let inherited_fd = lifeline.0.as_raw_fd();
    source(directory.path());
    let worker = directory.path().join("panic_progress.sh");
    let progress = serde_json::json!({
        "version": rivu_processing::WORKER_EVENT_VERSION,
        "task_id": "1",
        "type": "progress",
        "completed": 0,
    })
    .to_string();
    let mut header = String::from("\\000");
    for byte in (progress.len() as u32).to_le_bytes() {
        header.push_str(&format!("\\{byte:03o}"));
    }
    std::fs::write(
        &worker,
        format!(
            ": <&{inherited_fd} || exit 1\nprintf '{header}'\nprintf '%s' '{progress}'\nIFS= read -r lifeline <&{inherited_fd}\n"
        ),
    )
    .unwrap();
    let manifest = directory.path().join("manifest.json");
    std::fs::write(&manifest, "{}").unwrap();
    edit_preferences(&mut core, |config| {
        config.neural.worker = worker;
        config.neural.speech_interpreter = "/bin/sh".into();
        config.neural.speech_manifest = Some(manifest);
    });
    let panic_triggered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    core.processing.panic_on_neural_progress = Some(Arc::clone(&panic_triggered));
    core.command(Command::StartProcessing {
        track_id: 1,
        operation: ProcessingOperation::Speech,
        profile: None,
    })
    .unwrap();
    let (handle, requests) = super::task_wait::wait_handle(&core);
    let mut wait = Box::pin(handle.wait_task(TaskTarget::Processing { id: 1 }));
    assert!(wait.as_mut().now_or_never().is_none());
    core.business_event(dispatch::BusinessEvent::Request(
        requests.try_recv().unwrap(),
    ));
    let event = completion(&mut core);
    assert!(
        panic_triggered.load(std::sync::atomic::Ordering::Acquire),
        "neural progress must trigger the injected panic before terminal delivery"
    );
    // The validated descriptor and retained peer keep the shell alive until a
    // real progress event triggers unwind. Reaping must precede this failure
    // event, not just the next admission or final owner shutdown.
    assert_no_neural_interpreter_children();
    assert!(core.processing.active_id().is_some());
    assert!(wait.as_mut().now_or_never().is_none());
    core.processing_event(event);
    let TaskOutcome::Processing(status) = wait.as_mut().now_or_never().unwrap().unwrap() else {
        panic!("expected processing failure");
    };
    assert_eq!(status.phase, ProcessingPhase::Failed);
    assert!(core.processing.active_id().is_none());
    assert!(core.processing.results().is_empty());
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    complete(&mut core);
    assert_eq!(
        core.processing_status(2).unwrap().phase,
        ProcessingPhase::Complete
    );
}

#[test]
fn audition_rejects_stop_snapshot_from_another_generation() {
    let (directory, mut core) = fixture();
    source(directory.path());
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    complete(&mut core);
    let commands = recording_audio(&mut core);
    let queue_id = core.store.queue_id_at(0).unwrap().unwrap();
    core.start(queue_id, QueueHistory::Preserve).unwrap();
    loop {
        if matches!(
            commands.recv_timeout(Duration::from_secs(2)).unwrap(),
            AudioCommand::Load { .. }
        ) {
            break;
        }
    }
    let generation = core.transport.generation + 1;
    let _commands = recording_final_snapshot(
        &mut core,
        audio::AudioSnapshot {
            generation,
            position_seconds: 0.065,
            listened_seconds: 2.52,
        },
    );
    core.audition_processing(1, AuditionMode::Denoised, 0.0, 0.0)
        .unwrap_err();
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
}

#[test]
fn relative_band_edits_merge_repeated_steps_without_restoring_the_other_axis() {
    let (_directory, mut core) = fixture();
    let _commands = recording_audio(&mut core);
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::AddBand {
            band: rivu_dsp::equalizer::config::EqBand::default(),
        },
    )
    .unwrap();
    for _ in 0..2 {
        core.equalizer_edit(
            core.state.revisions.configuration,
            EqualizerEdit::BandField {
                index: 0,
                field: EqBandEdit::GainSteps(1),
            },
        )
        .unwrap();
        core.equalizer_edit(
            core.state.revisions.configuration,
            EqualizerEdit::BandField {
                index: 0,
                field: EqBandEdit::FrequencySteps {
                    steps: 1,
                    maximum_hz: 20000.0,
                },
            },
        )
        .unwrap();
    }
    let band = &core.preferences.settings().equalizer.bands[0];
    assert_eq!(band.gain_db, 1.0);
    assert!((band.frequency_hz - 1000.0 * 2.0_f64.powf(2.0 / 12.0)).abs() < 1e-9);
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::BandField {
            index: 0,
            field: EqBandEdit::FrequencySteps {
                steps: 100,
                maximum_hz: 2000.0,
            },
        },
    )
    .unwrap();
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::BandField {
            index: 0,
            field: EqBandEdit::GainSteps(100),
        },
    )
    .unwrap();
    let band = &core.preferences.settings().equalizer.bands[0];
    assert_eq!(band.frequency_hz, 2000.0);
    assert_eq!(band.gain_db, 24.0);
}

fn graph_port(node: u64, port: u16) -> GraphPort {
    GraphPort { node, port }
}

fn assert_completed_graph_nodes(status: &ProcessingTaskStatus) {
    assert!(!status.graph_nodes.is_empty());
    for node in &status.graph_nodes {
        assert_eq!(node.phase, ProcessingPhase::Complete, "{node:?}");
    }
}

fn finished_graph_pcm(
    mut runner: audio::GraphRunner,
    mut pcm: Vec<f32>,
    frames: usize,
) -> Vec<f32> {
    let channels = runner.channels();
    let skip = runner.latency_frames() * channels;
    for block in pcm.chunks_mut(256 * channels) {
        runner.process_interleaved(block).unwrap();
    }
    let mut tail = vec![0.0; 256 * channels];
    for _ in 0..runner.tail_frames().div_ceil(256) {
        let count = runner.finish_interleaved(&mut tail).unwrap();
        pcm.extend_from_slice(&tail[..count * channels]);
    }
    assert_eq!(runner.finish_interleaved(&mut tail).unwrap(), 0);
    pcm[skip..skip + frames * channels].to_vec()
}

#[test]
fn graph_cascaded_nonflat_fir_preserves_source_edge_context() {
    use rivu_dsp::equalizer::config::{EqBand, EqualizerConfig, FilterKind};
    use rivu_dsp::equalizer::fir::FirEqualizer;
    for intermediate_iir in [false, true] {
        let (directory, mut core) = fixture();
        let mut pcm = vec![0.0_f32; 513 * 2];
        pcm[0] = 0.75;
        pcm[1] = -0.25;
        pcm[1024] = -0.5;
        pcm[1025] = 0.625;
        rivu_audio::test_support::write_float_wav(
            &directory.path().join("1.wav"),
            2,
            48_000,
            pcm.iter().copied(),
        )
        .unwrap();
        let config = EqualizerConfig {
            enabled: true,
            bands: vec![EqBand {
                kind: FilterKind::LowPass,
                frequency_hz: 5000.0,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut graph = ProcessingGraph {
            next_id: 6,
            ..Default::default()
        };
        for id in [3, 4] {
            graph.nodes.push(GraphNode {
                id,
                position: [0.0; 2],
                kind: GraphNodeKind::Equalizer {
                    config: config.clone(),
                    implementation: EqImplementation::LinearPhase { taps: 65 },
                },
            });
        }
        let edges = if intermediate_iir {
            graph.nodes.push(GraphNode {
                id: 5,
                position: [0.0; 2],
                kind: GraphNodeKind::Equalizer {
                    config: EqualizerConfig {
                        enabled: true,
                        preamp_db: -3.0,
                        ..Default::default()
                    },
                    implementation: EqImplementation::Iir,
                },
            });
            vec![(1, 3), (3, 5), (5, 4), (4, 2)]
        } else {
            vec![(1, 3), (3, 4), (4, 2)]
        };
        graph.edges = edges
            .into_iter()
            .map(|(from, to)| GraphEdge {
                from: graph_port(from, 0),
                to: graph_port(to, 0),
            })
            .collect();
        // Reference: retain the complete causal intermediate, compensate once.
        let mut first = FirEqualizer::new(&config, 48000, 2, 65).unwrap();
        let mut second = FirEqualizer::new(&config, 48000, 2, 65).unwrap();
        let latency = first.latency_frames() + second.latency_frames();
        let mut expected = pcm.clone();
        expected.resize(pcm.len() + latency * 2, 0.0);
        first.process_interleaved(&mut expected).unwrap();
        if intermediate_iir {
            for sample in &mut expected {
                *sample *= 10.0_f32.powf(-3.0 / 20.0);
            }
        }
        second.process_interleaved(&mut expected).unwrap();
        let expected = &expected[latency * 2..latency * 2 + pcm.len()];
        let live = finished_graph_pcm(
            audio::GraphRunner::compile(&graph, graph_port(2, 0), 48000, 2).unwrap(),
            pcm.clone(),
            513,
        );
        for (&actual, &expected) in live.iter().zip(expected) {
            assert!((actual - expected).abs() < 2e-6);
        }
        edit_preferences(&mut core, |config| config.processing_graph = graph);
        core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Offline)
            .unwrap();
        complete(&mut core);
        let status = core.processing_status(1).unwrap();
        assert_eq!(
            status.phase,
            ProcessingPhase::Complete,
            "{:?}",
            status.error
        );
        assert_eq!(status.frames, Some(513));
        let actual =
            pcm_samples(&core.processing.results()[0].graph_outputs[&graph_port(2, 0)].pcm);
        assert_eq!(actual.len(), pcm.len());
        for (index, (&actual, &expected)) in actual.iter().zip(expected).enumerate() {
            assert!(
                (actual - expected).abs() < 2e-6,
                "intermediate_iir={intermediate_iir}, sample={index}: offline={actual}, causal={expected}"
            );
        }
    }
}

#[test]
fn graph_cached_fir_boundary_matches_uncut_causal_graph() {
    let (directory, mut core) = fixture();
    let pcm = source(directory.path());
    let mut graph = ProcessingGraph {
        next_id: 5,
        ..Default::default()
    };
    for id in [3, 4] {
        graph.nodes.push(GraphNode {
            id,
            position: [0.0; 2],
            kind: GraphNodeKind::Equalizer {
                config: rivu_dsp::equalizer::config::EqualizerConfig {
                    enabled: true,
                    bands: vec![rivu_dsp::equalizer::config::EqBand {
                        kind: rivu_dsp::equalizer::config::FilterKind::LowPass,
                        frequency_hz: 5000.0,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                implementation: EqImplementation::LinearPhase { taps: 65 },
            },
        });
    }
    graph.edges = [(1, 3), (3, 4), (4, 2)]
        .into_iter()
        .map(|(from, to)| GraphEdge {
            from: graph_port(from, 0),
            to: graph_port(to, 0),
        })
        .collect();
    let expected = finished_graph_pcm(
        audio::GraphRunner::compile(&graph, graph_port(2, 0), 48000, 2).unwrap(),
        pcm.clone(),
        pcm.len() / 2,
    );
    edit_preferences(&mut core, |config| config.processing_graph = graph.clone());
    core.processing_graph_run(1, graph_port(3, 0), GraphExecutionMode::Offline)
        .unwrap();
    complete(&mut core);
    let status = core.processing_status(1).unwrap();
    assert_eq!(
        status.phase,
        ProcessingPhase::Complete,
        "{:?}",
        status.error
    );
    let boundary = &core.processing.results()[0].graph_outputs[&graph_port(3, 0)];
    let context = boundary
        .context
        .as_ref()
        .expect("FIR boundary must retain its guards");
    assert!(context.start_frame < 0);
    let cached = pcm_samples(&context.pcm);
    let mut suffix = audio::GraphRunner::compile_from_boundary(
        &graph,
        graph_port(2, 0),
        graph_port(3, 0),
        48000,
        2,
    )
    .unwrap();
    suffix
        .set_source_context(context.start_frame, (pcm.len() / 2) as u64)
        .unwrap();
    assert_eq!(suffix.published_frames(), Some((pcm.len() / 2) as u64));
    let actual = finished_graph_pcm(suffix, cached, pcm.len() / 2);
    assert_eq!(actual.len(), pcm.len());
    for (index, (&actual, &expected)) in actual.iter().zip(&expected).enumerate() {
        assert!(
            (actual - expected).abs() < 2e-6,
            "sample={index}: cached boundary={actual}, uncut={expected}"
        );
    }
}

#[test]
fn hybrid_prefix_failure_preserves_prepared_suffix() {
    let (directory, mut core) = fixture();
    source(directory.path());
    edit_preferences(&mut core, |config| {
        let graph = &mut config.processing_graph;
        graph.next_id = 4;
        graph.nodes.push(GraphNode {
            id: 3,
            position: [0.0; 2],
            kind: GraphNodeKind::Denoise {
                config: rivu_dsp::denoise::DenoiseConfig {
                    mode: rivu_dsp::denoise::DenoiseMode::Profile,
                    ..Default::default()
                },
                // The selection is valid but lies beyond the end of the source.
                profile: Some(NoiseSelection {
                    start_seconds: 1.0,
                    end_seconds: 2.0,
                }),
            },
        });
        graph.edges = [(1, 3), (3, 2)]
            .into_iter()
            .map(|(from, to)| GraphEdge {
                from: graph_port(from, 0),
                to: graph_port(to, 0),
            })
            .collect();
    });
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Hybrid)
        .unwrap();
    complete(&mut core);
    let status = core.processing_status(1).unwrap();
    assert_eq!(status.settings.graph_boundary, Some(graph_port(3, 0)));
    assert_eq!(status.phase, ProcessingPhase::Failed);
    let phase = |id| {
        status
            .graph_nodes
            .iter()
            .find(|n| n.node == id)
            .unwrap()
            .phase
    };
    assert_eq!(phase(3), ProcessingPhase::Failed);
    assert_eq!(phase(2), ProcessingPhase::Complete);
}

#[test]
fn graph_hybrid_profile_boundary_preserves_fir_guards_and_source_identity() {
    let (directory, mut core) = fixture();
    let pcm = source(directory.path());
    let commands = recording_audio(&mut core);
    let mut graph = ProcessingGraph {
        next_id: 6,
        ..Default::default()
    };
    for id in [3, 4] {
        graph.nodes.push(GraphNode {
            id,
            position: [0.0; 2],
            kind: GraphNodeKind::Equalizer {
                config: rivu_dsp::equalizer::config::EqualizerConfig {
                    enabled: true,
                    bands: vec![rivu_dsp::equalizer::config::EqBand {
                        kind: rivu_dsp::equalizer::config::FilterKind::LowPass,
                        frequency_hz: 5000.0,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                implementation: EqImplementation::LinearPhase { taps: 65 },
            },
        });
    }
    graph.nodes.push(GraphNode {
        id: 5,
        position: [0.0; 2],
        kind: GraphNodeKind::Denoise {
            config: rivu_dsp::denoise::DenoiseConfig {
                mode: rivu_dsp::denoise::DenoiseMode::Profile,
                ..Default::default()
            },
            profile: Some(NoiseSelection {
                start_seconds: 0.0,
                end_seconds: 0.04,
            }),
        },
    });
    graph.edges = [(1, 3), (3, 5), (5, 4), (4, 2)]
        .into_iter()
        .map(|(from, to)| GraphEdge {
            from: graph_port(from, 0),
            to: graph_port(to, 0),
        })
        .collect();
    edit_preferences(&mut core, |config| config.processing_graph = graph);
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Offline)
        .unwrap();
    complete(&mut core);
    let offline = core.processing_status(1).unwrap();
    assert_eq!(
        offline.phase,
        ProcessingPhase::Complete,
        "{:?}",
        offline.error
    );
    let expected = pcm_samples(&core.processing.results()[0].graph_outputs[&graph_port(2, 0)].pcm);
    assert_eq!(expected.len(), pcm.len());
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Hybrid)
        .unwrap();
    complete(&mut core);
    let hybrid = core.processing_status(2).unwrap();
    assert_eq!(
        hybrid.phase,
        ProcessingPhase::Complete,
        "{:?}",
        hybrid.error
    );
    assert_eq!(hybrid.settings.graph_mode, Some(GraphExecutionMode::Hybrid));
    assert_eq!(hybrid.settings.graph_boundary, Some(graph_port(5, 0)));
    let context = core.processing.results()[1].graph_outputs[&graph_port(5, 0)]
        .context
        .as_ref()
        .expect("Hybrid prefix must retain FIR/denoise causal context");
    let cached = pcm_samples(&context.pcm);
    let plan_latency = hybrid.graph_plan.as_ref().unwrap().latency_frames;
    let runner = loop {
        if let AudioCommand::GraphAudition {
            path,
            pcm: Some(context_pcm),
            expected_identity,
            runner,
            ..
        } = commands.recv_timeout(Duration::from_secs(2)).unwrap()
        {
            assert_eq!(path, directory.path().join("1.wav"));
            assert_eq!(pcm_samples(&context_pcm), cached);
            assert_eq!(
                expected_identity,
                rivu_processing::SourceStamp::read(&path)
                    .unwrap()
                    .identity()
            );
            assert_eq!(runner.published_frames(), Some((pcm.len() / 2) as u64));
            assert_eq!(runner.latency_frames() as u64, plan_latency);
            break runner;
        }
    };
    let actual = finished_graph_pcm(*runner, cached, pcm.len() / 2);
    assert_eq!(actual.len(), expected.len());
    for (index, (&actual, &expected)) in actual.iter().zip(&expected).enumerate() {
        assert!(
            (actual - expected).abs() < 2e-6,
            "sample={index}: hybrid={actual}, offline={expected}"
        );
    }
}

fn gain_node(preamp_db: f64) -> GraphNodeKind {
    GraphNodeKind::Equalizer {
        config: rivu_dsp::equalizer::config::EqualizerConfig {
            enabled: true,
            preamp_db,
            ..Default::default()
        },
        implementation: EqImplementation::Iir,
    }
}

// Route the output edge through an audible, editable gain.
fn insert_half_gain(graph: &mut ProcessingGraph) {
    let id = graph.next_id;
    graph.next_id += 1;
    graph.nodes.push(GraphNode {
        id,
        position: [0.0; 2],
        kind: gain_node(-6.020599913),
    });
    let output = graph_port(2, 0);
    graph
        .edges
        .iter_mut()
        .find(|edge| edge.to == output)
        .unwrap()
        .to = graph_port(id, 0);
    graph.edges.push(GraphEdge {
        from: graph_port(id, 0),
        to: output,
    });
}

#[test]
fn graph_executes_shuffled_ancestors_once_with_independent_eq_and_unclipped_mix() {
    let (directory, mut core) = fixture();
    let expected = source(directory.path());
    let eq = gain_node;
    let mut graph = ProcessingGraph {
        next_id: 7,
        ..Default::default()
    };
    graph.nodes.extend([
        GraphNode {
            id: 4,
            position: [0.0; 2],
            kind: eq(-6.020599913),
        },
        GraphNode {
            id: 3,
            position: [0.0; 2],
            kind: eq(6.020599913),
        },
        GraphNode {
            id: 5,
            position: [0.0; 2],
            kind: GraphNodeKind::Mix {
                gains_db: vec![0.0; 2],
                muted: vec![false; 2],
                solo: vec![false; 2],
            },
        },
        // This missing-model sibling must never execute or prevent ancestor preview.
        GraphNode {
            id: 6,
            position: [0.0; 2],
            kind: GraphNodeKind::Speech {
                config: Default::default(),
            },
        },
    ]);
    graph.edges = [
        (1, 0, 3, 0),
        (1, 0, 4, 0),
        (3, 0, 5, 0),
        (4, 0, 5, 1),
        (5, 0, 2, 0),
    ]
    .into_iter()
    .map(|(a, ap, b, bp)| GraphEdge {
        from: graph_port(a, ap),
        to: graph_port(b, bp),
    })
    .collect();
    edit_preferences(&mut core, |config| config.processing_graph = graph.clone());
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Offline)
        .unwrap();
    // The edit changes the draft while the admitted snapshot is immutable.
    core.processing_graph_edit(
        0,
        GraphEdit::Move {
            id: 3,
            position: [900.0, -80.0],
        },
    )
    .unwrap();
    assert!(graph.audio_eq(&core.preferences.settings().processing_graph));
    complete(&mut core);
    let status = core.processing_status(1).unwrap();
    assert_eq!(
        status.phase,
        ProcessingPhase::Complete,
        "{:?}",
        status.error
    );
    assert_eq!(status.settings.graph, Some(graph));
    assert!(
        status
            .graph_nodes
            .iter()
            .all(|n| n.phase == ProcessingPhase::Complete)
    );
    assert_eq!(status.graph_outputs.len(), 1);
    assert_eq!(status.graph_outputs[0].port, graph_port(2, 0));
    let actual = pcm_samples(&core.processing.results()[0].graph_outputs[&graph_port(2, 0)].pcm);
    assert_eq!(actual.len(), expected.len());
    for (actual, source) in actual.iter().zip(expected) {
        assert!((*actual - source * 2.5).abs() < 2e-5);
    }
    assert!(actual.iter().any(|s| s.abs() > 1.0));
}

#[test]
fn graph_export_uses_frozen_graph_and_publishes_only_after_acceptance() {
    let (directory, mut core) = fixture();
    let expected = source(directory.path());
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Offline)
        .unwrap();
    complete(&mut core);
    core.processing_graph_edit(
        0,
        GraphEdit::Add {
            kind: GraphNodeKind::Denoise {
                config: Default::default(),
                profile: None,
            },
            position: [0.0; 2],
        },
    )
    .unwrap();
    let destination = directory.path().join("frozen graph export.wav");
    core.processing_graph_export(1, graph_port(2, 0), destination.clone())
        .unwrap();
    let event = completion(&mut core);
    assert!(!destination.exists());
    core.processing_event(event);
    let task = core.processing_status(2).unwrap();
    assert_eq!(task.phase, ProcessingPhase::Complete, "{:?}", task.error);
    assert_eq!(task.graph_exported_path, Some(destination.clone()));
    // A ready immutable output is copied, not needlessly decoded or run through DSP again.
    assert!(task.graph_nodes.is_empty());
    assert!(task.graph_outputs.is_empty());
    assert_eq!(task.settings.graph.unwrap().revision, 0);
    let actual = hound::WavReader::open(&destination)
        .unwrap()
        .samples::<f32>()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(actual, expected);
    assert!(
        core.processing_graph_export(1, graph_port(2, 0), destination)
            .is_err()
    );
}

#[test]
fn graph_exports_preserve_all_retained_runs_and_never_retain_export_scratch() {
    for cached in [true, false] {
        let (directory, mut core) = fixture();
        let expected = source(directory.path());
        for _ in 0..4 {
            core.processing_graph_run(
                1,
                graph_port(if cached { 2 } else { 1 }, 0),
                GraphExecutionMode::Offline,
            )
            .unwrap();
            complete(&mut core);
            let (port, output) = core.processing.results()[0]
                .graph_outputs
                .iter()
                .next()
                .unwrap();
            let (port, pcm) = (*port, output.pcm.clone());
            core.processing
                .select_cached_audition(1, core.transport.generation, pcm, Some(port));
        }
        let outputs = core.processing_status(1).unwrap().graph_outputs;
        let mut action_run = core.processing_status(1).unwrap().graph_run_id.unwrap();
        for index in 0..6 {
            let destination = directory.path().join(format!("export-{index}.wav"));
            core.processing_graph_export(action_run, graph_port(2, 0), destination.clone())
                .unwrap();
            complete(&mut core);
            let task = core.processing_status(5 + index).unwrap();
            assert_eq!(task.phase, ProcessingPhase::Complete, "{:?}", task.error);
            assert_eq!(task.graph_exported_path, Some(destination.clone()));
            assert!(task.graph_outputs.is_empty());
            assert!(task.outputs.is_none());
            let actual = hound::WavReader::open(destination)
                .unwrap()
                .samples::<f32>()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(actual, expected);
            assert_eq!(
                core.processing
                    .results()
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<_>>(),
                vec![1, 2, 3, 4]
            );
            for id in 1..=4 {
                let retained = core.processing_status(id).unwrap();
                assert!(retained.error.is_none());
                for output in retained.graph_outputs {
                    let result = core
                        .processing
                        .results()
                        .iter()
                        .find(|result| result.id == id)
                        .unwrap();
                    assert_eq!(
                        pcm_samples(&result.graph_outputs[&output.port].pcm),
                        expected
                    );
                }
            }
            action_run = task.graph_run_id.unwrap();
        }
        assert_eq!(core.processing_status(1).unwrap().graph_outputs, outputs);
        let _commands = recording_audio(&mut core);
        core.processing_graph_audition(action_run, graph_port(if cached { 2 } else { 1 }, 0))
            .unwrap();

        // A destination created after preparation must survive the final
        // no-clobber commit, without evicting any audition output.
        let destination = directory.path().join("raced-export.wav");
        core.processing_graph_export(1, graph_port(2, 0), destination.clone())
            .unwrap();
        let event = completion(&mut core);
        std::fs::write(&destination, b"existing destination").unwrap();
        core.processing_event(event);
        assert_eq!(
            core.processing_status(11).unwrap().phase,
            ProcessingPhase::Failed
        );
        assert_eq!(std::fs::read(destination).unwrap(), b"existing destination");
        assert_eq!(core.processing_status(1).unwrap().graph_outputs, outputs);
        assert_eq!(core.processing.results().len(), 4);
    }
}

#[test]
fn exporting_an_unrendered_port_executes_its_frozen_ancestor_closure() {
    let (directory, mut core) = fixture();
    let expected = source(directory.path());
    edit_preferences(&mut core, |config| {
        insert_half_gain(&mut config.processing_graph)
    });
    core.processing_graph_run(1, graph_port(1, 0), GraphExecutionMode::Offline)
        .unwrap();
    complete(&mut core);
    assert_eq!(core.processing_status(1).unwrap().graph_outputs.len(), 1);
    let gain = core.preferences.settings().processing_graph.next_id - 1;
    core.processing_graph_edit(
        0,
        GraphEdit::Replace {
            id: gain,
            kind: gain_node(0.0),
        },
    )
    .unwrap();
    let destination = directory.path().join("previously unrendered output.wav");
    core.processing_graph_export(1, graph_port(2, 0), destination.clone())
        .unwrap();
    complete(&mut core);
    let task = core.processing_status(2).unwrap();
    assert_eq!(task.phase, ProcessingPhase::Complete, "{:?}", task.error);
    assert_eq!(task.graph_exported_path, Some(destination.clone()));
    let actual = hound::WavReader::open(destination)
        .unwrap()
        .samples::<f32>()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(actual.len(), expected.len());
    for (actual, input) in actual.into_iter().zip(expected) {
        assert!((actual - 0.5 * input).abs() < 2e-6);
    }
}

#[test]
fn graph_export_source_change_at_publication_discards_staged_file() {
    let (directory, mut core) = fixture();
    source(directory.path());
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Offline)
        .unwrap();
    complete(&mut core);
    let destination = directory.path().join("changed source export.wav");
    core.processing_graph_export(1, graph_port(2, 0), destination.clone())
        .unwrap();
    let event = completion(&mut core);
    std::fs::write(directory.path().join("1.wav"), b"changed source").unwrap();
    core.processing_event(event);
    assert_eq!(
        core.processing_status(2).unwrap().phase,
        ProcessingPhase::Failed
    );
    assert!(!destination.exists());
    assert!(
        core.processing_status(2)
            .unwrap()
            .graph_exported_path
            .is_none()
    );
}

#[test]
fn auto_graph_prepares_off_thread_and_opens_stopped_source_paused() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let commands = recording_audio(&mut core);
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Auto)
        .unwrap();
    assert_eq!(
        core.processing_status(1).unwrap().phase,
        ProcessingPhase::Queued
    );
    let queued = core.processing_status(1).unwrap();
    assert_eq!(
        queued.settings.graph_requested_mode,
        Some(GraphExecutionMode::Auto)
    );
    assert_eq!(queued.settings.graph_mode, None);
    assert!(core.processing.audition_projection().is_none());
    let finished = super::task_wait::processing_completion(&mut core);
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    core.processing_event(finished);
    let task = core.processing_status(1).unwrap();
    assert_eq!(task.phase, ProcessingPhase::Complete, "{:?}", task.error);
    assert_eq!(task.settings.graph_mode, Some(GraphExecutionMode::Realtime));
    assert_eq!(
        task.settings.graph_requested_mode,
        Some(GraphExecutionMode::Auto)
    );
    assert!(task.graph_outputs.is_empty());
    assert_eq!(task.sample_rate, Some(48000));
    assert_eq!(task.channels, Some(2));
    assert_eq!(task.graph_plan.as_ref().unwrap().latency_frames, 0);
    assert_eq!(core.state.playback.status, PlaybackStatus::Paused);
    assert_eq!(core.state.current_track.as_ref().unwrap().id, 1);
    assert_eq!(
        core.processing.audition_projection(),
        Some(ProcessingAudition {
            id: 1,
            output: Some(graph_port(2, 0)),
            mode: Some(GraphExecutionMode::Realtime),
        })
    );
    loop {
        let command = commands.recv_timeout(Duration::from_secs(2)).unwrap();
        if let AudioCommand::GraphAudition {
            generation,
            paused,
            runner,
            ..
        } = command
        {
            assert_eq!(generation, core.transport.generation);
            assert!(paused);
            assert_eq!(runner.sample_rate(), 48000);
            assert_eq!(runner.channels(), 2);
            break;
        }
    }
    core.cancel_processing(1).unwrap();
    assert_eq!(
        core.processing_status(1).unwrap().phase,
        ProcessingPhase::Cancelled
    );
    assert!(core.processing.audition_id().is_none());
    assert!(core.processing.audition_projection().is_none());
    let cancelled = core.processing_status(1).unwrap();
    assert_completed_graph_nodes(&cancelled);
    assert_eq!(core.processing.history().next().unwrap(), &cancelled);
    assert_eq!(
        core.processing
            .status(core.processing.results()[0].id)
            .unwrap(),
        &cancelled
    );
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    assert_eq!(core.processing_status(1).unwrap(), cancelled);
    assert_eq!(terminal_wait(&mut core, 1), cancelled);
    complete(&mut core);
    evict_processing_receipt(&mut core, 1);
    assert_eq!(core.processing_status(1).unwrap(), cancelled);
    assert_eq!(terminal_wait(&mut core, 1), cancelled);
}

#[test]
fn graph_audition_failure_keeps_retained_output_and_failed_operation_receipt() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let (commands, receiver) = async_channel::bounded(64);
    let _idle_commands = core.engine.replace_commands(commands);
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Hybrid)
        .unwrap();
    let event = completion(&mut core);
    drop(receiver);
    core.processing_event(event);
    let failed = core.processing_status(1).unwrap();
    assert_eq!(failed.phase, ProcessingPhase::Failed);
    assert!(failed.error.is_some());
    assert_eq!(
        failed.settings.graph_requested_mode,
        Some(GraphExecutionMode::Hybrid)
    );
    assert_eq!(failed.settings.graph_mode, Some(GraphExecutionMode::Hybrid));
    assert_completed_graph_nodes(&failed);
    assert!(!failed.graph_outputs.is_empty());
    assert!(failed.graph_actions_available);
    assert_eq!(core.processing.results().len(), 1);
    assert!(core.processing.audition_projection().is_none());
    assert_eq!(terminal_wait(&mut core, 1), failed);
    let port = failed.graph_outputs[0].port;
    let destination = directory.path().join("retained-after-audition-failure.wav");
    core.processing_graph_export(1, port, destination.clone())
        .unwrap();
    complete(&mut core);
    assert!(destination.is_file());
    assert_eq!(core.processing_status(1).unwrap(), failed);
    let _commands = recording_audio(&mut core);
    assert_eq!(core.processing_graph_audition(1, port).unwrap(), None);
    assert_eq!(core.processing_status(1).unwrap(), failed);
}

#[test]
fn selected_live_audition_can_be_cancelled_after_its_receipt_ages_out() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let _commands = recording_audio(&mut core);
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Auto)
        .unwrap();
    complete(&mut core);
    let frozen = core.processing_status(1).unwrap().settings;
    evict_processing_receipt(&mut core, 1);
    assert_eq!(core.processing.audition_projection().unwrap().id, 1);
    core.cancel_processing(1).unwrap();
    assert!(core.processing.audition_projection().is_none());
    let cancelled = core.processing_status(1).unwrap();
    assert_eq!(cancelled.phase, ProcessingPhase::Cancelled);
    assert_eq!(cancelled.settings, frozen);
    assert_eq!(terminal_wait(&mut core, 1), cancelled);
}

#[test]
fn cancelling_older_live_audition_does_not_replace_a_newer_processing_receipt() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let _commands = recording_audio(&mut core);
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Auto)
        .unwrap();
    complete(&mut core);
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Offline)
        .unwrap();
    let newer = core.processing_status(2).unwrap();
    core.cancel_processing(1).unwrap();
    assert_eq!(core.processing.current_projection().unwrap().id, 2);
    assert_eq!(core.processing_status(2).unwrap(), newer);
    assert_eq!(core.processing.active_id(), Some(2));
    assert_eq!(
        core.processing_status(1).unwrap().phase,
        ProcessingPhase::Cancelled
    );
    complete(&mut core);
    assert_eq!(
        core.processing_status(2).unwrap().phase,
        ProcessingPhase::Complete
    );
    assert!(core.processing.audition_projection().is_none());
}

#[test]
fn new_runs_release_unselected_pcm_but_preserve_frozen_graph_actions() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let _commands = recording_audio(&mut core);
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Offline)
        .unwrap();
    complete(&mut core);
    let frozen = core.processing_status(1).unwrap().settings;
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    assert!(core.processing_status(1).unwrap().graph_outputs.is_empty());
    assert!(core.processing.results()[0].graph_outputs.is_empty());
    assert_eq!(core.processing_status(1).unwrap().settings, frozen);
    complete(&mut core);
    assert_eq!(
        core.processing_graph_audition(1, graph_port(2, 0)).unwrap(),
        Some(3)
    );
    assert!(core.processing_status(2).unwrap().outputs.is_none());
    complete(&mut core);
    let selected = core.processing.audition_projection().unwrap();
    assert_eq!(selected.id, 3);
    assert_eq!(selected.output, Some(graph_port(2, 0)));
    assert_eq!(
        core.processing_status(3).unwrap().settings.graph,
        frozen.graph
    );
}

#[test]
fn cached_audition_tracks_the_selected_port_without_following_new_results() {
    let (directory, mut core) = fixture();
    source(directory.path());
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Offline)
        .unwrap();
    complete(&mut core);
    assert!(core.processing.audition_projection().is_none());
    let _commands = recording_audio(&mut core);
    core.processing_graph_audition(1, graph_port(2, 0)).unwrap();
    let admitted = ProcessingAudition {
        id: 1,
        output: Some(graph_port(2, 0)),
        mode: Some(GraphExecutionMode::Offline),
    };
    assert_eq!(core.processing.audition_projection(), Some(admitted));
    core.publish();
    assert_eq!(core.shared.read().processing_audition, Some(admitted));
    assert!(
        core.processing_graph_audition(1, graph_port(2, 99))
            .is_err()
    );
    assert_eq!(core.processing.audition_projection(), Some(admitted));
    let frozen_graph = core.processing_status(1).unwrap().settings.graph.unwrap();
    core.processing_graph_edit(
        frozen_graph.revision,
        GraphEdit::Add {
            kind: GraphNodeKind::Denoise {
                config: Default::default(),
                profile: None,
            },
            position: [0.0; 2],
        },
    )
    .unwrap();
    let recomputed = core.processing_graph_audition(1, graph_port(1, 0)).unwrap();
    assert_eq!(recomputed, Some(2));
    assert_eq!(core.processing.audition_projection(), Some(admitted));
    complete(&mut core);
    assert_eq!(
        core.processing_status(2).unwrap().settings.graph.unwrap(),
        frozen_graph
    );
    let selected = ProcessingAudition {
        id: 2,
        output: Some(graph_port(1, 0)),
        mode: Some(GraphExecutionMode::Realtime),
    };
    assert_eq!(core.processing.audition_projection(), Some(selected));
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Offline)
        .unwrap();
    complete(&mut core);
    assert_eq!(core.state.processing.as_ref().unwrap().id, 3);
    assert_eq!(core.processing.audition_projection(), Some(selected));
    core.publish();
    assert_eq!(core.shared.read().processing_audition, Some(selected));
    core.stop().unwrap();
    assert!(core.processing.audition_projection().is_none());
    core.publish();
    assert!(core.shared.read().processing_audition.is_none());
}

fn stopped_graph_preparation_after_command(command: Command) {
    let (directory, mut core) = fixture();
    source(directory.path());
    std::fs::copy(
        directory.path().join("1.wav"),
        directory.path().join("2.wav"),
    )
    .unwrap();
    let commands = recording_audio(&mut core);
    let target = graph_port(2, 0);
    core.processing_graph_run(1, target, GraphExecutionMode::Auto)
        .unwrap();
    let event = completion(&mut core);
    assert!(matches!(
        &event,
        rivu_processing::Event::Finished { result: Ok(_), .. }
    ));
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    let generation = core.transport.generation;

    // Hold the successful Finished event until the real newer intent is accepted.
    core.command(command).unwrap();
    assert_eq!(core.transport.generation, generation);
    assert_eq!(core.processing.cancellation_requested(1), Some(false));
    let queue = core.state.queue.clone();
    let track = core.state.current_track.clone();
    let playback = core.state.playback.clone();
    let port = audio_port(&mut core);
    recorded_audio(&port, &commands);
    core.processing_event(event);

    assert_eq!(core.state.queue, queue);
    assert_eq!(core.state.current_track, track);
    assert_eq!(core.state.playback, playback);
    assert_eq!(core.transport.generation, generation);
    assert!(core.processing.audition_projection().is_none());
    assert!(core.pending_processing_audition.is_none());
    assert_eq!(
        core.processing_status(1).unwrap().phase,
        ProcessingPhase::Complete
    );
    assert_eq!(core.processing.results().len(), 1);
    assert!(
        !recorded_audio(&port, &commands)
            .into_iter()
            .any(|command| matches!(
                command,
                AudioCommand::Audition { .. } | AudioCommand::GraphAudition { .. }
            ))
    );

    // Revoking automatic selection does not discard the valid frozen result.
    core.command(Command::ProcessingGraphAudition {
        id: 1,
        node: target,
    })
    .unwrap();
    if core.processing.active_id().is_some() {
        complete(&mut core);
    }
    let selected = core.processing.audition_projection().unwrap();
    assert_eq!(selected.output, Some(target));
    assert_eq!(core.state.current_track().unwrap().id, 1);
}

#[test]
fn stopped_graph_preparation_cannot_replace_newer_play_queue() {
    stopped_graph_preparation_after_command(Command::PlayQueue { queue_id: 2 });
}

#[test]
fn stopped_graph_preparation_cannot_undo_explicit_stop() {
    stopped_graph_preparation_after_command(Command::Stop);
}

#[test]
fn stopped_graph_preparation_cannot_undo_clear_queue() {
    stopped_graph_preparation_after_command(Command::ClearQueue);
}

#[test]
fn settings_patch_cannot_overwrite_graph_from_a_stale_snapshot() {
    let (_directory, mut core) = fixture();
    let mut stale = core.preferences.checkpoint();
    core.processing_graph_edit(
        0,
        GraphEdit::Move {
            id: 1,
            position: [800.0, 500.0],
        },
    )
    .unwrap();
    stale.volume = 0.25;
    assert!(
        core.command(Command::MutateConfig {
            change: ConfigMutation::Settings(Box::new(ConfigPatch::between(
                &core.preferences.checkpoint(),
                &stale,
            ))),
        })
        .is_err()
    );
    assert_eq!(core.preferences.settings().processing_graph.revision, 1);
    assert_eq!(
        core.preferences
            .settings()
            .processing_graph
            .node(1)
            .unwrap()
            .position,
        [800.0, 500.0]
    );
}

#[test]
fn selected_pcm_budget_rejects_new_result_without_revoking_retained_audio() {
    let (directory, mut core) = fixture();
    let expected = source(directory.path());
    core.processing = rivu_processing::Service::with_memory_limit(48 * 1024);
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    complete(&mut core);
    assert_eq!(
        core.processing_status(1).unwrap().phase,
        ProcessingPhase::Complete
    );
    let pcm = core.processing.results()[0]
        .outputs
        .denoised
        .as_ref()
        .unwrap()
        .clone();
    core.processing
        .select_cached_audition(1, core.transport.generation, pcm, None);
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    complete(&mut core);
    let rejected = core.processing_status(2).unwrap();
    assert_eq!(rejected.phase, ProcessingPhase::Failed);
    assert!(rejected.outputs.is_none());
    assert_eq!(core.processing.results().len(), 1);
    assert_eq!(
        pcm_samples(
            core.processing.results()[0]
                .outputs
                .denoised
                .as_ref()
                .unwrap()
        ),
        expected
    );
    assert!(core.processing.memory_bytes() <= 48 * 1024);
}

fn request_processing_resume(core: &mut Core, command: Command) -> oneshot::Receiver<CoreResponse> {
    let (reply, mut response) = oneshot::channel();
    assert!(
        core.business_event(dispatch::BusinessEvent::Request(Request {
            operation: Operation::Command(command),
            reply: Some(reply),
        }))
    );
    assert!(response.try_recv().unwrap().is_none());
    response
}

fn ready_resume_receipt(mut response: oneshot::Receiver<CoreResponse>) -> CommandReceipt {
    let Some(CoreResponse::Ack(receipt)) = response.try_recv().unwrap() else {
        panic!("expected settled audition resume receipt");
    };
    receipt
}

#[test]
fn master_bypass_async_resume_open_failure_stops_and_reenables_bypass() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let _commands = recording_audio(&mut core);
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Realtime)
        .unwrap();
    complete(&mut core);
    core.processing_bypass(true, &mut None).unwrap();
    core.processing_bypass(false, &mut None).unwrap();
    let event = next_processing_event(&mut core, Duration::from_secs(10)).unwrap();
    core.processing_event(event);
    assert!(!core.preferences.settings().processing_bypassed);
    let generation = core.transport.generation;
    core.audio_event(AudioEvent::Failed {
        generation,
        kind: audio::AudioFailureKind::Source,
        message: "reopen rejected".into(),
    })
    .unwrap();
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    assert!(core.preferences.settings().processing_bypassed);
    assert!(
        Config::load(&core.state.configuration.config_path)
            .unwrap()
            .processing_bypassed
    );
    assert!(core.processing.audition_projection().is_none());
    assert!(core.processing.audition_pcm().is_none());
}

#[test]
fn original_clears_cached_and_live_selection_without_revoking_result_capabilities() {
    for live in [false, true] {
        let (directory, mut core) = fixture();
        source(directory.path());
        let commands = recording_audio(&mut core);
        if live {
            core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Realtime)
                .unwrap();
            complete(&mut core);
        } else {
            core.start_processing(1, ProcessingOperation::Denoise, None)
                .unwrap();
            complete(&mut core);
            core.audition_processing(1, AuditionMode::Denoised, 0.0, 0.0)
                .unwrap();
        }
        assert!(core.processing.audition_projection().is_some());
        let generation = core.transport.generation;
        core.audition_processing(1, AuditionMode::Original, 0.0, 0.0)
            .unwrap();
        assert!(core.transport.generation > generation);
        assert!(core.processing.audition_projection().is_none());
        assert!(core.processing.audition_pcm().is_none());
        loop {
            if let AudioCommand::Audition {
                pcm, generation, ..
            } = commands.recv_timeout(Duration::from_secs(2)).unwrap()
                && generation == core.transport.generation
            {
                assert!(pcm.is_none());
                break;
            }
        }
        let retained = core.processing_status(1).unwrap();
        if live {
            assert!(retained.graph_actions_available);
        } else {
            assert!(retained.outputs.unwrap().denoised);
        }
        core.publish();
        assert!(core.shared.read().processing_selection.is_none());
    }
}

#[test]
fn master_bypass_stop_and_next_source_revoke_retained_selection() {
    for change_source in [false, true] {
        let (directory, mut core) = fixture();
        source(directory.path());
        write_pcm_frames(&directory.path().join("2.wav"), 100);
        let _commands = recording_audio(&mut core);
        core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Realtime)
            .unwrap();
        complete(&mut core);
        core.processing_bypass(true, &mut None).unwrap();
        if change_source {
            core.command(Command::Play { track_id: 2 }).unwrap();
        } else {
            core.stop().unwrap();
        }
        assert!(core.processing.audition_projection().is_none());
        assert!(core.processing.audition_pcm().is_none());
        assert_completed_graph_nodes(&core.processing_status(1).unwrap());
        core.processing_bypass(false, &mut None).unwrap();
        core.publish();
        assert!(core.shared.read().processing_selection.is_none());
        assert!(core.shared.read().processing_audition.is_none());
    }
}

#[test]
fn master_bypass_is_core_owned_across_settings_patches() {
    let (_directory, mut core) = fixture();
    let _commands = recording_audio(&mut core);
    let stale = core.preferences.settings().clone();
    core.processing_bypass(true, &mut None).unwrap();
    core.mutate_config(ConfigMutation::Settings(Box::new(ConfigPatch::between(
        &core.preferences.checkpoint(),
        &stale,
    ))))
    .unwrap_err();
    assert!(core.preferences.settings().processing_bypassed);
    let mut config = core.preferences.checkpoint();
    config.equalizer.enabled = true;
    core.mutate_config(ConfigMutation::Settings(Box::new(ConfigPatch::between(
        &core.preferences.checkpoint(),
        &config,
    ))))
    .unwrap();
    assert!(core.preferences.settings().equalizer.enabled);
    assert!(!core.playback_equalizer().enabled);
    core.processing_bypass(false, &mut None).unwrap();
    assert!(core.playback_equalizer().enabled);
}

#[test]
fn master_bypass_keeps_eq_edits_silent_and_restores_current_settings() {
    let (_directory, mut core) = fixture();
    let commands = recording_audio(&mut core);
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::Enabled(true),
    )
    .unwrap();
    core.processing_bypass(true, &mut None).unwrap();
    for _ in 0..2 {
        assert!(matches!(
            commands.recv_timeout(Duration::from_secs(2)).unwrap(),
            AudioCommand::Equalizer(_)
        ));
    }
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::PreampDb(-7.0),
    )
    .unwrap();
    let mut config = core.preferences.checkpoint();
    config.equalizer.output_gain_db = -2.0;
    core.mutate_config(ConfigMutation::Settings(Box::new(ConfigPatch::between(
        &core.preferences.checkpoint(),
        &config,
    ))))
    .unwrap();
    assert!(core.preferences.settings().equalizer.enabled);
    assert!(core.preferences.settings().processing_bypassed);
    assert!(recorded_audio(&audio_port(&mut core), &commands).is_empty());
    core.processing_bypass(false, &mut None).unwrap();
    assert!(
        matches!(commands.recv_timeout(Duration::from_secs(2)).unwrap(),
        AudioCommand::Equalizer(config) if config.enabled && config.preamp_db == -7.0
            && config.output_gain_db == -2.0)
    );
    core.processing_bypass(false, &mut None).unwrap();
    assert!(recorded_audio(&audio_port(&mut core), &commands).is_empty());
}

#[test]
fn master_bypass_cached_roundtrip_preserves_selection_position_and_new_eq() {
    let (directory, mut core) = fixture();
    source(directory.path());
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    complete(&mut core);
    let commands = recording_audio(&mut core);
    core.audition_processing(1, AuditionMode::Denoised, 0.0, 0.0)
        .unwrap();
    let selected = core.processing.audition_projection();
    started(&mut core, Some(4096.0 / 48000.0)).unwrap();
    core.seek(0.035).unwrap();
    core.processing_bypass(true, &mut None).unwrap();
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::Enabled(true),
    )
    .unwrap();
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::PreampDb(-3.0),
    )
    .unwrap();
    recorded_audio(&audio_port(&mut core), &commands);
    core.processing_bypass(false, &mut None).unwrap();
    assert_eq!(core.processing.audition_projection(), selected);
    assert_eq!(core.state.playback.position, 0.035);
    loop {
        if let AudioCommand::Audition {
            pcm: Some(_),
            start_seconds,
            generation,
            ..
        } = commands.recv_timeout(Duration::from_secs(2)).unwrap()
        {
            assert_eq!(generation, core.transport.generation);
            assert_eq!(start_seconds, 0.035);
            break;
        }
    }
    core.publish();
    assert_eq!(core.shared.read().processing_audition, selected);
    assert_eq!(core.shared.read().processing_selection, selected);
}

#[test]
fn master_bypass_live_roundtrip_rebuilds_frozen_runner_and_checks_source() {
    for mode in [GraphExecutionMode::Realtime, GraphExecutionMode::Hybrid] {
        let (directory, mut core) = fixture();
        source(directory.path());
        edit_preferences(&mut core, |config| {
            let graph = &mut config.processing_graph;
            if mode == GraphExecutionMode::Hybrid {
                graph.next_id = 4;
                graph.nodes.push(GraphNode {
                    id: 3,
                    position: [0.0; 2],
                    kind: GraphNodeKind::Denoise {
                        config: rivu_dsp::denoise::DenoiseConfig {
                            mode: rivu_dsp::denoise::DenoiseMode::Profile,
                            ..Default::default()
                        },
                        profile: Some(NoiseSelection {
                            start_seconds: 0.0,
                            end_seconds: 0.04,
                        }),
                    },
                });
                graph.edges = [(1, 3), (3, 2)]
                    .into_iter()
                    .map(|(from, to)| GraphEdge {
                        from: graph_port(from, 0),
                        to: graph_port(to, 0),
                    })
                    .collect();
            }
            insert_half_gain(graph);
        });
        let gain = core.preferences.settings().processing_graph.next_id - 1;
        let commands = recording_audio(&mut core);
        core.processing_graph_run(1, graph_port(2, 0), mode)
            .unwrap();
        complete(&mut core);
        let selected = core.processing.audition_projection().unwrap();
        assert_eq!(selected.mode, Some(mode));
        if mode == GraphExecutionMode::Hybrid {
            assert_eq!(
                core.processing_status(1).unwrap().settings.graph_boundary,
                Some(graph_port(3, 0))
            );
        }
        let before = core.transport.generation;
        core.processing_bypass(true, &mut None).unwrap();
        assert_eq!(core.processing.audition_projection(), Some(selected));
        recorded_audio(&audio_port(&mut core), &commands);
        let release = core.processing.hold_reclamation();
        let mut response = request_processing_resume(
            &mut core,
            Command::ToggleProcessing {
                target: ProcessingToggle::Bypass,
            },
        );
        assert!(core.preferences.settings().processing_bypassed);
        assert!(
            Config::load(&core.state.configuration.config_path)
                .unwrap()
                .processing_bypassed
        );
        core.processing_graph_edit(
            0,
            GraphEdit::Replace {
                id: gain,
                kind: gain_node(0.0),
            },
        )
        .unwrap();
        let edited_revision = core.preferences.settings().processing_graph.revision;
        release.send(()).unwrap();
        let event = next_processing_event(&mut core, Duration::from_secs(10)).unwrap();
        assert!(matches!(
            event,
            rivu_processing::Event::ResumePrepared { .. }
        ));
        assert!(response.try_recv().unwrap().is_none());
        core.processing_event(event);
        assert!(!core.preferences.settings().processing_bypassed);
        let receipt = ready_resume_receipt(response);
        assert!(matches!(receipt.output(), Some(CommandOutput::None)));
        assert_eq!(receipt.revision, core.shared.read().system.revision);
        assert!(
            !Config::load(&core.state.configuration.config_path)
                .unwrap()
                .processing_bypassed
        );
        assert_eq!(
            core.preferences.settings().processing_graph.revision,
            edited_revision
        );
        assert_eq!(core.processing.audition_projection(), Some(selected));
        assert!(core.transport.generation > before);
        loop {
            if let AudioCommand::GraphAudition {
                generation,
                mut runner,
                pcm,
                ..
            } = commands.recv_timeout(Duration::from_secs(2)).unwrap()
            {
                assert_eq!(generation, core.transport.generation);
                assert_eq!(pcm.is_some(), mode == GraphExecutionMode::Hybrid);
                assert_eq!(runner.sample_rate(), 48000);
                let mut block = [0.5, -0.75];
                runner.process_interleaved(&mut block).unwrap();
                assert!((block[0] - 0.25).abs() < 2e-6 && (block[1] + 0.375).abs() < 2e-6);
                break;
            }
        }
        core.processing_bypass(true, &mut None).unwrap();
        std::fs::write(directory.path().join("1.wav"), b"changed source").unwrap();
        let generation = core.transport.generation;
        core.processing_bypass(false, &mut None).unwrap_err();
        assert!(core.preferences.settings().processing_bypassed);
        assert_eq!(core.transport.generation, generation);
        assert!(core.processing.audition_projection().is_none());
        core.processing_bypass(false, &mut None).unwrap();
        assert!(!core.preferences.settings().processing_bypassed);
    }
}

#[test]
fn master_bypass_rejects_superseded_and_stale_live_resume_completions() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let commands = recording_audio(&mut core);
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Realtime)
        .unwrap();
    complete(&mut core);
    let selected = core.processing.audition_projection().unwrap();
    core.processing_bypass(true, &mut None).unwrap();
    recorded_audio(&audio_port(&mut core), &commands);
    let generation = core.transport.generation;

    let resume = || Command::ProcessingBypass { bypassed: false };
    let first_reply = request_processing_resume(&mut core, resume());
    let first = next_processing_event(&mut core, Duration::from_secs(10)).unwrap();
    let bypass = operation_ack(
        &mut core,
        Operation::Command(Command::ToggleProcessing {
            target: ProcessingToggle::Bypass,
        }),
    );
    assert!(bypass.is_success());
    let rejected = ready_resume_receipt(first_reply);
    assert_eq!(rejected.status(), AckStatus::Failed);
    assert!(rejected.error().unwrap().contains("superseded"));
    let mut second_reply = request_processing_resume(&mut core, resume());
    core.processing_event(first);
    assert!(core.preferences.settings().processing_bypassed);
    assert_eq!(core.transport.generation, generation);
    assert_eq!(core.processing.audition_projection(), Some(selected));
    assert!(recorded_audio(&audio_port(&mut core), &commands).is_empty());
    assert!(second_reply.try_recv().unwrap().is_none());

    let second = next_processing_event(&mut core, Duration::from_secs(10)).unwrap();
    std::fs::write(directory.path().join("1.wav"), b"changed source").unwrap();
    core.processing_event(second);
    let rejected = ready_resume_receipt(second_reply);
    assert_eq!(rejected.status(), AckStatus::Failed);
    assert!(rejected.error().unwrap().contains("stale"));
    assert!(core.preferences.settings().processing_bypassed);
    assert_eq!(core.transport.generation, generation);
    assert!(core.processing.audition_projection().is_none());
    assert!(
        core.state
            .system
            .last_error
            .as_deref()
            .unwrap()
            .contains("stale")
    );
    assert!(recorded_audio(&audio_port(&mut core), &commands).is_empty());
}

#[test]
fn master_bypass_cancels_blocked_resume_on_stop_and_shutdown() {
    for shutdown in [false, true] {
        let (directory, mut core) = fixture();
        source(directory.path());
        let commands = recording_audio(&mut core);
        core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Realtime)
            .unwrap();
        complete(&mut core);
        core.processing_bypass(true, &mut None).unwrap();
        recorded_audio(&audio_port(&mut core), &commands);

        let release = core.processing.hold_reclamation();
        let command = || Command::ProcessingBypass { bypassed: false };
        let older = request_processing_resume(&mut core, command());
        let reply = request_processing_resume(&mut core, command());
        let receipt = ready_resume_receipt(older);
        assert_eq!(receipt.status(), AckStatus::Failed);
        assert!(receipt.error().unwrap().contains("superseded"));

        let reason = if shutdown {
            let (control, _shutdown) = CoreLifecycle::new();
            assert!(!core.business_event(dispatch::BusinessEvent::Shutdown(control)));
            "shutdown"
        } else {
            let stop = operation_ack(&mut core, Operation::Command(Command::Stop));
            assert!(stop.is_success());
            "playback stopped"
        };
        let receipt = ready_resume_receipt(reply);
        assert_eq!(receipt.status(), AckStatus::Failed);
        assert!(receipt.error().unwrap().contains(reason));

        if !shutdown {
            release.send(()).unwrap();
            let event = next_processing_event(&mut core, Duration::from_secs(10)).unwrap();
            let rivu_processing::Event::ResumePrepared {
                result: Err(error), ..
            } = &event
            else {
                panic!("cancelled worker must skip runner preparation");
            };
            assert!(error.to_string().contains("cancelled"));
            core.processing_event(event);
        }
        // Shutdown joins even with the barrier held: closing event delivery
        // releases the test hold, without granting the worker permission to prepare.
        core.shutdown_processing();
        assert!(core.preferences.settings().processing_bypassed);
        assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
        assert!(core.processing.audition_projection().is_none());
        assert!(
            recorded_audio(&audio_port(&mut core), &commands)
                .iter()
                .all(|command| !matches!(command, AudioCommand::GraphAudition { .. }))
        );
    }
}

#[test]
fn master_bypass_live_resume_rechecks_capacity_and_persistence_at_cutover() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let commands = recording_audio(&mut core);
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Realtime)
        .unwrap();
    complete(&mut core);
    core.processing_bypass(true, &mut None).unwrap();
    recorded_audio(&audio_port(&mut core), &commands);
    let selected = core.processing.audition_projection();
    let generation = core.transport.generation;

    let resume = || Command::ProcessingBypass { bypassed: false };
    let reply = request_processing_resume(&mut core, resume());
    let event = next_processing_event(&mut core, Duration::from_secs(10)).unwrap();
    let (limited, receive) = async_channel::bounded(1);
    let previous = core.engine.replace_commands(limited);
    core.processing_event(event);
    let receipt = ready_resume_receipt(reply);
    assert_eq!(receipt.status(), AckStatus::Failed);
    assert!(receipt.error().unwrap().contains("capacity"));
    assert!(receive.try_recv().is_err());
    assert!(core.state.system.last_error.take().is_some());
    assert!(core.preferences.settings().processing_bypassed);
    assert_eq!(core.processing.audition_projection(), selected);
    assert_eq!(core.transport.generation, generation);

    core.engine.replace_commands(previous);
    let reply = request_processing_resume(&mut core, resume());
    let event = next_processing_event(&mut core, Duration::from_secs(10)).unwrap();
    core.state.configuration.config_path = directory.path().to_path_buf();
    core.processing_event(event);
    let receipt = ready_resume_receipt(reply);
    assert_eq!(receipt.status(), AckStatus::Failed);
    assert!(receipt.error().unwrap().contains("Saving configuration"));
    assert!(core.state.system.last_error.is_some());
    assert!(core.preferences.settings().processing_bypassed);
    assert_eq!(core.processing.audition_projection(), selected);
    assert_eq!(core.transport.generation, generation);
    assert!(recorded_audio(&audio_port(&mut core), &commands).is_empty());
}

#[test]
fn master_bypass_live_resume_restores_bypass_when_route_is_rejected() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let _audio = recording_audio(&mut core);
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Realtime)
        .unwrap();
    complete(&mut core);
    core.processing_bypass(true, &mut None).unwrap();
    let generation = core.transport.generation;

    let reply = request_processing_resume(&mut core, Command::ProcessingBypass { bypassed: false });
    let event = next_processing_event(&mut core, Duration::from_secs(10)).unwrap();
    let (commands, receive) = async_channel::bounded(4);
    let original = core.engine.replace_commands(commands);
    let worker = thread::spawn(move || {
        let AudioCommand::StopAndSnapshot(stopped) = receive.recv_blocking().unwrap().command
        else {
            panic!("resume must retire the original route before replacement");
        };
        // The worker goes away after acknowledging its final source snapshot.
        receive.close();
        stopped
            .send(audio::AudioSnapshot {
                generation,
                ..Default::default()
            })
            .unwrap();
    });
    core.processing_event(event);
    core.engine.replace_commands(original);
    worker.join().unwrap();

    let receipt = ready_resume_receipt(reply);
    assert_eq!(receipt.status(), AckStatus::Failed);
    assert!(receipt.error().unwrap().contains("Audio worker stopped"));
    assert!(core.preferences.settings().processing_bypassed);
    assert!(
        Config::load(&core.state.configuration.config_path)
            .unwrap()
            .processing_bypassed
    );
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
}

#[test]
fn master_bypass_resume_capacity_and_save_failure_keep_selection_and_original() {
    let (directory, mut core) = fixture();
    source(directory.path());
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    complete(&mut core);
    let _commands = recording_audio(&mut core);
    core.audition_processing(1, AuditionMode::Denoised, 0.0, 0.0)
        .unwrap();
    core.processing_bypass(true, &mut None).unwrap();
    let selected = core.processing.audition_projection();
    let generation = core.transport.generation;
    let (commands, receive) = async_channel::bounded(1);
    let previous = core.engine.replace_commands(commands);
    core.processing_bypass(false, &mut None).unwrap_err();
    assert!(receive.try_recv().is_err());
    assert_eq!(core.processing.audition_projection(), selected);
    assert!(core.preferences.settings().processing_bypassed);
    core.engine.replace_commands(previous);
    let commands = recording_audio(&mut core);
    core.state.configuration.config_path = directory.path().to_path_buf();
    core.processing_bypass(false, &mut None).unwrap_err();
    assert!(recorded_audio(&audio_port(&mut core), &commands).is_empty());
    assert_eq!(core.processing.audition_projection(), selected);
    assert_eq!(core.transport.generation, generation);
    assert!(core.preferences.settings().processing_bypassed);
}

#[test]
fn master_bypass_rejects_audition_but_allows_background_graph_and_export() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let commands = recording_audio(&mut core);
    core.processing_bypass(true, &mut None).unwrap();
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Auto)
        .unwrap();
    complete(&mut core);
    assert!(core.pending_processing_audition.is_none());
    assert!(core.processing.audition_id().is_none());
    assert!(
        core.processing_graph_audition(1, graph_port(2, 0))
            .unwrap_err()
            .to_string()
            .contains("bypassed")
    );
    assert!(
        core.audition_processing(1, AuditionMode::Original, 0.0, 0.0)
            .unwrap_err()
            .to_string()
            .contains("bypassed")
    );
    let destination = directory.path().join("bypassed.wav");
    core.processing_graph_export(1, graph_port(2, 0), destination.clone())
        .unwrap();
    complete(&mut core);
    assert!(destination.is_file());
    assert!(recorded_audio(&audio_port(&mut core), &commands).is_empty());
    assert!(core.preferences.settings().processing_bypassed);
}

#[test]
fn monitor_bypass_without_selected_audition_uses_actual_command_capacity() {
    for monitor_enabled in [false, true] {
        for available in 0..=2 {
            let (_directory, mut core) = fixture();
            let _commands = recording_audio(&mut core);
            core.equalizer_edit(
                core.state.revisions.configuration,
                EqualizerEdit::Enabled(monitor_enabled),
            )
            .unwrap();
            let baseline = core.preferences.settings().clone();
            let saved = std::fs::read(&core.state.configuration.config_path).unwrap();
            let (commands, receive) = async_channel::bounded(2);
            for _ in 0..2 - available {
                commands
                    .try_send(audio::QueuedAudioCommand::test_unfenced(
                        AudioCommand::Volume(0.5),
                    ))
                    .unwrap();
            }
            let _previous_commands = core.engine.replace_commands(commands);
            let result = core.command(Command::ProcessingBypass { bypassed: true });
            if monitor_enabled && available == 0 {
                result.unwrap_err();
                assert_eq!(core.preferences.settings(), &baseline);
                assert_eq!(
                    std::fs::read(&core.state.configuration.config_path).unwrap(),
                    saved
                );
            } else {
                result.unwrap();
                let mut expected = (*baseline).clone();
                expected.processing_bypassed = true;
                assert_eq!(**core.preferences.settings(), expected);
                assert_eq!(
                    Config::load(&core.state.configuration.config_path).unwrap(),
                    expected
                );
            }
            for _ in 0..2 - available {
                assert!(matches!(
                    receive.try_recv().unwrap().command,
                    AudioCommand::Volume(0.5)
                ));
            }
            if monitor_enabled && available > 0 {
                assert!(matches!(
                    receive.try_recv().unwrap().command,
                    AudioCommand::Equalizer(config) if !config.enabled
                ));
            }
            assert!(receive.try_recv().is_err());
        }
    }
}

#[test]
fn selected_bypass_recovers_metadata_before_admitting_or_saving_the_cutover() {
    let (directory, mut core) = fixture();
    source(directory.path());
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    complete(&mut core);
    let _commands = recording_audio(&mut core);
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::Enabled(true),
    )
    .unwrap();
    core.audition_processing(1, AuditionMode::Denoised, 0.0, 0.0)
        .unwrap();
    let selected = core.processing.audition_projection().unwrap();
    let generation = core.transport.generation;
    let baseline = core.preferences.settings().clone();
    let saved = std::fs::read(&core.state.configuration.config_path).unwrap();

    // A committed catalog update can leave its metadata projection pending.
    core.store
        .edit_track(1, Some("Recovered source title"), None, None, None, None)
        .unwrap();
    core.transport.projection_stale = true;
    let (commands, receive) = async_channel::bounded(3);
    let _previous_commands = core.engine.replace_commands(commands);
    core.command(Command::ProcessingBypass { bypassed: true })
        .unwrap_err();
    assert_eq!(core.preferences.settings(), &baseline);
    assert_eq!(
        std::fs::read(&core.state.configuration.config_path).unwrap(),
        saved
    );
    assert_eq!(core.processing.audition_projection(), Some(selected));
    assert_eq!(core.transport.generation, generation);
    assert!(!core.transport.projection_stale);
    assert_eq!(
        core.state.current_track().unwrap().title,
        "Recovered source title"
    );
    assert!(matches!(
        receive.try_recv().unwrap().command,
        AudioCommand::Metadata { metadata, .. } if metadata.title == "Recovered source title"
    ));
    assert!(receive.try_recv().is_err());

    let _commands = recording_final_snapshot(
        &mut core,
        audio::AudioSnapshot {
            generation,
            position_seconds: 0.04,
            listened_seconds: 0.04,
        },
    );
    core.command(Command::ProcessingBypass { bypassed: true })
        .unwrap();
    assert!(core.preferences.settings().equalizer.enabled);
    assert_eq!(core.processing.audition_projection(), Some(selected));
    core.publish();
    assert!(core.shared.read().processing_audition.is_none());
    assert_eq!(core.shared.read().processing_selection, Some(selected));
}

#[test]
fn playback_bypass_preserves_parameters_queue_and_final_heard_snapshot() {
    let (directory, mut core) = fixture();
    source(directory.path());
    core.start_processing(1, ProcessingOperation::Denoise, None)
        .unwrap();
    complete(&mut core);
    let _initial_commands = recording_audio(&mut core);
    let equalizer = rivu_dsp::equalizer::config::EqualizerConfig {
        enabled: true,
        preamp_db: -4.0,
        bands: vec![rivu_dsp::equalizer::config::EqBand::default()],
        ..Default::default()
    };
    core.equalizer_edit(
        core.state.revisions.configuration,
        EqualizerEdit::Replace {
            config: equalizer.clone(),
        },
    )
    .unwrap();
    core.audition_processing(1, AuditionMode::Denoised, 0.0, 0.0)
        .unwrap();
    core.state.playback.status = PlaybackStatus::Paused;
    core.transport.session.as_mut().unwrap().started = true;
    core.transport.session.as_mut().unwrap().heard = 2.5;
    core.transport.session.as_mut().unwrap().counted = true;
    let generation = core.transport.generation;
    let _commands = recording_final_snapshot(
        &mut core,
        audio::AudioSnapshot {
            generation,
            position_seconds: 0.065,
            listened_seconds: 2.52,
        },
    );
    let queue = core.state.queue.clone();
    let track = core.state.current_track.clone();
    let denoise = core.preferences.settings().denoise.clone();
    core.command(Command::ProcessingBypass { bypassed: true })
        .unwrap();
    assert_eq!(core.preferences.settings().equalizer, equalizer);
    assert!(core.preferences.settings().processing_bypassed);
    assert_eq!(core.preferences.settings().denoise, denoise);
    assert_eq!(core.state.queue, queue);
    assert_eq!(core.state.current_track, track);
    assert_eq!(core.state.playback.status, PlaybackStatus::Paused);
    assert_eq!(core.state.playback.position, 0.065);
    assert_eq!(core.transport.session.as_ref().unwrap().heard, 2.52);
    assert!(core.transport.session.as_ref().unwrap().counted);
    assert_eq!(core.processing.audition_id(), Some(1));
    core.publish();
    assert!(core.shared.read().processing_audition.is_none());
    assert_eq!(core.shared.read().processing_selection.unwrap().id, 1);
    assert_eq!(
        core.processing_status(1).unwrap().phase,
        ProcessingPhase::Complete
    );
    assert!(core.processing.results()[0].outputs.denoised.is_some());
}

#[test]
fn playback_bypass_revokes_prepared_graph_selection_without_cancelling_job() {
    for mode in [
        GraphExecutionMode::Auto,
        GraphExecutionMode::Hybrid,
        GraphExecutionMode::Offline,
    ] {
        let (directory, mut core) = fixture();
        let expected = source(directory.path());
        let _commands = recording_audio(&mut core);
        core.processing_graph_run(1, graph_port(2, 0), mode)
            .unwrap();
        let event = completion(&mut core);
        let generation = core.transport.generation;
        let (commands, receive) = async_channel::bounded(1);
        commands
            .try_send(audio::QueuedAudioCommand::test_unfenced(
                AudioCommand::Volume(0.5),
            ))
            .unwrap();
        core.engine.replace_commands(commands);
        core.command(Command::ProcessingBypass { bypassed: true })
            .unwrap();
        assert_eq!(core.processing.cancellation_requested(1), Some(false));
        core.processing_event(event);
        let status = core.processing_status(1).unwrap();
        assert_eq!(status.phase, ProcessingPhase::Complete);
        assert_completed_graph_nodes(&status);
        assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
        assert_eq!(core.transport.generation, generation);
        assert!(core.state.current_track.is_none());
        assert!(core.processing.audition_projection().is_none());
        assert!(core.pending_processing_audition.is_none());
        assert!(matches!(
            receive.try_recv().unwrap().command,
            AudioCommand::Volume(0.5)
        ));
        assert!(receive.try_recv().is_err());
        if mode == GraphExecutionMode::Offline {
            let pcm =
                pcm_samples(&core.processing.results()[0].graph_outputs[&graph_port(2, 0)].pcm);
            assert_eq!(pcm, expected);
        }
    }
}

#[test]
fn playback_bypass_revokes_late_mix_selection_and_retires_completed_audio() {
    let (directory, mut core) = fixture();
    source(directory.path());
    prepare_mix(&mut core);
    let retained_bytes = core.processing.memory_bytes();
    let _commands = recording_audio(&mut core);
    core.audition_processing(1, AuditionMode::Mix, 0.0, 0.0)
        .unwrap();
    let event = next_processing_event(&mut core, Duration::from_secs(10)).unwrap();
    assert!(matches!(
        event,
        rivu_processing::Event::MixFinished { result: Ok(_), .. }
    ));
    let generation = core.transport.generation;
    core.command(Command::ProcessingBypass { bypassed: true })
        .unwrap();
    core.processing_event(event);
    assert_eq!(core.transport.generation, generation);
    assert!(core.processing.audition_id().is_none());
    assert!(core.processing.audition_projection().is_none());
    assert_eq!(
        core.processing_status(1).unwrap().phase,
        ProcessingPhase::Complete
    );
    core.processing.shutdown();
    assert_eq!(core.processing.memory_bytes(), retained_bytes);
    let outputs = core.processing_status(1).unwrap().outputs.unwrap();
    assert!(outputs.vocals && outputs.accompaniment);
}

#[test]
fn stale_queue_graph_audition_recovers_source_context_before_selecting_occurrence() {
    let (directory, mut core) = fixture();
    source(directory.path());
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Offline)
        .unwrap();
    complete(&mut core);
    assert_eq!(
        core.processing_status(1).unwrap().phase,
        ProcessingPhase::Complete
    );
    let connection = committed_queue_scalar_refresh_failure(&mut core, directory.path());
    let generation = core.transport.generation;
    let _commands = recording_audio(&mut core);
    assert!(
        core.command(Command::ProcessingGraphAudition {
            id: 1,
            node: graph_port(2, 0)
        })
        .is_err()
    );
    assert_eq!(core.transport.generation, generation);
    assert!(core.transport.projection_stale);
    repair_queue_scalar(&connection);
    core.command(Command::ProcessingGraphAudition {
        id: 1,
        node: graph_port(2, 0),
    })
    .unwrap();
    assert!(!core.transport.projection_stale);
    assert_eq!(core.store.queue_ids().unwrap(), [1, 4, 5]);
    assert_eq!(core.state.queue.total, 3);
    assert_eq!(core.state.queue.current_id, Some(1));
    assert_eq!(core.state.current_track().unwrap().id, 1);
    assert_eq!(core.state.playback.status, PlaybackStatus::Paused);
}

#[test]
fn processing_and_audition_create_no_implicit_files() {
    let (directory, mut core) = fixture();
    let expected = source(directory.path());
    let tree = || {
        let mut paths = std::collections::BTreeSet::new();
        let mut pending = vec![directory.path().to_path_buf()];
        while let Some(parent) = pending.pop() {
            for entry in std::fs::read_dir(parent).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    pending.push(path.clone());
                }
                paths.insert(path);
            }
        }
        paths
    };
    let before = tree();
    let original = std::fs::read(directory.path().join("1.wav")).unwrap();
    let _commands = recording_audio(&mut core);
    for mode in [GraphExecutionMode::Offline, GraphExecutionMode::Auto] {
        core.processing_graph_run(1, graph_port(2, 0), mode)
            .unwrap();
        complete(&mut core);
        if mode == GraphExecutionMode::Offline {
            assert_eq!(
                pcm_samples(&core.processing.results()[0].graph_outputs[&graph_port(2, 0)].pcm),
                expected
            );
            core.processing_graph_audition(1, graph_port(2, 0)).unwrap();
        }
        assert_eq!(tree(), before);
    }
    if core
        .processing_graph_audition(1, graph_port(2, 0))
        .unwrap()
        .is_some()
    {
        complete(&mut core);
    }
    prepare_mix(&mut core);
    let id = core.state.processing.as_ref().unwrap().id;
    core.audition_processing(id, AuditionMode::Mix, 0.0, 0.0)
        .unwrap();
    let event = mix_completion(&mut core);
    core.processing_event(event);
    assert_eq!(core.processing.audition_id(), Some(id));
    assert!(core.processing.audition_pcm().is_some());
    assert_eq!(tree(), before);
    assert_eq!(
        std::fs::read(directory.path().join("1.wav")).unwrap(),
        original
    );
}

#[test]
fn graph_export_needs_no_processing_directory_and_survives_owner_drop() {
    let (directory, mut core) = fixture();
    let expected = source(directory.path());
    let entries = || {
        std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let mut expected_entries = entries();
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Offline)
        .unwrap();
    complete(&mut core);
    assert_eq!(entries(), expected_entries);
    let destination = directory.path().join("durable.wav");
    core.processing_graph_export(1, graph_port(2, 0), destination.clone())
        .unwrap();
    complete(&mut core);
    let status = core.processing_status(2).unwrap();
    assert_eq!(status.phase, ProcessingPhase::Complete);
    assert_eq!(status.graph_exported_path, Some(destination.clone()));
    expected_entries.insert(destination.clone());
    assert_eq!(entries(), expected_entries);
    drop(core);
    assert!(entries().is_subset(&expected_entries));
    let actual = hound::WavReader::open(destination)
        .unwrap()
        .samples::<f32>()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn graph_export_freezes_external_alias_and_survives_processing_owner_drop() {
    let (directory, mut core) = fixture();
    let expected = source(directory.path());
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Offline)
        .unwrap();
    complete(&mut core);
    let output = directory.path().join("durable");
    std::fs::create_dir(&output).unwrap();
    let alias = directory.path().join("destination-alias");
    std::os::unix::fs::symlink(&output, &alias).unwrap();
    core.processing_graph_export(1, graph_port(2, 0), alias.join("export.wav"))
        .unwrap();
    let event = completion(&mut core);
    let scratch = directory.path().join("other-destination");
    std::fs::create_dir(&scratch).unwrap();
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&scratch, &alias).unwrap();
    core.processing_event(event);
    let destination = output.join("export.wav");
    assert_eq!(
        core.processing_status(2).unwrap().graph_exported_path,
        Some(destination.clone())
    );
    assert!(!scratch.join("export.wav").exists());
    drop(core);
    assert!(scratch.is_dir());
    let actual = hound::WavReader::open(destination)
        .unwrap()
        .samples::<f32>()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn graph_export_rechecks_canonical_parent_before_publication() {
    let (directory, mut core) = fixture();
    source(directory.path());
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Offline)
        .unwrap();
    complete(&mut core);
    let parent = directory.path().join("export-parent");
    std::fs::create_dir(&parent).unwrap();
    core.processing_graph_export(1, graph_port(2, 0), parent.join("export.wav"))
        .unwrap();
    let event = completion(&mut core);
    assert!(matches!(
        &event,
        rivu_processing::Event::Finished { result: Ok(result), .. }
            if result.pending_export.is_some()
    ));
    let scratch = directory.path().join("other-parent");
    std::fs::create_dir(&scratch).unwrap();
    std::fs::rename(&parent, directory.path().join("moved-parent")).unwrap();
    std::os::unix::fs::symlink(&scratch, &parent).unwrap();
    core.processing_event(event);
    let status = core.processing_status(2).unwrap();
    assert_eq!(status.phase, ProcessingPhase::Failed);
    let error = status.error.as_deref().unwrap();
    assert!(
        error.contains("#2:0") && error.contains("parent changed"),
        "{error}"
    );
    assert!(status.graph_exported_path.is_none());
    assert!(!scratch.join("export.wav").exists());
}

fn processing_command_ack(core: &mut Core, command: Command) -> CommandReceipt {
    let ack = operation_ack(core, Operation::Command(command));
    assert!(ack.is_success(), "{ack:?}");
    ack
}

#[test]
fn processing_acks_identify_only_the_task_admitted_by_that_command() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let _commands = recording_audio(&mut core);
    let run = || Command::ProcessingGraphRun {
        track_id: 1,
        target: graph_port(1, 0),
        mode: GraphExecutionMode::Offline,
    };
    assert_eq!(
        (match processing_command_ack(&mut core, run()).output() {
            Some(CommandOutput::Processing(value)) => Some(*value),
            _ => None,
        }),
        Some(1)
    );
    complete(&mut core);
    core.processing_graph_audition(1, graph_port(1, 0)).unwrap();
    assert_eq!(
        (match processing_command_ack(&mut core, run()).output() {
            Some(CommandOutput::Processing(value)) => Some(*value),
            _ => None,
        }),
        Some(2)
    );
    let event = completion(&mut core);
    let cached = processing_command_ack(
        &mut core,
        Command::ProcessingGraphAudition {
            id: 1,
            node: graph_port(1, 0),
        },
    );
    assert_eq!(
        (match cached.output() {
            Some(CommandOutput::Processing(value)) => Some(*value),
            _ => None,
        }),
        None
    );
    assert_eq!(core.processing.active_id().unwrap(), 2);
    core.processing_event(event);
    let uncached = processing_command_ack(
        &mut core,
        Command::ProcessingGraphAudition {
            id: 1,
            node: graph_port(2, 0),
        },
    );
    assert_eq!(
        (match uncached.output() {
            Some(CommandOutput::Processing(value)) => Some(*value),
            _ => None,
        }),
        Some(3)
    );
    core.processing_bypass(true, &mut None).unwrap();
    complete(&mut core);
    let export = processing_command_ack(
        &mut core,
        Command::AudioExport {
            request: AudioExportRequest {
                source: AudioExportSource::Frozen {
                    id: 1,
                    target: graph_port(1, 0),
                },
                path: directory.path().join("ack-export.wav"),
                encoding: AudioExportEncoding::default(),
                monitor_eq: None,
            },
        },
    );
    assert_eq!(
        (match export.output() {
            Some(CommandOutput::Processing(value)) => Some(*value),
            _ => None,
        }),
        Some(4)
    );
    complete(&mut core);
    let native = processing_command_ack(
        &mut core,
        Command::StartProcessing {
            track_id: 1,
            operation: ProcessingOperation::Denoise,
            profile: None,
        },
    );
    assert_eq!(
        (match native.output() {
            Some(CommandOutput::Processing(value)) => Some(*value),
            _ => None,
        }),
        Some(5)
    );
    complete(&mut core);
}

#[test]
fn playback_bypass_does_not_relax_mix_source_admission() {
    for change in ["file", "decoder", "database"] {
        let (directory, mut core) = fixture();
        source(directory.path());
        core.edit_track(1, None, None, None, Some(DecoderHint::Auto), None)
            .unwrap();
        prepare_mix(&mut core);
        let retained_bytes = core.processing.memory_bytes();
        let _commands = recording_audio(&mut core);
        core.audition_processing(1, AuditionMode::Mix, 0.0, 0.0)
            .unwrap();
        let event = mix_completion(&mut core);
        assert!(matches!(
            &event,
            rivu_processing::Event::MixFinished { result: Ok(_), .. }
        ));
        core.processing_bypass(true, &mut None).unwrap();
        match change {
            "file" => std::fs::write(directory.path().join("1.wav"), b"changed source").unwrap(),
            "decoder" => core
                .edit_track(1, None, None, None, Some(DecoderHint::Native), None)
                .unwrap(),
            "database" => core.database_outcome_uncertain(),
            _ => unreachable!(),
        }
        let generation = core.transport.generation;
        core.processing_event(event);
        assert_eq!(
            core.processing_status(1).unwrap().phase,
            ProcessingPhase::Failed,
            "{change}"
        );
        core.processing.shutdown();
        assert_eq!(core.processing.memory_bytes(), retained_bytes);
        assert!(core.processing.audition_id().is_none());
        assert_eq!(core.transport.generation, generation);
    }
}

fn play_with_rejected_selection(
    core: &mut Core,
    directory: &Path,
) -> (rusqlite::Connection, Receiver<AudioCommand>) {
    let commands = recording_audio(core);
    let connection = rusqlite::Connection::open(directory.join("library.db")).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_queue_selection BEFORE UPDATE ON rivu_meta
         BEGIN SELECT RAISE(ABORT, 'queue selection rejected'); END;",
        )
        .unwrap();
    assert!(core.command(Command::Play { track_id: 1 }).is_err());
    assert!(recorded_audio(&audio_port(core), &commands).into_iter().any(|command| {
        matches!(command, AudioCommand::Load { generation, .. } if generation == core.transport.generation)
    }));
    assert!(core.transport.selection_pending);
    (connection, commands)
}

#[test]
fn quarantined_mix_completion_does_not_persist_pending_queue_selection() {
    let (directory, mut core) = fixture();
    source(directory.path());
    prepare_mix(&mut core);
    let retained_bytes = core.processing.memory_bytes();
    let saved_current = core.store.queue_projection().unwrap().current_id;
    let (connection, commands) = play_with_rejected_selection(&mut core, directory.path());
    connection
        .execute_batch("DROP TRIGGER reject_queue_selection")
        .unwrap();
    core.audition_processing(1, AuditionMode::Mix, 0.0, 0.0)
        .unwrap();
    let event = mix_completion(&mut core);
    assert!(matches!(
        &event,
        rivu_processing::Event::MixFinished { result: Ok(_), .. }
    ));
    let generation = core.transport.generation;
    core.database_outcome_uncertain();
    core.processing_event(event);
    assert_eq!(
        core.store.queue_projection().unwrap().current_id,
        saved_current
    );
    assert!(core.transport.selection_pending);
    assert_eq!(core.transport.generation, generation);
    assert!(recorded_audio(&audio_port(&mut core), &commands).is_empty());
    assert!(core.processing.audition_id().is_none());
    core.processing.shutdown();
    assert_eq!(core.processing.memory_bytes(), retained_bytes);
    let status = core.processing_status(1).unwrap();
    assert_eq!(status.phase, ProcessingPhase::Failed);
    assert_eq!(terminal_wait(&mut core, 1), status);
}

#[test]
fn processing_mix_ack_reports_admission_but_synchronous_audition_does_not() {
    let (directory, mut core) = fixture();
    source(directory.path());
    prepare_mix(&mut core);
    let _commands = recording_audio(&mut core);
    for (mode, expected) in [(AuditionMode::Original, None), (AuditionMode::Mix, Some(1))] {
        let ack = processing_command_ack(
            &mut core,
            Command::AuditionProcessing {
                id: 1,
                mode,
                vocal_gain_db: 0.0,
                accompaniment_gain_db: 0.0,
            },
        );
        assert_eq!(
            (match ack.output() {
                Some(CommandOutput::Processing(value)) => Some(*value),
                _ => None,
            }),
            expected
        );
    }
    let event = mix_completion(&mut core);
    core.processing_bypass(true, &mut None).unwrap();
    core.processing_event(event);
    assert_eq!(
        core.processing_status(1).unwrap().phase,
        ProcessingPhase::Complete
    );
}

#[test]
fn scan_saving_settles_pending_selection_before_mix_handoff() {
    let (directory, mut core) = fixture();
    source(directory.path());
    write_pcm_frames(&directory.path().join("2.wav"), 100);
    prepare_mix(&mut core);
    let (lock, _commands) = play_with_rejected_selection(&mut core, directory.path());
    lock.execute_batch("DROP TRIGGER reject_queue_selection")
        .unwrap();
    core.audition_processing(1, AuditionMode::Mix, 0.0, 0.0)
        .unwrap();
    let mix = mix_completion(&mut core);
    core.command(Command::Scan {
        paths: vec![directory.path().join("2.wav")],
        force: true,
    })
    .unwrap();
    let scan = loop {
        match core.scan_rx.recv_timeout(Duration::from_secs(10)).unwrap() {
            ScanEvent::Finished(scan) => break scan,
            event => core.scan_event(event),
        }
    };
    core.scan_event(ScanEvent::Finished(scan));
    assert_eq!(
        core.active_scan.as_ref().unwrap().status.progress.phase,
        ScanPhase::Saving
    );
    assert!(!core.transport.selection_pending);
    assert_eq!(core.store.queue_projection().unwrap().current_id, Some(1));

    // Saving remains active until Core consumes its completion. Holding another
    // writer here makes any attempted queue write fail instead of hiding it.
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    core.processing_event(mix);
    assert_eq!(
        core.processing_status(1).unwrap().phase,
        ProcessingPhase::Complete
    );
    assert_eq!(core.processing.audition_id(), Some(1));
    lock.execute_batch("ROLLBACK").unwrap();
    while core.active_scan.is_some() {
        let event = core.scan_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        core.scan_event(event);
    }
    assert!(core.scan_results.back().unwrap().library_committed);
}

#[test]
fn scan_queue_recovery_failure_preserves_playback_and_pending_mix() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let scanned = directory.path().join("new.wav");
    write_pcm_frames(&scanned, 100);
    prepare_mix(&mut core);
    let saved_current = core.store.queue_projection().unwrap().current_id;
    let (connection, _commands) = play_with_rejected_selection(&mut core, directory.path());
    core.audition_processing(1, AuditionMode::Mix, 0.0, 0.0)
        .unwrap();
    let mix = mix_completion(&mut core);
    core.command(Command::Scan {
        paths: vec![scanned.clone()],
        force: true,
    })
    .unwrap();
    let scan = loop {
        match core.scan_rx.recv_timeout(Duration::from_secs(10)).unwrap() {
            ScanEvent::Finished(scan) => break scan,
            event => core.scan_event(event),
        }
    };
    let generation = core.transport.generation;
    core.scan_event(ScanEvent::Finished(scan));
    assert!(core.active_scan.is_none());
    let status = core.scan_results.back().unwrap();
    assert_eq!(status.progress.phase, ScanPhase::Failed);
    assert!(!status.library_committed);
    assert!(core.transport.selection_pending);
    assert_eq!(
        core.store.queue_projection().unwrap().current_id,
        saved_current
    );
    let inserted: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM tracks WHERE path=?1)",
            [scanned.to_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!inserted);
    assert_eq!(core.state.playback.status, PlaybackStatus::Playing);
    assert_eq!(core.state.queue.current_id, Some(1));
    assert_eq!(core.transport.generation, generation);
    assert!(core.processing.active_id().is_some());
    connection
        .execute_batch("DROP TRIGGER reject_queue_selection")
        .unwrap();
    core.processing_event(mix);
    assert_eq!(
        core.processing_status(1).unwrap().phase,
        ProcessingPhase::Complete
    );
    assert_eq!(core.processing.audition_id(), Some(1));
}

#[test]
fn optimization_settles_pending_selection_before_stopped_graph_handoff() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let (lock, _commands) = play_with_rejected_selection(&mut core, directory.path());
    core.stop().unwrap();
    assert!(core.transport.selection_pending);
    lock.execute_batch("DROP TRIGGER reject_queue_selection")
        .unwrap();
    let target = graph_port(2, 0);
    let id = core
        .processing_graph_run(1, target, GraphExecutionMode::Auto)
        .unwrap();
    let graph = completion(&mut core);
    let generation = core.transport.generation;
    core.command(Command::OptimizeDatabase).unwrap();
    assert!(!core.transport.selection_pending);
    assert_eq!(core.store.queue_projection().unwrap().current_id, Some(1));

    // Core still owns maintenance until it consumes the worker completion.
    core.processing_event(graph);
    assert_eq!(
        core.processing_status(id).unwrap().phase,
        ProcessingPhase::Failed
    );
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    assert_eq!(core.transport.generation, generation);
    assert!(core.processing.audition_id().is_none());
    let _ = core.shutdown_optimization();

    let audition = core.processing_graph_audition(id, target).unwrap();
    if audition.is_some() {
        complete(&mut core);
    }
    let selected = core.processing.audition_projection().unwrap();
    assert_eq!(selected.id, audition.unwrap_or(id));
    assert_eq!(selected.output, Some(target));
}

#[test]
fn optimization_queue_recovery_failure_preserves_stopped_graph() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let saved_current = core.store.queue_projection().unwrap().current_id;
    let (connection, _commands) = play_with_rejected_selection(&mut core, directory.path());
    core.stop().unwrap();
    let target = graph_port(2, 0);
    let id = core
        .processing_graph_run(1, target, GraphExecutionMode::Auto)
        .unwrap();
    let graph = completion(&mut core);
    let generation = core.transport.generation;
    assert!(core.command(Command::OptimizeDatabase).is_err());
    assert!(core.active_optimization.is_none());
    assert!(core.transport.selection_pending);
    assert_eq!(
        core.store.queue_projection().unwrap().current_id,
        saved_current
    );
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    assert_eq!(core.transport.generation, generation);
    assert_eq!(core.processing.active_id().unwrap(), id);
    connection
        .execute_batch("DROP TRIGGER reject_queue_selection")
        .unwrap();
    core.processing_event(graph);
    assert_eq!(
        core.processing_status(id).unwrap().phase,
        ProcessingPhase::Complete
    );
    let selected = core.processing.audition_projection().unwrap();
    assert_eq!(selected.id, id);
    assert_eq!(selected.output, Some(target));
    assert!(!core.transport.selection_pending);
}

#[test]
fn streamed_graph_exports_recheck_publication_and_reclaim_unpublished_files() {
    for failure in 0..3 {
        let (directory, mut core) = fixture();
        source(directory.path());
        core.processing = rivu_processing::Service::with_memory_limit(0);
        core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Realtime)
            .unwrap();
        complete(&mut core);
        let export_dir = directory.path().join("exports");
        std::fs::create_dir(&export_dir).unwrap();
        let destination = export_dir.join("result.wav");
        core.processing_graph_export(1, graph_port(2, 0), destination.clone())
            .unwrap();
        let event = completion(&mut core);
        assert!(!destination.exists());
        match failure {
            0 => core.cancel_processing(2).unwrap(),
            1 => std::fs::write(directory.path().join("1.wav"), b"source changed").unwrap(),
            _ => std::fs::write(&destination, b"existing destination").unwrap(),
        }
        core.processing_event(event);
        let status = core.processing_status(2).unwrap();
        assert_eq!(
            status.phase,
            if failure == 0 {
                ProcessingPhase::Cancelled
            } else {
                ProcessingPhase::Failed
            }
        );
        assert_completed_graph_nodes(&status);
        let target = status.settings.graph_target.unwrap();
        let error = status.error.as_deref().unwrap();
        assert!(error.contains("Graph output #2:0 was not published"));
        assert!(
            status
                .graph_nodes
                .iter()
                .any(|node| node.node == target.node)
        );
        for node in &status.graph_nodes {
            assert_eq!(
                node.error.as_deref(),
                (node.node == target.node).then_some(error)
            );
        }
        assert!(status.graph_exported_path.is_none());
        assert_eq!(core.processing.memory_bytes(), 0);
        drop(core);
        if failure == 2 {
            assert_eq!(
                std::fs::read(&destination).unwrap(),
                b"existing destination"
            );
            assert_eq!(std::fs::read_dir(export_dir).unwrap().count(), 1);
        } else {
            assert_eq!(std::fs::read_dir(export_dir).unwrap().count(), 0);
        }
    }
}

#[test]
fn shutdown_reports_completed_export_without_publishing_it() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let run = core
        .processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Realtime)
        .unwrap();
    complete(&mut core);
    let export_dir = directory.path().join("exports");
    std::fs::create_dir(&export_dir).unwrap();
    let destination = export_dir.join("result.wav");
    let id = core
        .processing_graph_export(run, graph_port(2, 0), destination.clone())
        .unwrap();
    let event = completion(&mut core);
    assert!(matches!(
        &event,
        rivu_processing::Event::Finished { result: Ok(_), .. }
    ));
    // Put back the terminal delivery without consuming it in Core's event loop.
    core.processing.sender.try_send(event).ok().unwrap();
    core.shutdown_processing();

    let status = terminal_wait(&mut core, id);
    assert_eq!(status.phase, ProcessingPhase::Cancelled);
    assert_completed_graph_nodes(&status);
    let error = status.error.as_deref().unwrap();
    assert!(error.contains("Graph output #2:0 was not published"));
    assert!(error.contains("shutdown"));
    assert!(status.graph_exported_path.is_none());
    assert_eq!(std::fs::read_dir(export_dir).unwrap().count(), 0);
}

#[test]
fn cancelled_live_graph_retains_frozen_actions_for_export_and_reaudition() {
    let (directory, mut core) = fixture();
    let expected = source(directory.path());
    let _commands = recording_audio(&mut core);
    let run = core
        .processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Auto)
        .unwrap();
    assert!(!core.processing_status(run).unwrap().graph_actions_available);
    complete(&mut core);
    core.cancel_processing(run).unwrap();
    let cancelled = core.processing_status(run).unwrap();
    assert_eq!(cancelled.phase, ProcessingPhase::Cancelled);
    assert!(cancelled.graph_outputs.is_empty());
    assert!(cancelled.graph_actions_available);

    let destination = directory.path().join("cancelled-live-export.wav");
    let export = core
        .processing_graph_export(run, graph_port(2, 0), destination.clone())
        .unwrap();
    let queued = core.processing_status(export).unwrap();
    assert_eq!(queued.graph_run_id, Some(run));
    assert!(queued.graph_actions_available);
    complete(&mut core);
    let receipt = core.processing_status(export).unwrap();
    assert_eq!(
        receipt.phase,
        ProcessingPhase::Complete,
        "{:?}",
        receipt.error
    );
    assert_eq!(receipt.graph_run_id, Some(run));
    assert!(receipt.graph_actions_available);
    let actual = hound::WavReader::open(destination)
        .unwrap()
        .samples::<f32>()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(actual, expected);
    let audition = core
        .processing_graph_audition(receipt.graph_run_id.unwrap(), graph_port(2, 0))
        .unwrap()
        .expect("live source has no cached PCM and must prepare the frozen graph again");
    complete(&mut core);
    assert_eq!(core.processing.audition_projection().unwrap().id, audition);
    assert_eq!(core.processing_status(run).unwrap(), cancelled);
}

#[test]
fn export_failure_and_cancellation_keep_source_capabilities_until_directory_eviction() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let run = core
        .processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Offline)
        .unwrap();
    complete(&mut core);
    let mut receipts = Vec::new();
    for cancelled in [false, true] {
        let destination = directory.path().join(format!("receipt-{cancelled}.wav"));
        let export = core
            .processing_graph_export(run, graph_port(2, 0), destination.clone())
            .unwrap();
        assert!(
            core.processing_graph_export(run, graph_port(2, 0), directory.path().join("busy.wav"),)
                .is_err()
        );
        let event = completion(&mut core);
        if cancelled {
            core.cancel_processing(export).unwrap();
        } else {
            std::fs::write(&destination, b"existing destination").unwrap();
        }
        core.processing_event(event);
        let receipt = core.processing_status(export).unwrap();
        assert_eq!(
            receipt.phase,
            if cancelled {
                ProcessingPhase::Cancelled
            } else {
                ProcessingPhase::Failed
            }
        );
        assert_eq!(receipt.graph_run_id, Some(run));
        assert!(receipt.graph_actions_available);
        assert!(receipt.graph_outputs.is_empty());
        assert!(receipt.graph_exported_path.is_none());
        if cancelled {
            assert!(!destination.exists());
        }
        assert!(
            receipt.graph_nodes.is_empty(),
            "cached export executed nodes"
        );
        assert!(
            receipt
                .error
                .as_deref()
                .unwrap()
                .contains("Graph output #2:0 was not published")
        );
        receipts.push(export);
    }
    let _commands = recording_audio(&mut core);
    for &receipt in &receipts {
        let source = core
            .processing_status(receipt)
            .unwrap()
            .graph_run_id
            .unwrap();
        assert_eq!(
            core.processing_graph_audition(source, graph_port(2, 0))
                .unwrap(),
            None
        );
    }
    core.processing.clear_audition();
    for index in 0..4 {
        core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Offline)
            .unwrap();
        if index == 0 {
            let released = core.processing_status(run).unwrap();
            assert!(released.graph_outputs.is_empty());
            assert!(released.graph_actions_available);
        }
        complete(&mut core);
    }
    assert!(
        core.processing
            .results()
            .iter()
            .all(|result| result.id != run)
    );
    assert!(!core.processing_status(run).unwrap().graph_actions_available);
    for receipt in receipts {
        let evicted = core.processing_status(receipt).unwrap();
        assert_eq!(evicted.graph_run_id, Some(run));
        assert!(!evicted.graph_actions_available);
        assert!(
            core.processing_graph_audition(run, graph_port(2, 0))
                .is_err()
        );
        assert!(
            core.processing_graph_export(
                run,
                graph_port(2, 0),
                directory.path().join("evicted.wav"),
            )
            .is_err()
        );
    }
}

#[test]
fn cancelled_and_failed_mix_receipts_retain_stem_audition_capabilities() {
    for cancelled in [false, true] {
        let (directory, mut core) = fixture();
        source(directory.path());
        prepare_mix(&mut core);
        let _commands = recording_audio(&mut core);
        core.processing.panic_after_mix = !cancelled;
        begin_mix(&mut core, 1);
        let event = mix_completion(&mut core);
        if cancelled {
            core.cancel_processing(1).unwrap();
        }
        core.processing_event(event);
        let receipt = core.processing_status(1).unwrap();
        assert_eq!(
            receipt.phase,
            if cancelled {
                ProcessingPhase::Cancelled
            } else {
                ProcessingPhase::Failed
            }
        );
        let outputs = receipt.outputs.as_ref().unwrap();
        assert!(outputs.vocals && outputs.accompaniment);
        assert!(!receipt.graph_actions_available);
        assert_eq!(
            core.audition_processing(1, AuditionMode::Vocals, 0.0, 0.0)
                .unwrap(),
            None
        );
        assert_eq!(core.processing_status(1).unwrap(), receipt);
        assert_eq!(core.processing.audition_projection().unwrap().id, 1);
    }
}

#[test]
fn standalone_audition_preserves_playing_and_opens_other_states_paused() {
    for status in [
        PlaybackStatus::Playing,
        PlaybackStatus::Paused,
        PlaybackStatus::Stopped,
    ] {
        for same_source in [false, true] {
            let (directory, mut core) = fixture();
            source(directory.path());
            write_pcm_frames(&directory.path().join("2.wav"), 100);
            prepare_mix(&mut core);
            edit_preferences(&mut core, |config| config.shuffle = true);
            let commands = recording_audio(&mut core);
            let queue_id = if same_source {
                core.enqueue(&[1]).unwrap();
                core.store
                    .queue_id_at(core.state.queue.total - 1)
                    .unwrap()
                    .unwrap()
            } else {
                2
            };
            core.start_with_status(queue_id, QueueHistory::Record, status)
                .unwrap();
            assert_navigation_source_ready(&commands, status);
            let expected = if status == PlaybackStatus::Playing {
                PlaybackStatus::Playing
            } else {
                PlaybackStatus::Paused
            };
            for mode in [
                AuditionMode::Denoised,
                AuditionMode::Vocals,
                AuditionMode::Accompaniment,
                AuditionMode::Original,
            ] {
                core.audition_processing(1, mode, 0.0, 0.0).unwrap();
                assert_eq!(core.state.current_track.as_ref().unwrap().id, 1);
                if same_source {
                    assert_eq!(core.state.queue.current_id, Some(queue_id));
                }
                assert_eq!(core.state.playback.status, expected);
                loop {
                    match commands.recv_timeout(Duration::from_secs(2)).unwrap() {
                        AudioCommand::Load { paused, .. } => {
                            assert_eq!(paused, expected == PlaybackStatus::Paused);
                        }
                        AudioCommand::Audition { paused, .. } => {
                            assert_eq!(paused, expected == PlaybackStatus::Paused);
                            break;
                        }
                        _ => {}
                    }
                }
            }
            core.previous().unwrap();
            assert_eq!(core.state.queue.current_id, Some(queue_id));
            assert_eq!(core.state.playback.status, expected);
        }
    }
}

fn assert_navigation_source_ready(commands: &Receiver<AudioCommand>, status: PlaybackStatus) {
    assert!(matches!(
        commands.recv_timeout(Duration::from_secs(2)).unwrap(),
        AudioCommand::StopAndSnapshot(_)
    ));
    if status != PlaybackStatus::Stopped {
        assert!(matches!(
            commands.recv_timeout(Duration::from_secs(2)).unwrap(),
            AudioCommand::Load { .. }
        ));
    }
}

#[test]
fn mix_preparation_preserves_current_source_until_successful_handoff() {
    for status in [
        PlaybackStatus::Playing,
        PlaybackStatus::Paused,
        PlaybackStatus::Stopped,
    ] {
        let (directory, mut core) = fixture();
        source(directory.path());
        write_pcm_frames(&directory.path().join("2.wav"), 100);
        prepare_mix(&mut core);
        let commands = recording_audio(&mut core);
        core.start_with_status(2, QueueHistory::Record, status)
            .unwrap();
        assert_navigation_source_ready(&commands, status);
        let generation = core.transport.generation;
        let selection = core.state.queue.current_id;
        core.audition_processing(1, AuditionMode::Mix, 0.0, 0.0)
            .unwrap();
        assert_eq!(core.transport.generation, generation);
        assert_eq!(core.state.queue.current_id, selection);
        assert_eq!(core.state.playback.status, status);
        assert!(recorded_audio(&audio_port(&mut core), &commands).is_empty());
        let event = mix_completion(&mut core);
        core.processing_event(event);
        let expected = if status == PlaybackStatus::Playing {
            PlaybackStatus::Playing
        } else {
            PlaybackStatus::Paused
        };
        assert_eq!(core.state.current_track.as_ref().unwrap().id, 1);
        assert_eq!(core.state.playback.status, expected);
        assert_eq!(core.processing.audition_id(), Some(1));
        loop {
            if let AudioCommand::Audition { paused, .. } =
                commands.recv_timeout(Duration::from_secs(2)).unwrap()
            {
                assert_eq!(paused, expected == PlaybackStatus::Paused);
                break;
            }
        }
    }
}

#[test]
fn failed_cancelled_or_revoked_mix_preparation_never_opens_its_source() {
    for action in ["failure", "cancel", "stop", "source", "bypass"] {
        let (directory, mut core) = fixture();
        source(directory.path());
        write_pcm_frames(&directory.path().join("2.wav"), 100);
        prepare_mix(&mut core);
        let commands = recording_audio(&mut core);
        core.processing.panic_after_mix = action == "failure";
        core.audition_processing(1, AuditionMode::Mix, 0.0, 0.0)
            .unwrap();
        let port = audio_port(&mut core);
        assert!(recorded_audio(&port, &commands).is_empty());
        let event = mix_completion(&mut core);
        match action {
            "cancel" => core.cancel_processing(1).unwrap(),
            "stop" => core.command(Command::Stop).map(|_| ()).unwrap(),
            "source" => core
                .command(Command::PlayQueue { queue_id: 2 })
                .map(|_| ())
                .unwrap(),
            "bypass" => {
                core.processing_bypass(true, &mut None).unwrap();
            }
            "failure" => {}
            _ => unreachable!(),
        }
        let generation = core.transport.generation;
        let selection = core.state.queue.current_id;
        let status = core.state.playback.status;
        core.processing_event(event);
        assert_eq!(core.transport.generation, generation, "{action}");
        assert_eq!(core.state.queue.current_id, selection, "{action}");
        assert_eq!(core.state.playback.status, status, "{action}");
        assert!(core.processing.audition_id().is_none(), "{action}");
        if action == "source" {
            assert_navigation_source_ready(&commands, PlaybackStatus::Playing);
        } else if action == "stop" {
            assert_navigation_source_ready(&commands, PlaybackStatus::Stopped);
        }
        assert!(recorded_audio(&port, &commands).is_empty(), "{action}");
    }
}

#[test]
fn rescanned_cue_audition_reloads_validated_source_without_changing_occurrence() {
    for status in [PlaybackStatus::Playing, PlaybackStatus::Paused] {
        for replace_path in [false, true] {
            for audition in ["denoised", "mix", "cached_graph", "live_graph"] {
                let (directory, mut core) = fixture();
                source(directory.path());
                let original_path = directory.path().join("1.wav");
                let replacement_path = if replace_path {
                    let path = directory.path().join("2.wav");
                    std::fs::copy(&original_path, &path).unwrap();
                    path
                } else {
                    original_path.clone()
                };
                let original = CueSegment {
                    sheet: directory.path().join("album.cue"),
                    number: 1,
                    start_frame: 0,
                    end_frame: Some(3),
                };
                let track_id = register_cue(
                    &mut core,
                    &original_path,
                    original.clone(),
                    "Original segment",
                );
                let old_id = core
                    .start_processing(track_id, ProcessingOperation::Denoise, None)
                    .unwrap();
                complete(&mut core);
                core.enqueue(&[track_id, track_id]).unwrap();
                let queue_ids = core.store.queue_ids().unwrap();
                let queue_id = *queue_ids.last().unwrap();
                edit_preferences(&mut core, |config| config.shuffle = true);
                let commands = recording_audio(&mut core);
                core.start_with_status(queue_id, QueueHistory::Record, status)
                    .unwrap();
                assert_navigation_source_ready(&commands, status);
                let history = core.transport.history.clone();
                let history_cursor = core.transport.history_cursor;
                let generation = core.transport.generation;
                let changed = CueSegment {
                    start_frame: 1,
                    end_frame: Some(5),
                    ..original.clone()
                };
                assert_eq!(
                    register_cue(
                        &mut core,
                        &replacement_path,
                        changed.clone(),
                        "Rescanned segment",
                    ),
                    track_id
                );
                assert!(matches!(
                    commands.recv_timeout(Duration::from_secs(2)).unwrap(),
                    AudioCommand::Metadata { generation: value, .. } if value == generation
                ));
                assert_eq!(
                    core.transport.session.as_ref().unwrap().loaded_track.cue,
                    Some(original)
                );
                let error = core
                    .audition_processing(old_id, AuditionMode::Denoised, 0.0, 0.0)
                    .unwrap_err();
                assert!(error.to_string().contains("source identity changed"));
                assert_eq!(core.transport.generation, generation);
                assert!(recorded_audio(&audio_port(&mut core), &commands).is_empty());

                let id = if audition.ends_with("graph") {
                    core.processing_graph_run(
                        track_id,
                        graph_port(2, 0),
                        if audition == "live_graph" {
                            GraphExecutionMode::Auto
                        } else {
                            GraphExecutionMode::Offline
                        },
                    )
                    .unwrap()
                } else {
                    core.start_processing(track_id, ProcessingOperation::Denoise, None)
                        .unwrap()
                };
                if audition == "mix" {
                    let mut event = completion(&mut core);
                    let rivu_processing::Event::Finished {
                        result: Ok(result), ..
                    } = &mut event
                    else {
                        panic!("native processing did not produce PCM");
                    };
                    populate_stems(result);
                    core.processing_event(event);
                } else {
                    complete(&mut core);
                }
                match audition {
                    "cached_graph" => {
                        core.processing_graph_audition(id, graph_port(2, 0))
                            .unwrap();
                    }
                    "live_graph" => {}
                    _ => {
                        core.audition_processing(
                            id,
                            if audition == "mix" {
                                AuditionMode::Mix
                            } else {
                                AuditionMode::Denoised
                            },
                            0.0,
                            0.0,
                        )
                        .unwrap();
                        if audition == "mix" {
                            let event = mix_completion(&mut core);
                            core.processing_event(event);
                        }
                    }
                }
                assert_eq!(
                    core.processing_status(id).unwrap().phase,
                    ProcessingPhase::Complete
                );
                assert_eq!(core.processing.audition_id(), Some(id), "{audition}");
                assert!(core.pending_processing_audition.is_none());
                assert_ne!(core.transport.generation, generation);
                assert_eq!(core.state.playback.status, status);
                assert_eq!(core.state.queue.current_id, Some(queue_id));
                assert_eq!(core.store.queue_ids().unwrap(), queue_ids);
                assert_eq!(core.transport.history, history);
                assert_eq!(core.transport.history_cursor, history_cursor);
                let loaded = &core.transport.session.as_ref().unwrap().loaded_track;
                assert_eq!(loaded.path, replacement_path);
                assert_eq!(loaded.cue, Some(changed.clone()));
                let mut loaded_replacement = false;
                loop {
                    match commands.recv_timeout(Duration::from_secs(2)).unwrap() {
                        AudioCommand::Load {
                            path,
                            range,
                            paused,
                            ..
                        } => {
                            assert_eq!(path, replacement_path);
                            let range = range.unwrap();
                            assert_eq!(range.start_seconds, changed.start_seconds());
                            assert_eq!(range.end_seconds, changed.end_seconds());
                            assert_eq!(paused, status == PlaybackStatus::Paused);
                            loaded_replacement = true;
                        }
                        AudioCommand::Audition {
                            path, paused, pcm, ..
                        } => {
                            assert!(loaded_replacement);
                            assert_eq!(path, replacement_path);
                            assert_eq!(paused, status == PlaybackStatus::Paused);
                            assert!(pcm.is_some());
                            break;
                        }
                        AudioCommand::GraphAudition {
                            path,
                            range,
                            paused,
                            ..
                        } => {
                            assert!(loaded_replacement);
                            assert_eq!(path, replacement_path);
                            assert_eq!(range.unwrap().start_seconds, changed.start_seconds());
                            assert_eq!(paused, status == PlaybackStatus::Paused);
                            break;
                        }
                        _ => {}
                    }
                }
                assert!(
                    core.audition_processing(old_id, AuditionMode::Denoised, 0.0, 0.0)
                        .is_err()
                );
                assert_eq!(core.processing.audition_id(), Some(id));
            }
        }
    }
}

#[test]
fn processing_replacement_does_not_inherit_natural_autoplay_failure_recovery() {
    let (directory, mut core) = fixture();
    source(directory.path());
    let _commands = recording_audio(&mut core);
    edit_preferences(&mut core, |config| config.repeat = RepeatMode::All);
    playing(&mut core, 1);
    core.advance_with_status(true, PlaybackStatus::Playing)
        .unwrap();
    core.processing_graph_run(1, graph_port(2, 0), GraphExecutionMode::Realtime)
        .unwrap();
    complete(&mut core);
    assert!(core.processing.audition_projection().is_some());
    let selected = core.state.queue.current_id;
    core.audio_event(AudioEvent::Failed {
        generation: core.transport.generation,
        kind: audio::AudioFailureKind::Source,
        message: "processing decoder failed".into(),
    })
    .unwrap();
    assert_eq!(core.state.queue.current_id, selected);
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    assert_eq!(
        core.state.system.last_error.as_deref(),
        Some("processing decoder failed")
    );
}
