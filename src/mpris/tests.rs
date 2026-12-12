use super::*;
use crate::config::ConfigPersistence;
use crossbeam_channel::bounded;
use rivu_protocol::model::{ConfigMutation, ConfigPatch, PlaybackState, QueueState, Track};
use std::{
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Stdio},
    sync::atomic::{AtomicBool, Ordering},
};

// Installed only in the isolated disconnect-test process.
pub(super) static ARTWORK_POLLED: std::sync::OnceLock<crossbeam_channel::Sender<()>> =
    std::sync::OnceLock::new();

fn runtime_fixture() -> (tempfile::TempDir, crate::core::CoreRuntime) {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.toml");
    crate::config::Config {
        media_read_buffer_mib: 1,
        ffmpeg_enabled: false,
        mpris_enabled: false,
        ..Default::default()
    }
    .save(&config)
    .unwrap();
    let runtime = crate::core::CoreRuntime::start(directory.path(), &config).unwrap();
    (directory, runtime)
}

fn queue_and_wait(handle: &CoreHandle, paths: Vec<PathBuf>) {
    let ack = async_io::block_on(handle.request_ack(Command::QueueExternalPaths {
        paths,
        index: None,
        expected_revision: None,
    }));
    assert!(ack.is_success(), "{:?}", ack.error());
    async_io::block_on(handle.wait_task(rivu_protocol::model::TaskTarget::Scan {
        id: match ack.output() {
            Some(rivu_protocol::wire::CommandOutput::Scan(id)) => *id,
            other => panic!("Expected scan output, got {other:?}"),
        },
    }))
    .unwrap();
}

fn set_enabled(handle: &CoreHandle, enabled: bool) {
    let baseline = rivu_format::config::Config {
        mpris_enabled: !enabled,
        ..Default::default()
    };
    let draft = rivu_format::config::Config {
        mpris_enabled: enabled,
        ..baseline.clone()
    };
    let ack = async_io::block_on(handle.request_ack(Command::MutateConfig {
        change: ConfigMutation::Settings(Box::new(ConfigPatch::between(&baseline, &draft))),
    }));
    assert!(ack.is_success(), "{:?}", ack.error());
}

#[track_caller]
fn wait_status(handle: &CoreHandle, expected: &str) {
    let sections = rivu_protocol::response::StateSections {
        system: true,
        ..Default::default()
    };
    let changes = handle.subscribe_revisions(RevisionInterest::Sections(sections));
    let status = || handle.state(sections).system.unwrap().mpris_status;
    let result = async_io::block_on(rivu_protocol::transport::timeout(
        Duration::from_secs(5),
        async {
            while status() != expected {
                changes.recv().await.unwrap();
            }
        },
    ));
    assert!(
        result.is_ok(),
        "timed out waiting for {expected:?}; got {:?}",
        status()
    );
}

struct Dropped(Arc<AtomicBool>);

impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn initially_disabled_manager_reports_status_without_bus_registration() {
    let (directory, mut runtime) = runtime_fixture();
    let manager = MprisController::start(
        runtime.handle.clone(),
        AppHandle::new(&runtime, directory.path()),
        Arc::new(
            ArtworkManager::new(directory.path())
                .with_default_image(rivu_presentation::DEFAULT_ARTWORK_SVG),
        ),
        runtime.test_executor(),
        Arc::clone(runtime.test_workers()),
    );
    wait_status(&runtime.handle, "Desktop media controls disabled");
    drop(manager);
    runtime.control.request_shutdown().unwrap();
    runtime.join().unwrap();
}

#[test]
fn registration_panic_becomes_an_error_and_manager_drop_contains_panics() {
    let (_directory, mut runtime) = runtime_fixture();
    let mut attempt = Registration::spawn(runtime.test_executor(), async {
        panic!("registration panic regression");
    });
    async_io::block_on(attempt.result()).unwrap_err();

    let (stop, _stopped) = oneshot::channel();
    let worker = runtime.test_executor().spawn(async {
        panic!("manager panic regression");
    });
    drop(MprisController {
        stop: Some(stop),
        worker: Some(worker),
    });
    runtime.control.request_shutdown().unwrap();
    runtime.join().unwrap();
}

#[test]
fn registration_cancellation_drops_pending_build_before_retirement_returns() {
    let (_directory, mut runtime) = runtime_fixture();
    let dropped = Arc::new(AtomicBool::new(false));
    let guard = Dropped(Arc::clone(&dropped));
    let (polled, entered) = bounded(1);
    let attempt = Registration::spawn(runtime.test_executor(), async move {
        let _guard = guard;
        polled.send(()).unwrap();
        futures::future::pending::<Result<Connection>>().await
    });
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    async_io::block_on(attempt.cancel());
    assert!(dropped.load(Ordering::SeqCst));
    runtime.control.request_shutdown().unwrap();
    runtime.join().unwrap();
}

#[test]
fn artwork_retirement_waits_for_physical_completion() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(15)) {
        return;
    }
    let pool = crate::execution::BlockingExecutor::new(1);
    let retired = Arc::new(AtomicBool::new(false));
    let worker_retired = Arc::clone(&retired);
    let (started, entered) = bounded(1);
    let (release, released) = bounded(1);
    let completion = async move {
        pool.execute(move || {
            started.send(()).unwrap();
            released.recv_timeout(Duration::from_secs(5)).unwrap();
            worker_retired.store(true, Ordering::Release);
        })
        .await
        .map_err(|error| zbus::Error::Failure(error.to_string()))?;
        Ok((ArtworkIdentity::new(crate::artwork_source(&track(1))), None))
    }
    .boxed();
    let mut load = ArtworkLoad {
        cancelled: Arc::new(AtomicBool::new(false)),
        completion,
    };
    assert!((&mut load.completion).now_or_never().is_none());
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    let mut retirement = Box::pin(load.retire());
    assert!(retirement.as_mut().now_or_never().is_none());
    assert!(!retired.load(Ordering::Acquire));
    release.send(()).unwrap();
    async_io::block_on(retirement);
    assert!(retired.load(Ordering::Acquire));
}

