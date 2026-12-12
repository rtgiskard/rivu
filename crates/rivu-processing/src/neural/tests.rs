use super::subprocess_fixture::{Fixture, MONO, STEREO, Worker};
use super::*;
use ModelOutputRetention::{BothStems, Speech, Vocals};
use rivu_utils::test_support::run_in_subprocess;
use std::io::Cursor;

// Bound setup and probing as well as I/O and worker reaping.
const SUBPROCESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[test]
fn readiness_cancellation_is_sticky_before_and_during_wait() {
    use std::{sync::mpsc, thread, time::Duration};

    let cancel = Arc::new(Cancellation::new().unwrap());
    let worker_cancel = Arc::clone(&cancel);
    let (started, start) = mpsc::channel();
    let (finished, finish) = mpsc::channel();
    let worker = thread::spawn(move || {
        let mut readiness = [libc::pollfd {
            fd: worker_cancel.wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        started.send(()).unwrap();
        let error = wait_ready(&mut readiness, &worker_cancel).unwrap_err();
        finished.send(error.to_string()).unwrap();
    });
    start.recv_timeout(Duration::from_secs(5)).unwrap();
    cancel.cancel();
    assert_eq!(
        finish.recv_timeout(Duration::from_secs(5)).unwrap(),
        "Processing cancelled"
    );
    worker.join().unwrap();

    // Repeated cancellation neither consumes nor needs another wake. This
    // also covers cancellation between the flag check and entering poll.
    cancel.cancel();
    let mut readiness = [libc::pollfd {
        fd: cancel.wake.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }];
    // SAFETY: readiness borrows the still-live eventfd for this call only.
    assert_eq!(unsafe { libc::poll(readiness.as_mut_ptr(), 1, 0) }, 1);
    assert_ne!(readiness[0].revents & libc::POLLIN, 0);
    assert_eq!(
        wait_ready(&mut readiness, &cancel).unwrap_err().to_string(),
        "Processing cancelled"
    );
}

#[test]
fn readiness_pidfd_waits_for_exit_after_both_output_eofs() {
    if rivu_utils::test_support::run_in_subprocess(std::time::Duration::from_secs(20)) {
        return;
    }
    let cancel = Cancellation::new().unwrap();
    let mut child = NeuralChild::spawn(
        Command::new("/bin/sh")
            .arg("-c")
            .arg("exec 1>&- 2>&-; IFS= read -r release")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )
    .unwrap();
    let mut byte = [0u8];
    assert_eq!(
        child
            .process
            .stdout
            .as_mut()
            .unwrap()
            .read(&mut byte)
            .unwrap(),
        0
    );
    assert_eq!(
        child
            .process
            .stderr
            .as_mut()
            .unwrap()
            .read(&mut byte)
            .unwrap(),
        0
    );
    assert!(child.try_wait().unwrap().is_none());
    let mut readiness = [libc::pollfd {
        fd: child.exit_ready.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }];
    child
        .process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"exit\n")
        .unwrap();
    wait_ready(&mut readiness, &cancel).unwrap();
    assert_ne!(readiness[0].revents & libc::POLLIN, 0);
    assert!(child.try_wait().unwrap().unwrap().success());
}

#[test]
fn readiness_failure_reports_errno_and_reaps_the_child() {
    let cancel = Cancellation::new().unwrap();
    let child = NeuralChild::spawn(
        Command::new("/bin/sh")
            .arg("-c")
            .arg("IFS= read -r release")
            .stdin(Stdio::piped()),
    )
    .unwrap();
    let pid = child.process.id();
    let mut readiness = [libc::pollfd {
        fd: i32::MAX,
        events: libc::POLLIN,
        revents: 0,
    }];
    let error = wait_ready(&mut readiness, &cancel).unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<std::io::Error>()
            .unwrap()
            .raw_os_error(),
        Some(libc::EBADF)
    );
    drop(child);
    // SAFETY: WNOHANG queries only this child PID and retains no pointers.
    assert_eq!(
        unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) },
        -1
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[test]
fn runtime_preflight_binds_worker_manifest_and_lexical_interpreter_identity() {
    use std::os::unix::fs::symlink;
    let directory = tempfile::tempdir().unwrap();
    let manifest = directory.path().join("manifest.json");
    let worker = directory.path().join("worker.py");
    let other_worker = directory.path().join("other-worker.py");
    let interpreter = directory.path().join("venv-python");
    let other_interpreter = directory.path().join("other-venv-python");
    std::fs::write(&worker, b"not executed by preflight").unwrap();
    std::fs::write(&other_worker, b"not executed by preflight").unwrap();
    let executable = std::env::current_exe().unwrap();
    symlink(&executable, &interpreter).unwrap();
    symlink(&executable, &other_interpreter).unwrap();
    let config = rivu_format::config::NeuralConfig {
        worker: worker.clone(),
        speech_manifest: Some(manifest.clone()),
        speech_interpreter: interpreter.clone(),
        ..Default::default()
    };
    let write_manifest = |runtime: &serde_json::Value| {
        std::fs::write(
            &manifest,
            serde_json::json!({
                "id":"DeepFilterNet3", "operation":"speech", "runtime":runtime,
            })
            .to_string(),
        )
        .unwrap();
    };
    let runtime = serde_json::json!({
        "worker":worker, "model_manifest":manifest, "interpreter":interpreter,
    });
    write_manifest(&runtime);
    let prepare_model = |config: &rivu_format::config::NeuralConfig| {
        prepare(
            ProcessingOperation::Speech,
            config,
            48_000,
            &[audio::Channel::FrontCenter],
            &mut ModelProvenance::default(),
            &AtomicBool::new(false),
        )
    };
    assert!(prepare_model(&config).is_ok());
    let mut changed = config.clone();
    changed.worker = other_worker;
    assert!(
        prepare_model(&changed)
            .err()
            .unwrap()
            .to_string()
            .contains("Configured neural runtime")
    );
    changed = config.clone();
    changed.speech_interpreter = other_interpreter;
    // Canonicalizing both would wrongly accept two distinct virtualenv paths.
    assert_eq!(
        changed.speech_interpreter.canonicalize().unwrap(),
        interpreter.canonicalize().unwrap()
    );
    assert!(
        prepare_model(&changed)
            .err()
            .unwrap()
            .to_string()
            .contains("Configured neural runtime")
    );
    let mut changed_runtime = runtime;
    changed_runtime["model_manifest"] = serde_json::json!(directory.path().join("other.json"));
    write_manifest(&changed_runtime);
    assert!(
        prepare_model(&config)
            .err()
            .unwrap()
            .to_string()
            .contains("Configured neural runtime")
    );
}