#[test]
fn cancelling_unstarted_artwork_preserves_cache_only_behavior() {
    let (directory, mut runtime) = runtime_fixture();
    let artwork = Arc::new(
        ArtworkManager::new(directory.path())
            .with_default_image(rivu_presentation::DEFAULT_ARTWORK_SVG),
    );
    let state = MprisSnapshot {
        queue: QueueState {
            total: 1,
            current_id: Some(1),
            current_position: Some(0),
            revision: 0,
            structure_revision: 0,
            filter_revision: 0,
        },
        current_track: Some(Arc::new(track(1))),
        playback: PlaybackState::default(),
        shutting_down: false,
    };
    let load = load_artwork(runtime.test_workers(), &state, &artwork, &None).unwrap();
    async_io::block_on(load.retire());
    assert!(
        artwork
            .cached_result(crate::artwork_source(state.current_track().unwrap()))
            .is_none()
    );
    assert!(artwork.cached_default().is_none());
    runtime.control.request_shutdown().unwrap();
    runtime.join().unwrap();
}

#[test]
fn publisher_cancellation_drops_pending_send_before_retirement_returns() {
    let (_directory, mut runtime) = runtime_fixture();
    let dropped = Arc::new(AtomicBool::new(false));
    let guard = Dropped(Arc::clone(&dropped));
    let (cancel, mut cancelled) = oneshot::channel();
    let (polled, entered) = bounded(1);
    let publisher = runtime.test_executor().spawn(async move {
        publish_until_cancelled(&mut cancelled, async move {
            let _guard = guard;
            polled.send(()).unwrap();
            futures::future::pending::<zbus::Result<()>>().await
        })
        .await
    });
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    cancel.send(()).unwrap();
    assert!(!async_io::block_on(publisher).unwrap());
    assert!(dropped.load(Ordering::SeqCst));
    runtime.control.request_shutdown().unwrap();
    runtime.join().unwrap();
}

#[test]
fn publisher_cancellation_wins_ready_error() {
    let (cancel, mut cancelled) = oneshot::channel();
    cancel.send(()).unwrap();
    assert!(
        !async_io::block_on(publish_until_cancelled(&mut cancelled, async {
            panic!("cancelled publication must not be polled");
        }))
        .unwrap()
    );
}

// These tests use an isolated session bus, never the user's desktop bus.
struct TestBus {
    child: Child,
    address: String,
}

impl TestBus {
    fn start() -> Self {
        Self::start_at(None)
    }

    fn start_at(address: Option<&str>) -> Self {
        let mut command = std::process::Command::new("dbus-daemon");
        command.args(["--session", "--nofork", "--print-address=1"]);
        if let Some(address) = address {
            command.arg(format!("--address={address}"));
        }
        let child = command
            .stdout(Stdio::piped())
            .spawn()
            .expect("MPRIS lifecycle tests require dbus-daemon");
        // Own the daemon before waiting, so a failed address handshake
        // kills and reaps it during unwinding as well.
        let mut bus = Self {
            child,
            address: String::new(),
        };
        let stdout = bus.child.stdout.take().unwrap();
        let (send, address) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut address = String::new();
            let result = BufReader::new(stdout)
                .read_line(&mut address)
                .map(|_| address);
            let _ = send.send(result);
        });
        bus.address = address
            .recv_timeout(Duration::from_secs(5))
            .expect("isolated D-Bus daemon did not publish its address")
            .unwrap()
            .trim()
            .to_owned();
        assert!(
            !bus.address.is_empty(),
            "isolated D-Bus daemon exited before publishing its address"
        );
        bus
    }

    fn disconnect(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    fn has_player(&self) -> bool {
        let connection = self.connect();
        async_io::block_on(rivu_protocol::transport::timeout(
            Duration::from_secs(5),
            async {
                zbus::fdo::DBusProxy::new(&connection)
                    .await
                    .unwrap()
                    .name_has_owner(BUS_NAME.try_into().unwrap())
                    .await
                    .unwrap()
            },
        ))
        .unwrap()
    }

    fn connect(&self) -> Connection {
        async_io::block_on(rivu_protocol::transport::timeout(
            Duration::from_secs(5),
            Builder::address(self.address.as_str()).build(),
        ))
        .expect("isolated D-Bus connection timed out")
        .unwrap()
    }

    fn serve_root(&self, app: AppHandle) -> Connection {
        async_io::block_on(rivu_protocol::transport::timeout(
            Duration::from_secs(5),
            Builder::address(self.address.as_str())
                .name(BUS_NAME)
                .allow_name_replacements(false)
                .replace_existing_names(false)
                .serve_at(OBJECT_PATH, Root { app })
                .build(),
        ))
        .expect("isolated D-Bus root registration timed out")
        .unwrap()
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn idle_bus_disconnect_reports_unavailable_and_toggle_registers_again() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    let bus_directory = tempfile::tempdir().unwrap();
    let address = format!("unix:path={}", bus_directory.path().join("bus").display());
    let mut bus = TestBus::start_at(Some(&address));
    // This exact-test subprocess has no application threads or other tests
    // reading the environment; set it before starting Core and zbus.
    unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &address) };
    let (directory, mut runtime) = runtime_fixture();
    let app = AppHandle::new(&runtime, directory.path());
    let manager = MprisController::start(
        runtime.handle.clone(),
        app.clone(),
        Arc::new(ArtworkManager::new(directory.path())),
        runtime.test_executor(),
        Arc::clone(runtime.test_workers()),
    );
    wait_status(&runtime.handle, "Desktop media controls disabled");
    set_enabled(&runtime.handle, true);
    wait_status(&runtime.handle, "Connected to desktop media controls");
    let revisions = runtime.handle.subscribe_revisions(RevisionInterest::Mpris);
    assert!(runtime.handle.mpris_snapshot().current_track().is_none());

    bus.disconnect();
    wait_status(
        &runtime.handle,
        "MPRIS unavailable: session bus disconnected",
    );
    assert!(revisions.try_recv().is_err());
    // SIGKILL may leave the private filesystem socket behind.
    std::fs::remove_file(bus_directory.path().join("bus"))
        .or_else(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(error)
            }
        })
        .unwrap();
    bus = TestBus::start_at(Some(&address));
    assert!(!bus.has_player());
    set_enabled(&runtime.handle, false);
    wait_status(&runtime.handle, "Desktop media controls disabled");
    set_enabled(&runtime.handle, true);
    wait_status(&runtime.handle, "Connected to desktop media controls");
    assert!(bus.has_player());

    set_enabled(&runtime.handle, false);
    wait_status(&runtime.handle, "Desktop media controls disabled");
    let replacement = bus.serve_root(app.clone());
    async_io::block_on(replacement.close()).unwrap();
    set_enabled(&runtime.handle, true);
    wait_status(&runtime.handle, "Connected to desktop media controls");
    drop(manager);
    wait_status(&runtime.handle, "Connected to desktop media controls");
    let replacement = bus.serve_root(app);
    async_io::block_on(replacement.close()).unwrap();
    runtime.control.request_shutdown().unwrap();
    runtime.join().unwrap();
}

#[test]
fn bus_disconnect_reports_before_artwork_retirement_and_preserves_disable() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    disconnect_during_artwork_retirement(false);
}

#[test]
fn bus_disconnect_preserves_reenable_during_artwork_retirement() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    disconnect_during_artwork_retirement(true);
}

fn disconnect_during_artwork_retirement(reenable: bool) {
    let bus_directory = tempfile::tempdir().unwrap();
    let address = format!("unix:path={}", bus_directory.path().join("bus").display());
    let mut bus = TestBus::start_at(Some(&address));
    // Environment mutation is confined to this exact-test subprocess,
    // before any application threads or zbus connections exist.
    unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &address) };
    let (directory, mut runtime) = runtime_fixture();
    let path = directory.path().join("selected.wav");
    rivu_audio::test_support::write_i16_wav(&path, 1, 8_000, [0]).unwrap();
    queue_and_wait(&runtime.handle, vec![path]);
    assert!(async_io::block_on(runtime.handle.request_ack(Command::Next)).is_success());

    // Hold the only execution slot: even cancelling an unstarted artwork
    // load must await that slot and its physical completion boundary.
    let workers = BlockingExecutor::new(1);
    let blocked_workers = Arc::clone(&workers);
    let (started, entered) = bounded(1);
    let (release, released) = bounded(1);
    let blocker = runtime.test_executor().spawn(async move {
        blocked_workers
            .execute(move || {
                started.send(()).unwrap();
                released.recv_timeout(Duration::from_secs(10)).unwrap();
            })
            .await
            .unwrap();
    });
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    let (polled, pending) = bounded(1);
    ARTWORK_POLLED.set(polled).unwrap();
    let manager = MprisController::start(
        runtime.handle.clone(),
        AppHandle::new(&runtime, directory.path()),
        Arc::new(ArtworkManager::new(directory.path())),
        runtime.test_executor(),
        workers,
    );
    wait_status(&runtime.handle, "Desktop media controls disabled");
    set_enabled(&runtime.handle, true);
    wait_status(&runtime.handle, "Connected to desktop media controls");
    // Connected precedes publisher startup. Wait for its load future to
    // enter with the sole worker slot held before disconnecting the bus.
    pending.recv_timeout(Duration::from_secs(5)).unwrap();
    bus.disconnect();
    wait_status(
        &runtime.handle,
        "MPRIS unavailable: session bus disconnected",
    );
    if reenable {
        std::fs::remove_file(bus_directory.path().join("bus"))
            .or_else(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(error)
                }
            })
            .unwrap();
        bus = TestBus::start_at(Some(&address));
        assert!(!bus.has_player());
    }
    set_enabled(&runtime.handle, false);
    if reenable {
        // Both ACKs commit while retirement still waits for the held slot.
        set_enabled(&runtime.handle, true);
    }
    release.send(()).unwrap();
    async_io::block_on(blocker);
    if reenable {
        wait_status(&runtime.handle, "Connected to desktop media controls");
        assert!(bus.has_player());
        set_enabled(&runtime.handle, false);
    }
    wait_status(&runtime.handle, "Desktop media controls disabled");
    drop(manager);
    wait_status(&runtime.handle, "Desktop media controls disabled");
    runtime.control.request_shutdown().unwrap();
    runtime.join().unwrap();
}