#[test]
fn subprocess_success_preserves_pcm_and_maps_stems() {
    if run_in_subprocess(SUBPROCESS_TIMEOUT) {
        return;
    }
    Fixture::new(Worker::Wet("success"), BothStems, STEREO, 8201).assert_success();
}

#[test]
fn subprocess_dry_reuses_input_storage_without_pcm_roundtrip() {
    if run_in_subprocess(SUBPROCESS_TIMEOUT) {
        return;
    }
    for layout in [MONO, STEREO] {
        Fixture::new(Worker::RealDry, Speech, layout, 8201).assert_success();
    }
}

#[test]
fn subprocess_dry_requires_valid_completion_and_successful_exit() {
    if run_in_subprocess(SUBPROCESS_TIMEOUT) {
        return;
    }
    for (worker, expected) in [
        ("dry-nonzero", "Neural interpreter failed"),
        (
            "dry-unexpected-pcm",
            "Unexpected PCM for retained dry input",
        ),
        (
            "dry-stream-output",
            "Missing or truncated neural output: speech",
        ),
        ("dry-misaligned", "Neural completion alignment mismatch"),
    ] {
        Fixture::new(Worker::Dry(worker), Speech, MONO, 37).assert_failure(expected);
    }
}

#[test]
fn subprocess_failure_after_pcm_discards_unpublished_output() {
    if run_in_subprocess(SUBPROCESS_TIMEOUT) {
        return;
    }
    Fixture::new(Worker::Wet("failure-after-pcm"), Speech, MONO, 8201)
        .assert_failure("fixture failure after PCM");
}