#[test]
fn shutdown_retires_connected_service_without_reporting_bus_loss() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    let bus = TestBus::start();
    // Only this exact test runs in the child, before application startup.
    unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &bus.address) };
    let (directory, mut runtime) = runtime_fixture();
    let manager = MprisController::start(
        runtime.handle.clone(),
        AppHandle::new(&runtime, directory.path()),
        Arc::new(ArtworkManager::new(directory.path())),
        runtime.test_executor(),
        Arc::clone(runtime.test_workers()),
    );
    wait_status(&runtime.handle, "Desktop media controls disabled");
    set_enabled(&runtime.handle, true);
    wait_status(&runtime.handle, "Connected to desktop media controls");
    runtime.control.request_shutdown().unwrap();
    drop(manager);
    runtime.join().unwrap();
    assert!(!bus.has_player());
    wait_status(&runtime.handle, "Connected to desktop media controls");
}

#[test]
fn retirement_deadline_closes_connection_even_with_live_interface_guard() {
    let bus = TestBus::start();
    let (_directory, mut runtime) = runtime_fixture();
    let connection = bus.serve_root(AppHandle::new(&runtime, _directory.path()));
    let retained = connection.clone();
    let root =
        futures::executor::block_on(connection.object_server().interface::<_, Root>(OBJECT_PATH))
            .unwrap();
    // Model a peer whose reply has not finished: the exclusive drain cannot
    // complete, but the deadline must still close all connection clones.
    let active_reply = futures::executor::block_on(root.get());
    let retire = runtime.test_executor().spawn(retire_connection(connection));
    async_io::block_on(retire);
    assert!(retained.is_closed());
    assert!(
        futures::executor::block_on(retained.object_server().interface::<_, Root>(OBJECT_PATH),)
            .is_err()
    );
    drop(active_reply);
    // A retained closed connection cannot prevent reacquiring the name.
    let replacement = bus.serve_root(AppHandle::new(&runtime, _directory.path()));
    futures::executor::block_on(replacement.close()).unwrap();
    runtime.control.request_shutdown().unwrap();
    runtime.join().unwrap();
}

#[test]
fn publisher_panic_reports_before_artwork_retires_and_releases_bus_name() {
    check_failed_publisher_retirement(true, "publisher stopped: publisher task panicked");
}

#[test]
fn publisher_error_retires_even_while_bus_is_connected() {
    check_failed_publisher_retirement(false, "publisher stopped: test send failure");
}

fn check_failed_publisher_retirement(panics: bool, status: &str) {
    let bus = TestBus::start();
    let (directory, mut runtime) = runtime_fixture();
    set_enabled(&runtime.handle, true);
    let connection = bus.serve_root(AppHandle::new(&runtime, directory.path()));
    let retained = connection.clone();
    let (cancel, _cancelled) = oneshot::channel();
    let (failure_notice, publisher_failure) = oneshot::channel();
    let (retiring, retirement_started) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let artwork_cancelled = Arc::new(AtomicBool::new(false));
    let load = ArtworkLoad {
        cancelled: Arc::clone(&artwork_cancelled),
        completion: async move {
            retiring.send(()).unwrap();
            released.await.unwrap()
        }
        .boxed(),
    };
    let publisher = runtime.test_executor().spawn(async move {
        let publication = async {
            if panics {
                panic!("publisher panic regression");
            }
            let (_cancel, mut cancelled) = oneshot::channel();
            publish_until_cancelled(&mut cancelled, async {
                Err(zbus::Error::Failure("test send failure".into()))
            })
            .await?;
            Ok(())
        };
        let result = AssertUnwindSafe(publication).catch_unwind().await;
        finish_publication(result, failure_notice, Some(load)).await;
    });
    let mut service = Mpris {
        connection,
        cancel,
        publisher,
        publisher_failure: publisher_failure.fuse(),
    };
    let failure = async_io::block_on(rivu_protocol::transport::timeout(
        Duration::from_secs(5),
        service.failure(),
    ))
    .unwrap();
    // The controller reports the failure before waiting for physical retirement.
    async_io::block_on(rivu_protocol::transport::timeout(
        Duration::from_secs(5),
        retirement_started,
    ))
    .unwrap()
    .unwrap();
    assert!(artwork_cancelled.load(Ordering::Acquire));
    let intent = Some((true, runtime.handle.mpris_service_state().enable_generation));
    let mut retirement = Box::pin(service.retire_failed(&runtime.handle, failure, intent));
    assert!(retirement.as_mut().now_or_never().is_none());
    wait_status(&runtime.handle, status);
    assert!(!retained.is_closed());
    release
        .send(Err(zbus::Error::Failure("test completion".into())))
        .unwrap();
    async_io::block_on(retirement);
    assert!(retained.is_closed());
    let replacement = bus.serve_root(AppHandle::new(&runtime, directory.path()));
    async_io::block_on(replacement.close()).unwrap();
    runtime.control.request_shutdown().unwrap();
    runtime.join().unwrap();
}

#[test]
fn accepted_quit_reply_survives_service_retirement() {
    let bus = TestBus::start();
    let (_directory, mut runtime) = runtime_fixture();
    let connection = bus.serve_root(AppHandle::new(&runtime, _directory.path()));
    let changes = runtime
        .handle
        .subscribe_revisions(RevisionInterest::Sections(
            rivu_protocol::response::StateSections::ALL,
        ));
    let client = bus.connect();
    let quit = runtime.test_executor().spawn(async move {
        client
            .call_method(
                Some(BUS_NAME),
                OBJECT_PATH,
                Some("org.mpris.MediaPlayer2"),
                "Quit",
                &(),
            )
            .await
    });
    async_io::block_on(rivu_protocol::transport::timeout(
        Duration::from_secs(5),
        async {
            while !runtime.handle.is_shutting_down() {
                changes.recv().await.unwrap();
            }
        },
    ))
    .unwrap();
    async_io::block_on(retire_connection(connection));
    async_io::block_on(quit).unwrap();
    runtime.join().unwrap();
}

fn track(id: i64) -> Track {
    Track {
        channels: 0,
        sample_rate: 0,
        ..rivu_protocol::test_support::track(id, format!("/music/{id}.flac"))
    }
}

#[test]
fn reselected_artwork_reloads_after_eviction_with_clear_or_another_load_in_flight() {
    use futures::StreamExt;

    async fn next_change(
        signals: &mut (impl futures::Stream<Item = zbus::Message> + Unpin),
    ) -> (String, Metadata, Vec<String>) {
        let signal = rivu_protocol::transport::timeout(Duration::from_secs(5), signals.next())
            .await
            .expect("consumer receives property changes without polling")
            .expect("properties signal stream");
        signal.body().deserialize().unwrap()
    }

    async fn next_property(
        signals: &mut (impl futures::Stream<Item = zbus::Message> + Unpin),
        property: &str,
    ) -> OwnedVariant {
        rivu_protocol::transport::timeout(Duration::from_secs(5), async {
            loop {
                let signal = signals.next().await.expect("properties signal stream");
                let (interface, mut changed, _): (String, Metadata, Vec<String>) =
                    signal.body().deserialize().unwrap();
                if interface == PLAYER_INTERFACE
                    && let Some(value) = changed.remove(property)
                {
                    return value;
                }
            }
        })
        .await
        .expect("consumer receives property changes without polling")
    }

    async fn next_metadata(
        signals: &mut (impl futures::Stream<Item = zbus::Message> + Unpin),
    ) -> Metadata {
        Metadata::try_from(next_property(signals, "Metadata").await).unwrap()
    }

    let bus = TestBus::start();
    let (directory, mut runtime) = runtime_fixture();
    let path = directory.path().join("selected.wav");
    rivu_audio::test_support::write_i16_wav(&path, 1, 8_000, [0]).unwrap();
    let other_path = directory.path().join("other.wav");
    std::fs::copy(&path, &other_path).unwrap();
    // A real PNG cover must remain distinct from the trusted SVG fallback.
    let cover = rivu_metadata::artwork::test_support::PNG_IMAGE;
    std::fs::write(directory.path().join("cover.png"), cover).unwrap();
    queue_and_wait(&runtime.handle, vec![path, other_path]);
    // Navigation while stopped selects metadata without opening audio output.
    assert!(async_io::block_on(runtime.handle.request_ack(Command::Next)).is_success());
    let selected = runtime.handle.mpris_snapshot();
    assert_eq!(selected.playback.status, PlaybackStatus::Stopped);
    let selected_track = selected.current_track().unwrap();
    assert!(async_io::block_on(runtime.handle.request_ack(Command::Next)).is_success());
    let other = runtime
        .handle
        .mpris_snapshot()
        .current_track()
        .unwrap()
        .clone();
    assert_ne!(other.id, selected_track.id);
    assert!(async_io::block_on(runtime.handle.request_ack(Command::Previous)).is_success());
    let artwork = Arc::new(
        ArtworkManager::new(directory.path())
            .with_default_image(rivu_presentation::DEFAULT_ARTWORK_SVG),
    );
    let app = AppHandle::new(&runtime, directory.path());
    let connection = bus.serve_root(app.clone());
    let client = bus.connect();
    async_io::block_on(async {
        connection
            .object_server()
            .at(
                OBJECT_PATH,
                Player {
                    handle: runtime.handle.clone(),
                    artwork: Arc::clone(&artwork),
                    artwork_result: parking_lot::Mutex::new(None),
                },
            )
            .await
            .unwrap();
        let proxy = zbus::Proxy::new(
            &client,
            BUS_NAME,
            OBJECT_PATH,
            "org.freedesktop.DBus.Properties",
        )
        .await
        .unwrap();
        let mut signals = proxy.receive_signal("PropertiesChanged").await.unwrap();
        let can_raise = app.can_raise();
        let publisher = Mpris::start(
            connection,
            runtime.handle.clone(),
            app,
            Arc::clone(&artwork),
            runtime.test_executor(),
            Arc::clone(runtime.test_workers()),
        );
        let (interface, mut changed, invalidated) = next_change(&mut signals).await;
        assert_eq!(interface, PLAYER_INTERFACE);
        assert!(invalidated.is_empty());
        let mut properties: Vec<_> = changed.keys().map(String::as_str).collect();
        properties.sort_unstable();
        assert_eq!(
            properties,
            [
                "CanGoNext",
                "CanGoPrevious",
                "CanPause",
                "CanPlay",
                "CanSeek",
                "LoopStatus",
                "Metadata",
                "PlaybackStatus",
                "Rate",
                "Shuffle",
                "Volume",
            ]
        );
        assert!(bool::try_from(changed.remove("CanPause").unwrap()).unwrap());
        let can_play: OwnedVariant = proxy
            .call("Get", &(PLAYER_INTERFACE, "CanPlay"))
            .await
            .unwrap();
        assert!(bool::try_from(can_play).unwrap());
        assert!(bool::try_from(changed.remove("CanPlay").unwrap()).unwrap());
        let (interface, mut changed, invalidated) = next_change(&mut signals).await;
        assert_eq!(interface, "org.mpris.MediaPlayer2");
        assert!(invalidated.is_empty());
        assert_eq!(changed.len(), 1);
        assert_eq!(
            bool::try_from(changed.remove("CanRaise").unwrap()).unwrap(),
            can_raise
        );
        let first = next_metadata(&mut signals).await;
        let original_uri = <&str>::try_from(&first["mpris:artUrl"]).unwrap().to_owned();
        assert_eq!(
            original_uri,
            artwork
                .cached(crate::artwork_source(selected_track))
                .unwrap()
                .uri()
        );
        assert_ne!(original_uri, artwork.export_default().unwrap().uri());

        assert!(
            runtime
                .handle
                .request_ack(Command::Volume { value: 0.5 })
                .await
                .is_success()
        );
        let (interface, mut changed, invalidated) = next_change(&mut signals).await;
        assert_eq!(interface, PLAYER_INTERFACE);
        assert!(invalidated.is_empty());
        assert_eq!(changed.len(), 1);
        assert_eq!(
            f64::try_from(changed.remove("Volume").unwrap()).unwrap(),
            0.5
        );

        for (round, clear) in [false, true].into_iter().enumerate() {
            let blocked = if clear {
                assert!(
                    runtime
                        .handle
                        .request_ack(Command::ClearQueue)
                        .await
                        .is_success()
                );
                assert_eq!(next_metadata(&mut signals).await, metadata_map(None));
                assert!(runtime.handle.mpris_snapshot().current_track().is_none());
                None
            } else {
                let blocked = rivu_metadata::artwork::test_support::block_probe(
                    Arc::clone(&artwork),
                    crate::artwork_source(&other),
                );
                assert!(runtime.handle.request_ack(Command::Next).await.is_success());
                let changed = next_metadata(&mut signals).await;
                assert_eq!(
                    changed["mpris:trackid"],
                    metadata_map(
                        TrackMetadata::from_snapshot(&runtime.handle.mpris_snapshot(), &artwork)
                            .as_ref()
                    )["mpris:trackid"]
                );
                // A later transport revision proves the publisher has entered
                // the next iteration with B's physical load occupying its slot.
                assert!(
                    runtime
                        .handle
                        .request_ack(Command::Volume { value: 0.25 })
                        .await
                        .is_success()
                );
                assert_eq!(
                    f64::try_from(next_property(&mut signals, "Volume").await).unwrap(),
                    0.25
                );
                assert!(
                    runtime
                        .handle
                        .request_ack(Command::Speed { value: 1.25 })
                        .await
                        .is_success()
                );
                assert_eq!(
                    f64::try_from(next_property(&mut signals, "Rate").await).unwrap(),
                    1.25
                );
                Some(blocked)
            };
            // The consumer has observed selection replacement and released A.
            for id in 1..=65 {
                let mut pressure = track(-((round * 100 + id) as i64));
                pressure.path = directory.path().join("pressure").join(format!("{id}.wav"));
                assert!(artwork.load(crate::artwork_source(&pressure)).is_none());
            }
            assert!(
                artwork
                    .cached_result(crate::artwork_source(selected_track))
                    .is_none()
            );

            if clear {
                assert!(
                    runtime
                        .handle
                        .request_ack(Command::Enqueue {
                            track_ids: vec![selected_track.id],
                        })
                        .await
                        .is_success()
                );
                assert!(runtime.handle.request_ack(Command::Next).await.is_success());
            } else {
                assert!(
                    runtime
                        .handle
                        .request_ack(Command::Previous)
                        .await
                        .is_success()
                );
                let waiting = next_metadata(&mut signals).await;
                assert_eq!(
                    <&str>::try_from(&waiting["mpris:artUrl"]).unwrap(),
                    artwork.cached_default().unwrap().uri()
                );
                assert!(
                    artwork
                        .cached_result(crate::artwork_source(selected_track))
                        .is_none()
                );
            }
            let reselected = runtime.handle.mpris_snapshot();
            assert!(
                ArtworkIdentity::new(crate::artwork_source(selected_track))
                    .matches(crate::artwork_source(reselected.current_track().unwrap()))
            );
            assert_eq!(reselected.playback.status, PlaybackStatus::Stopped);
            if let Some((release, worker)) = blocked {
                drop(release);
                worker.join().unwrap();
            }
            // Require A's real cover notification after B physically retires,
            // not just populated fallback metadata or an already-warm lookup.
            loop {
                let metadata = next_metadata(&mut signals).await;
                if metadata
                    .get("mpris:artUrl")
                    .and_then(|value| <&str>::try_from(value).ok())
                    == Some(original_uri.as_str())
                {
                    assert_eq!(
                        metadata["mpris:trackid"],
                        metadata_map(TrackMetadata::from_snapshot(&reselected, &artwork).as_ref())
                            ["mpris:trackid"]
                    );
                    break;
                }
            }
            assert!(
                artwork
                    .cached_result(crate::artwork_source(selected_track))
                    .is_some()
            );
        }
        publisher.retire().await;
        client.close().await.unwrap();
    });
    runtime.control.request_shutdown().unwrap();
    runtime.join().unwrap();
}