#[cfg(not(feature = "onnx"))]
#[test]
fn disabled_onnx_rejects_native_manifest_without_python_fallback() {
    if run_in_subprocess(SUBPROCESS_TIMEOUT) {
        return;
    }
    let error = Fixture::new(Worker::NativeManifest, Speech, MONO, 1).rejection();
    assert!(error.to_string().contains("onnx feature"), "{error:#}");
}

#[cfg(feature = "onnx")]
#[test]
fn enabled_onnx_rejects_invalid_native_manifest_without_python_fallback() {
    if run_in_subprocess(SUBPROCESS_TIMEOUT) {
        return;
    }
    let error = Fixture::new(Worker::NativeManifest, Speech, MONO, 1).rejection();
    // The native consumer must parse the manifest, rather than try Python.
    assert!(
        error.downcast_ref::<serde_json::Error>().is_some(),
        "{error:#}"
    );
}

#[cfg(feature = "onnx")]
#[test]
fn native_prepare_rejects_invalid_manifest_contracts_and_preserves_provenance() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("manifest.json");
    let base = serde_json::json!({
        "version":1, "operation":"speech", "id":"GTCRN", "backend":"onnx",
        "model":"model.onnx",
    });
    let config = rivu_format::config::NeuralConfig {
        speech_manifest: Some(path.clone()),
        worker: directory.path().join("must-not-start.py"),
        speech_wet_mix: 0.0,
        ..Default::default()
    };
    for (field, value, expected) in [
        ("version", serde_json::json!(2), "manifest contract"),
        (
            "version",
            serde_json::json!("1"),
            "Reading native speech manifest",
        ),
        (
            "id",
            serde_json::json!("unknown"),
            "Unsupported native speech model",
        ),
        (
            "model",
            serde_json::json!(false),
            "Reading native speech manifest",
        ),
    ] {
        let mut manifest = base.clone();
        manifest[field] = value;
        std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let mut provenance = ModelProvenance::default();
        let error = prepare(
            ProcessingOperation::Speech,
            &config,
            48_000,
            &[audio::Channel::FrontCenter],
            &mut provenance,
            &AtomicBool::new(false),
        )
        .err()
        .expect("invalid native manifest must fail during preparation");
        assert!(error.to_string().contains(expected), "{field}: {error:#}");
        assert!(provenance.sha256.is_none());
        assert_eq!(
            provenance.id.as_deref(),
            Some(if field == "id" { "unknown" } else { "GTCRN" })
        );
    }
}

#[test]
fn prepare_rejects_nonregular_manifests_without_waiting_for_a_writer() {
    if rivu_utils::test_support::run_in_subprocess(std::time::Duration::from_secs(5)) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let fifo = directory.path().join("manifest.fifo");
    let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: name is NUL terminated and mkfifo retains no pointer.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let link = directory.path().join("manifest-link");
    std::os::unix::fs::symlink(&fifo, &link).unwrap();
    // No writer is ever opened: a blocking open must be killed by the
    // subprocess deadline rather than hanging the test runner.
    for manifest in [&fifo, &link, &directory.path().to_path_buf()] {
        for operation in [ProcessingOperation::Speech, ProcessingOperation::Separate] {
            let config = rivu_format::config::NeuralConfig {
                speech_manifest: Some(manifest.clone()),
                separation_manifest: Some(manifest.clone()),
                ..Default::default()
            };
            let mut provenance = ModelProvenance::default();
            let error = prepare(
                operation,
                &config,
                48_000,
                &[audio::Channel::FrontLeft, audio::Channel::FrontRight],
                &mut provenance,
                &AtomicBool::new(false),
            )
            .err()
            .expect("nonregular manifest must fail during preparation");
            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::InvalidInput
            );
            assert!(provenance.id.is_none());
        }
    }
}

#[test]
fn prepare_regular_manifests_and_symlinks_reach_existing_parser() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("manifest.json");
    let link = directory.path().join("manifest-link.json");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    let worker = directory.path().join("worker.py");
    std::fs::write(&worker, b"").unwrap();
    for operation in [ProcessingOperation::Speech, ProcessingOperation::Separate] {
        for manifest in [&path, &link] {
            let config = rivu_format::config::NeuralConfig {
                speech_manifest: Some(manifest.clone()),
                separation_manifest: Some(manifest.clone()),
                worker: worker.clone(),
                ..Default::default()
            };
            let mut provenance = ModelProvenance::default();
            std::fs::write(&path, br#"{"id":"regular-fixture","backend":"python"}"#).unwrap();
            let prepared = prepare(
                operation,
                &config,
                48_000,
                &[audio::Channel::FrontLeft, audio::Channel::FrontRight],
                &mut provenance,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert!(matches!(prepared.backend, PreparedBackend::Python { .. }));
            assert_eq!(provenance.id.as_deref(), Some("regular-fixture"));
            std::fs::write(&path, b"not json").unwrap();
            let error = prepare(
                operation,
                &config,
                48_000,
                &[audio::Channel::FrontLeft, audio::Channel::FrontRight],
                &mut ModelProvenance::default(),
                &AtomicBool::new(false),
            )
            .err()
            .expect("invalid regular manifest must reach JSON parsing");
            assert!(
                error
                    .downcast_ref::<serde_json::Error>()
                    .unwrap()
                    .is_syntax()
            );
        }
    }
}

#[test]
fn cancelled_preparation_does_not_open_the_manifest() {
    let config = rivu_format::config::NeuralConfig::default();
    let error = prepare(
        ProcessingOperation::Speech,
        &config,
        48_000,
        &[audio::Channel::FrontCenter],
        &mut ModelProvenance::default(),
        &AtomicBool::new(true),
    )
    .err()
    .unwrap();
    assert!(error.to_string().contains("cancelled"));
}

#[test]
fn subprocess_complete_then_nonzero_exit_is_failure() {
    if run_in_subprocess(SUBPROCESS_TIMEOUT) {
        return;
    }
    Fixture::new(Worker::Wet("complete-then-nonzero"), Speech, MONO, 8201)
        .assert_failure("Neural interpreter failed");
}

#[test]
fn subprocess_multi_window_duplex_backpressure_preserves_pcm() {
    if run_in_subprocess(SUBPROCESS_TIMEOUT) {
        return;
    }
    // More than the Linux maximum default pipe capacity in both directions;
    // the worker flushes each output window before reading the next input.
    Fixture::new(Worker::Wet("success"), Speech, MONO, 524_325).assert_success();
}

#[test]
fn neural_rejects_wrong_speakers_and_reversed_stereo_without_starting_worker() {
    use audio::Channel::*;
    if run_in_subprocess(SUBPROCESS_TIMEOUT) {
        return;
    }
    for (retain, layout) in [
        (Speech, [FrontLeft].as_slice()),
        (Speech, &[RearLeft, RearRight]),
        (BothStems, &[FrontRight, FrontLeft]),
    ] {
        let error = Fixture::new(Worker::Wet("unsupported-layout"), retain, layout, 1).rejection();
        assert!(error.to_string().contains("speaker layout"), "{error:#}");
    }
}

#[test]
fn subprocess_retains_only_requested_stems_with_a_single_stem_budget() {
    if run_in_subprocess(SUBPROCESS_TIMEOUT) {
        return;
    }
    for retain in [Vocals, ModelOutputRetention::Accompaniment, BothStems] {
        Fixture::new(Worker::RetainedStems, retain, STEREO, 4096).assert_success();
    }
}

#[test]
fn subprocess_validates_discarded_stem_and_completion() {
    if run_in_subprocess(SUBPROCESS_TIMEOUT) {
        return;
    }
    for (worker, expected) in [
        ("discard-nonfinite", "Nonfinite neural output"),
        ("discard-infinity", "Nonfinite neural output"),
        ("discard-unaligned", "Unaligned neural PCM frame"),
        ("discard-empty", "Unaligned neural PCM frame"),
        ("discard-wrong-stream", "Unexpected neural PCM stream"),
        ("discard-excess", "Neural output exceeds source length"),
        (
            "discard-truncated",
            "Missing or truncated neural output: accompaniment",
        ),
        (
            "discard-missing-completion",
            "Neural worker exited without completion",
        ),
        (
            "discard-completion-outputs",
            "Neural completion outputs mismatch",
        ),
        (
            "discard-completion-frames",
            "Neural completion alignment mismatch",
        ),
        ("discard-missing-provenance", "Missing model hash"),
        ("discard-after-completion", "Neural data after completion"),
    ] {
        Fixture::new(Worker::Wet(worker), Vocals, STEREO, 4096).assert_failure(expected);
    }
}

#[test]
fn framing_rejects_oversized_and_every_truncated_prefix() {
    let mut decoder = Decoder::default();
    let mut oversized = Cursor::new([JSON, 1, 0, 1, 0]);
    assert!(decoder.read(&mut oversized, |_, _| Ok(())).is_err());
    let wire = [JSON, 2, 0, 0, 0, b'{', b'}'];
    for end in 1..wire.len() {
        let mut decoder = Decoder::default();
        let mut truncated = Cursor::new(&wire[..end]);
        loop {
            match decoder.read(&mut truncated, |_, _| panic!("accepted truncated frame")) {
                Ok(Some(true)) => {}
                Err(_) => break,
                other => panic!("unexpected truncated-frame result: {other:?}"),
            }
        }
    }
}

#[test]
fn framing_preserves_wire_bits_across_short_reads_and_transient_errors() {
    struct Fragmented {
        input: Cursor<Vec<u8>>,
        calls: usize,
    }
    impl Read for Fragmented {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.calls += 1;
            match self.calls {
                2 => Err(std::io::ErrorKind::WouldBlock.into()),
                4 => Err(std::io::ErrorKind::Interrupted.into()),
                _ => {
                    let count = buffer.len().min(3);
                    self.input.read(&mut buffer[..count])
                }
            }
        }
    }
    // Independent wire oracle: -0.0, 1.25, -1.25 as little-endian f32.
    let payload = [0, 0, 0, 128, 0, 0, 160, 63, 0, 0, 160, 191];
    let mut wire = vec![SPEECH, 12, 0, 0, 0];
    wire.extend_from_slice(&payload);
    wire.extend_from_slice(&[INPUT_END, 0, 0, 0, 0]);
    let mut encoded = Vec::new();
    frame(&mut encoded, SPEECH, &payload).unwrap();
    assert_eq!(encoded, wire[..17]);
    let mut input = Fragmented {
        input: Cursor::new(wire),
        calls: 0,
    };
    let mut decoder = Decoder::default();
    let mut observed = Vec::new();
    loop {
        let state = decoder
            .read(&mut input, |kind, data| {
                observed.push((kind, data.to_vec()));
                Ok(())
            })
            .unwrap();
        if state == Some(false) {
            break;
        }
    }
    assert_eq!(observed, [(SPEECH, payload.to_vec()), (INPUT_END, vec![])]);
    assert!(decoder.is_empty());
}

#[test]
fn framing_accepts_exact_limit_and_rejects_oversized_output() {
    let payload = vec![42; MAX_FRAME];
    let mut encoded = Vec::new();
    frame(&mut encoded, SPEECH, &payload).unwrap();
    assert_eq!(&encoded[..5], &[SPEECH, 0, 0, 1, 0]);
    let mut input = Cursor::new(encoded);
    let mut decoder = Decoder::default();
    let mut received = 0;
    while decoder
        .read(&mut input, |kind, data| {
            assert_eq!(kind, SPEECH);
            assert_eq!(data, payload);
            received += 1;
            Ok(())
        })
        .unwrap()
        == Some(true)
    {}
    assert_eq!(received, 1);
    assert!(frame(&mut Vec::new(), SPEECH, &vec![0; MAX_FRAME + 1]).is_err());
}