#[test]
fn artwork_completion_checks_current_identity_and_preserves_a_completed_miss() {
    let bus = TestBus::start();
    let (directory, mut runtime) = runtime_fixture();
    let paths: Vec<_> = (1..=2)
        .map(|id| directory.path().join(format!("{id}.wav")))
        .collect();
    for path in &paths {
        rivu_audio::test_support::write_i16_wav(path, 1, 8_000, [0]).unwrap();
    }
    queue_and_wait(&runtime.handle, paths);
    assert!(async_io::block_on(runtime.handle.request_ack(Command::Next)).is_success());
    let old = runtime.handle.mpris_snapshot();
    let identity = ArtworkIdentity::new(crate::artwork_source(old.current_track().unwrap()));
    assert!(async_io::block_on(runtime.handle.request_ack(Command::Next)).is_success());
    let current = runtime.handle.mpris_snapshot();
    assert_ne!(old.queue.current_id, current.queue.current_id);
    let artwork = ArtworkManager::new(directory.path())
        .with_default_image(rivu_presentation::DEFAULT_ARTWORK_SVG);
    let mut metadata = TrackMetadata::from_snapshot(&current, &artwork);
    let mut loaded = None;
    let connection = bus.connect();
    let image = artwork.export_default();
    async_io::block_on(publish_artwork(
        &connection,
        &runtime.handle,
        (identity, image),
        &mut metadata,
        &mut loaded,
    ))
    .unwrap();
    assert!(loaded.is_none());
    assert_eq!(
        metadata.as_ref().unwrap().queue_id,
        current.queue.current_id.unwrap()
    );
    assert!(metadata.as_ref().unwrap().art_url.is_none());

    metadata = TrackMetadata::from_snapshot(&current, &artwork);
    assert!(metadata.as_ref().unwrap().art_url.is_some());
    let identity = ArtworkIdentity::new(crate::artwork_source(current.current_track().unwrap()));
    async_io::block_on(publish_artwork(
        &connection,
        &runtime.handle,
        (identity, None),
        &mut metadata,
        &mut loaded,
    ))
    .unwrap();
    assert!(loaded.is_some());
    assert!(metadata.unwrap().art_url.is_none());
    async_io::block_on(connection.close()).unwrap();
    runtime.control.request_shutdown().unwrap();
    runtime.join().unwrap();
}

#[test]
fn metadata_getter_leaves_cold_and_replaced_fingerprints_unprobed() {
    let directory = tempfile::tempdir().unwrap();
    let artwork = ArtworkManager::new(directory.path())
        .with_default_image(rivu_presentation::DEFAULT_ARTWORK_SVG);
    let mut current = track(7);
    current.path = directory.path().join("missing.flac");
    current.fingerprint = Some("original".into());
    let mut state = MprisSnapshot {
        queue: QueueState {
            total: 1,
            current_id: Some(1),
            current_position: Some(0),
            revision: 0,
            structure_revision: 0,
            filter_revision: 0,
        },
        current_track: Some(Arc::new(current)),
        playback: PlaybackState::default(),
        shutting_down: false,
    };
    let current = state.current_track().unwrap();
    assert_eq!(
        TrackMetadata::from_snapshot(&state, &artwork)
            .unwrap()
            .art_url,
        artwork.cached(crate::artwork_source(current))
    );
    assert!(
        artwork
            .cached_result(crate::artwork_source(current))
            .is_none()
    );
    assert!(!directory.path().join("artwork").exists());
    assert!(
        !metadata_map(TrackMetadata::from_snapshot(&state, &artwork).as_ref())
            .contains_key("mpris:artUrl")
    );
    let default = artwork.export_default().unwrap();
    assert_eq!(default.path().extension().unwrap(), "svg");
    assert_eq!(
        std::fs::read(default.path()).unwrap(),
        rivu_presentation::DEFAULT_ARTWORK_SVG
    );
    assert_eq!(
        TrackMetadata::from_snapshot(&state, &artwork)
            .unwrap()
            .art_url,
        Some(default)
    );
    artwork.load(crate::artwork_source(current));
    assert!(
        artwork
            .cached_result(crate::artwork_source(current))
            .is_some()
    );
    let mut replacement = current.clone();
    replacement.fingerprint = Some("replacement".into());
    state.current_track = Some(Arc::new(replacement));
    assert!(TrackMetadata::from_snapshot(&state, &artwork).is_some());
    assert!(
        artwork
            .cached_result(crate::artwork_source(state.current_track().unwrap()))
            .is_none()
    );
}

#[test]
fn failed_default_export_omits_art_url_without_retrying_from_metadata() {
    let directory = tempfile::tempdir().unwrap();
    let blocked = directory.path().join("blocked");
    std::fs::write(&blocked, b"not a directory").unwrap();
    let artwork =
        ArtworkManager::new(&blocked).with_default_image(rivu_presentation::DEFAULT_ARTWORK_SVG);
    assert!(artwork.export_default().is_none());
    std::fs::remove_file(&blocked).unwrap();
    std::fs::create_dir(&blocked).unwrap();
    let state = MprisSnapshot {
        queue: QueueState {
            total: 1,
            current_id: Some(1),
            current_position: Some(0),
            revision: 0,
            structure_revision: 0,
            filter_revision: 0,
        },
        current_track: Some(Arc::new(track(1))),
        playback: PlaybackState::default(),
        shutting_down: false,
    };
    assert!(
        !metadata_map(TrackMetadata::from_snapshot(&state, &artwork).as_ref())
            .contains_key("mpris:artUrl")
    );
    assert!(!blocked.join("artwork").exists());
    assert!(artwork.cached_default().is_none());
}

#[test]
fn metadata_notification_follows_track_changes_without_queue_revision_changes() {
    let directory = tempfile::tempdir().unwrap();
    let artwork = ArtworkManager::new(directory.path())
        .with_default_image(rivu_presentation::DEFAULT_ARTWORK_SVG);
    let previous = MprisSnapshot {
        queue: QueueState {
            total: 1,
            current_id: Some(1),
            current_position: Some(0),
            revision: 2,
            structure_revision: 0,
            filter_revision: 0,
        },
        current_track: Some(Arc::new(track(7))),
        playback: PlaybackState::default(),
        shutting_down: false,
    };
    let mut metadata = TrackMetadata::from_snapshot(&previous, &artwork);
    let mut current = previous.clone();
    current.playback.position = 5.0;
    assert!(!refresh_metadata(
        &previous,
        &current,
        &mut metadata,
        &artwork
    ));

    Arc::make_mut(current.current_track.as_mut().unwrap()).duration = Some(2.25);
    assert!(refresh_metadata(
        &previous,
        &current,
        &mut metadata,
        &artwork
    ));
    assert_eq!(metadata.as_ref().unwrap().length, Some(2_250_000));
    let previous = current.clone();

    Arc::make_mut(current.current_track.as_mut().unwrap()).path =
        PathBuf::from("/music/moved/7.flac");
    assert!(refresh_metadata(
        &previous,
        &current,
        &mut metadata,
        &artwork
    ));
    let notification = metadata_map(metadata.as_ref());
    assert_eq!(
        <&str>::try_from(&notification["xesam:url"]).unwrap(),
        "file:///music/moved/7.flac"
    );

    // Replacing a snapshot without changing its public metadata is quiet.
    let mut unchanged = current.clone();
    Arc::make_mut(unchanged.current_track.as_mut().unwrap()).favorite = true;
    assert!(!refresh_metadata(
        &current,
        &unchanged,
        &mut metadata,
        &artwork
    ));

    let mut reordered = current.clone();
    reordered.queue.revision += 1;
    reordered.queue.total = 2;
    reordered.queue.current_position = Some(1);
    assert!(!refresh_metadata(
        &current,
        &reordered,
        &mut metadata,
        &artwork
    ));

    let mut unavailable = reordered.clone();
    unavailable.queue.current_position = None;
    assert!(refresh_metadata(
        &reordered,
        &unavailable,
        &mut metadata,
        &artwork
    ));
    assert!(metadata.is_none());
    assert!(refresh_metadata(
        &unavailable,
        &reordered,
        &mut metadata,
        &artwork
    ));
    assert_eq!(
        <&str>::try_from(&metadata_map(metadata.as_ref())["xesam:url"]).unwrap(),
        "file:///music/moved/7.flac"
    );
}

#[test]
fn previous_availability_depends_on_predecessor_not_playback_status() {
    let mut state = MprisSnapshot {
        queue: QueueState {
            total: 2,
            current_id: Some(1),
            current_position: Some(0),
            ..QueueState::default()
        },
        current_track: Some(Arc::new(track(7))),
        playback: PlaybackState::default(),
        shutting_down: false,
    };
    for status in [
        PlaybackStatus::Stopped,
        PlaybackStatus::Paused,
        PlaybackStatus::Playing,
    ] {
        state.playback.status = status;
        state.playback.position = 4.0;
        state.queue.current_position = Some(0);
        assert!(!can_go_previous(&state));
        state.queue.current_position = Some(1);
        assert!(can_go_previous(&state));
    }
    state.queue.current_position = Some(0);
    state.playback.shuffle = true;
    assert!(can_go_previous(&state));
    state.queue.total = 0;
    assert!(!can_go_previous(&state));
}

#[test]
fn can_pause_requires_a_valid_current_track() {
    let mut state = MprisSnapshot {
        queue: QueueState {
            total: 1,
            ..QueueState::default()
        },
        current_track: None,
        playback: PlaybackState::default(),
        shutting_down: false,
    };
    assert!(!can_pause(&state));

    state.queue.current_id = Some(1);
    assert!(!can_pause(&state));

    state.queue.current_position = Some(0);
    state.current_track = Some(Arc::new(track(7)));
    assert!(can_pause(&state));

    state.queue.current_id = Some(2);
    state.queue.current_position = None;
    assert!(!can_pause(&state));
}
#[test]
fn seek_boundaries_use_microseconds() {
    assert_eq!(microseconds(1.25), 1_250_000);
    assert_eq!(microseconds(f64::INFINITY), i64::MAX);
}

#[test]
fn metadata_has_dbus_types_and_queue_occurrence_identity() {
    let directory = tempfile::tempdir().unwrap();
    let artwork = ArtworkManager::new(directory.path())
        .with_default_image(rivu_presentation::DEFAULT_ARTWORK_SVG);
    let art = artwork.export_default().unwrap();
    let track = TrackMetadata {
        queue_id: 42,
        title: "Title".into(),
        artist: "Artist".into(),
        album: "Album".into(),
        url: "file:///music/a%20b.flac".into(),
        length: Some(1_250_000),
        art_url: Some(art),
    };
    let metadata = metadata_map(Some(&track));
    assert_eq!(metadata["mpris:trackid"].value_signature().to_string(), "o");
    assert_eq!(metadata["mpris:length"].value_signature().to_string(), "x");
    assert_eq!(metadata["xesam:artist"].value_signature().to_string(), "as");
    assert_eq!(metadata["mpris:artUrl"].value_signature().to_string(), "s");
    assert_eq!(i64::try_from(&metadata["mpris:length"]).unwrap(), 1_250_000);
    assert_ne!(track_path(42), track_path(43));
    let empty = metadata_map(None);
    assert!(!empty.contains_key("mpris:artUrl"));
    assert_eq!(
        <&ObjectPath<'_>>::try_from(&empty["mpris:trackid"])
            .unwrap()
            .as_str(),
        NO_TRACK
    );
}
