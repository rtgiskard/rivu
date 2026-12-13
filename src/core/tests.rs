use super::*;
use crate::library::ScanRecord;
use crossbeam_channel::{Receiver, bounded};
use rivu_protocol::query_tracking::QueryEpoch;
use rivu_protocol::response::AckStatus;
use std::sync::atomic::Ordering;

mod admission;
mod catalog;
mod collection_authority;
mod display;
mod lifecycle;
mod long_operations;
mod navigation;
mod other_tracks;
mod playback;
mod processing;
mod query;
mod queue_playlists;
mod relocation;
mod settings;
#[path = "tests/source_tags.rs"]
mod source_tag_operations;
mod task_wait;
mod tracks;

// Bound synchronous test waits while exercising production task ports.
trait TaskReceiverExt<T> {
    fn recv_timeout(&mut self, timeout: Duration) -> Result<T>;
}

impl<T> TaskReceiverExt<T> for async_channel::Receiver<T> {
    fn recv_timeout(&mut self, timeout: Duration) -> Result<T> {
        futures::executor::block_on(async {
            rivu_protocol::transport::timeout(timeout, self.recv())
                .await
                .context("Timed out waiting for task event")?
                .context("Task event channel disconnected")
        })
    }
}

// Like Core::run, poll the event source before entering the synchronous owner.
fn drive_until(
    core: &mut Core,
    mut requests: mpsc::Receiver<Request>,
    done: impl Fn(&dispatch::BusinessEvent) -> bool,
) {
    let (control, mut shutdown) = CoreLifecycle::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline
            .checked_duration_since(std::time::Instant::now())
            .expect("owner did not dispatch the expected event");
        let event = futures::executor::block_on(rivu_protocol::transport::timeout(
            remaining,
            core.next_event(&mut requests, &mut shutdown, &control),
        ))
        .expect("owner did not dispatch the expected event")
        .expect("owner event source closed");
        let last = done(&event);
        assert!(
            core.business_event(event),
            "owner stopped before the expected event"
        );
        if last {
            return;
        }
    }
}

// Seed four 10-second catalog rows whose files initially don't exist, plus five
// queue occurrences (track 2 twice). The idle real audio worker handles
// stop/snapshot; tests that need decodable media write the files themselves.
pub(super) fn fixture() -> (tempfile::TempDir, Core) {
    fixture_with_database(Some(10.0))
}

pub(super) fn catalog_database(duration: Option<f64>) -> (tempfile::TempDir, Store) {
    let directory = tempfile::tempdir().unwrap();
    let database_path = directory.path().join("library.db");
    let store = Store::open(&database_path).unwrap();
    store
        .apply_scan(&ScanResult {
            roots: vec![directory.path().to_path_buf()],
            min_duration_secs: 0,
            skipped_directories: Vec::new(),
            skipped_directories_truncated: false,
            scan_incomplete: false,
            uncertainties: Vec::new(),
            records: (1..=4)
                .map(|id| {
                    Arc::new(ScanRecord {
                        path: directory.path().join(format!("{id}.wav")),
                        size: 1,
                        modified_ns: 1,
                        fingerprint: None,
                        probe_provenance: Default::default(),
                        media: MediaInfo {
                            title: format!("Track {id}"),
                            artist: String::new(),
                            album: String::new(),
                            duration,
                            codec: "pcm".into(),
                            channels: 2,
                            sample_rate: 48000,
                            bitrate_bps: None,
                            bitrate_exact: false,
                            track_number: None,
                            disc_number: None,
                            bits_per_sample: None,
                            release_date: None,
                            replaygain_track_gain: None,
                        },
                    })
                })
                .collect(),
            errors: Vec::new(),
            ..Default::default()
        })
        .unwrap();
    (directory, store)
}

pub(super) fn fixture_with_database(duration: Option<f64>) -> (tempfile::TempDir, Core) {
    let (directory, store) = catalog_database(duration);
    let mut state = CoreState::default();
    state.library.track_total = store.track_count().unwrap();
    state.configuration.config_path = directory.path().join("config.toml");
    let (scan_tx, scan_rx) = async_channel::bounded(3);
    let (relocation_tx, relocation_rx) = async_channel::bounded(1);
    let tasks = TaskRuntime::start().unwrap();
    let preferences = super::settings::Preferences::new(
        Config {
            library_roots: vec![directory.path().to_path_buf()],
            ..Config::default()
        }
        .into_validated()
        .unwrap(),
        false,
    );
    preferences.project(&mut state);
    let mut core = Core {
        store,
        read_queries: None,
        initial_devices: None,
        awaiting_ffmpeg: false,
        encoder_probe: None,
        engine: AudioEngine::new(1).unwrap(),
        logging: None,
        executor: tasks.handle.clone(),
        workers: tasks.workers.clone(),
        revision_updates: Arc::new(RwLock::new(Vec::new())),
        mpris_status: Arc::new(MprisStatusInbox::default()),
        shared: Arc::new(RwLock::new(state.clone())),
        state,
        publication_observer: None,
        task_waiters: Arc::new(Mutex::new(TaskWaiters::default())),
        task_completions_pending: false,
        transport: super::playback::PlaybackOwner::new(1),
        projections: super::projections::ProjectionRecovery::default(),
        output_settings_request: 0,
        next_playlist_token: 0,
        database_unavailable: false,
        active_export: None,
        active_external_admission: None,
        active_optimization: None,
        active_source_tags: None,
        pending_written_source: None,
        processing: rivu_processing::Service::new(),
        pending_processing_audition: None,
        pending_processing_resume: None,
        neural_activations: super::processing::NeuralActivations::default(),
        scan_tx,
        scan_rx,
        active_scan: None,
        scan_results: VecDeque::new(),
        next_scan_id: 1,
        relocation_tx,
        relocation_rx,
        active_relocation: None,
        relocation_results: VecDeque::new(),
        next_relocation_id: 1,
        preferences,
        _test_tasks: Some(tasks),
    };
    for playlist_id in core.store.playlist_ids().unwrap() {
        core.advance_playlist_entry_revision(playlist_id);
    }
    core.enqueue(&[1, 2, 2, 3, 4]).unwrap();
    (directory, core)
}

fn pending_fixture(queue_id: u64) -> (tempfile::TempDir, Core) {
    let (directory, mut core) = fixture();
    pending(&mut core, queue_id);
    (directory, core)
}

fn playing_fixture(queue_id: u64) -> (tempfile::TempDir, Core) {
    let (directory, mut core) = fixture();
    playing(&mut core, queue_id);
    (directory, core)
}

fn recording_fixture() -> (tempfile::TempDir, Core, Receiver<AudioCommand>) {
    let (directory, mut core) = fixture();
    let commands = recording_audio(&mut core);
    (directory, core, commands)
}

#[track_caller]
fn assert_unregistered(core: &Core, path: &Path) {
    assert!(
        core.store
            .track_id_for_identity(crate::store::TrackIdentity::File(path))
            .unwrap()
            .is_none(),
        "unexpected catalog entry for {}",
        path.display()
    );
}

fn open_library(directory: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(directory.join("library.db")).unwrap()
}

pub(super) fn edit_title(track_id: i64, title: &str) -> Command {
    Command::EditTrack {
        track_id,
        title: Some(title.into()),
        artist: None,
        album: None,
        decoder_hint: None,
        release_date: None,
    }
}

pub(super) fn edit_album(track_id: i64, album: &str) -> Command {
    Command::EditTrack {
        track_id,
        title: None,
        artist: None,
        album: Some(album.into()),
        decoder_hint: None,
        release_date: None,
    }
}

fn edit_decoder(track_id: i64, hint: DecoderHint) -> Command {
    Command::EditTrack {
        track_id,
        title: None,
        artist: None,
        album: None,
        decoder_hint: Some(hint),
        release_date: None,
    }
}

fn settings_patch(baseline: &Config, draft: &Config) -> ConfigMutation {
    ConfigMutation::Settings(Box::new(ConfigPatch::between(baseline, draft)))
}

fn settings_command(core: &Core, draft: &Config) -> Command {
    Command::MutateConfig {
        change: settings_patch(&core.preferences.checkpoint(), draft),
    }
}

fn scan_path(path: impl Into<PathBuf>) -> Command {
    Command::Scan {
        paths: vec![path.into()],
        force: false,
    }
}

fn edit_preferences(core: &mut Core, edit: impl FnOnce(&mut Config)) {
    let mut config = core.preferences.checkpoint();
    edit(&mut config);
    core.preferences.accept(config.into_validated().unwrap());
    core.preferences.project(&mut core.state);
}

// Capture the commands Core really sends without opening a platform device.
// The existing idle worker remains alive for its event/analysis ownership.
fn recording_audio(core: &mut Core) -> Receiver<AudioCommand> {
    let (commands, receive) = async_channel::bounded(64);
    let (record, recorded) = crossbeam_channel::unbounded();
    let idle_commands = core.engine.replace_commands(commands);
    thread::spawn(move || {
        let mut final_snapshot = audio::AudioSnapshot::default();
        while let Ok(command) = receive.recv_blocking() {
            let command = command.command;
            match &command {
                AudioCommand::Load {
                    generation,
                    start_seconds,
                    ..
                } => {
                    final_snapshot = audio::AudioSnapshot {
                        generation: *generation,
                        position_seconds: *start_seconds,
                        listened_seconds: 0.0,
                    };
                }
                AudioCommand::Audition {
                    generation,
                    start_seconds,
                    listened_seconds,
                    ..
                }
                | AudioCommand::GraphAudition {
                    generation,
                    start_seconds,
                    listened_seconds,
                    ..
                } => {
                    final_snapshot = audio::AudioSnapshot {
                        generation: *generation,
                        position_seconds: *start_seconds,
                        listened_seconds: *listened_seconds,
                    };
                }
                AudioCommand::Seek { seconds, .. } => final_snapshot.position_seconds = *seconds,
                _ => {}
            }
            match command {
                AudioCommand::StopAndSnapshot(reply) => {
                    let (recorded_reply, _) = oneshot::channel();
                    let _ = record.send(AudioCommand::StopAndSnapshot(recorded_reply));
                    let _ = reply.send(final_snapshot);
                }
                command => {
                    let _ = record.send(command);
                }
            }
        }
        drop(idle_commands);
    });
    recorded
}

fn recording_audio_with_port(core: &mut Core) -> (Receiver<AudioCommand>, AudioPort) {
    (recording_audio(core), audio_port(core))
}

type AudioPort = async_channel::Sender<audio::QueuedAudioCommand>;

pub(super) fn record_for_known_file(core: &Core, path: PathBuf) -> ScanRecord {
    let known = core.store.known_source(&path).unwrap().unwrap();
    ScanRecord {
        path,
        size: known.size,
        modified_ns: known.modified_ns,
        fingerprint: known.fingerprint,
        probe_provenance: known.probe_provenance,
        media: known.media.unwrap(),
    }
}

fn prefilled_audio(
    core: &mut Core,
    capacity: usize,
    occupied: usize,
) -> (
    async_channel::Receiver<audio::QueuedAudioCommand>,
    AudioPort,
) {
    let (commands, receive) = async_channel::bounded(capacity);
    for _ in 0..occupied {
        commands
            .try_send(audio::QueuedAudioCommand::test_unfenced(
                AudioCommand::Volume(0.5),
            ))
            .unwrap();
    }
    (receive, core.engine.replace_commands(commands))
}

// Another sender into the engine's current command port. Tests keep it to
// mark the recorder FIFO after Core moved onto its owner thread.
fn audio_port(core: &mut Core) -> AudioPort {
    let (placeholder, _) = async_channel::bounded(1);
    let port = core.engine.replace_commands(placeholder);
    core.engine.replace_commands(port.clone());
    port
}

// The recorder forwards on another thread, so neither an ACK nor a return from
// Core proves every earlier command was recorded. Its snapshot reply follows
// recording every earlier FIFO command; the marker itself is not returned.
fn recorded_audio(port: &AudioPort, commands: &Receiver<AudioCommand>) -> Vec<AudioCommand> {
    let (marker, recorded_through_marker) = oneshot::channel();
    port.try_send(audio::QueuedAudioCommand::test_unfenced(
        AudioCommand::StopAndSnapshot(marker),
    ))
    .unwrap();
    futures::executor::block_on(async {
        rivu_protocol::transport::timeout(Duration::from_secs(5), recorded_through_marker)
            .await
            .expect("audio recorder did not reach the marker")
            .unwrap()
    });
    let mut recorded: Vec<_> = commands.try_iter().collect();
    assert!(matches!(
        recorded.pop(),
        Some(AudioCommand::StopAndSnapshot(_))
    ));
    recorded
}

fn dispatch_command(core: &mut Core, command: Command) -> oneshot::Receiver<CoreResponse> {
    let (reply, response) = oneshot::channel();
    core.dispatch_request(Request {
        operation: Operation::Command(command),
        reply: Some(reply),
    });
    response
}

fn operation_ack(core: &mut Core, operation: Operation) -> CommandReceipt {
    let (reply, response) = oneshot::channel();
    assert!(
        core.business_event(dispatch::BusinessEvent::Request(Request {
            operation,
            reply: Some(reply),
        }))
    );
    let CoreResponse::Ack(ack) = futures::executor::block_on(response).unwrap() else {
        panic!("expected operation acknowledgment");
    };
    ack
}

fn request_handle(core: &Core, capacity: usize) -> (CoreHandle, mpsc::Receiver<Request>) {
    let (sender, requests) = mpsc::bounded(capacity);
    (
        CoreHandle {
            state: core.shared.clone(),
            pcm: core.engine.pcm.clone(),
            sender,
            revision_updates: core.revision_updates.clone(),
            task_waiters: core.task_waiters.clone(),
            mpris_status: core.mpris_status.clone(),
        },
        requests,
    )
}

fn navigation_runtime(
    mut core: Core,
) -> (
    CoreHandle,
    CoreLifecycle,
    JoinHandle<Core>,
    Arc<Mutex<Vec<MprisSnapshot>>>,
) {
    core.publish();
    let (handle, requests) = request_handle(&core, 64);
    let publications = Arc::new(Mutex::new(Vec::new()));
    let observed = publications.clone();
    let state = core.shared.clone();
    core.publication_observer = Some(Arc::new(move || {
        observed
            .lock()
            .push(MprisSnapshot::from_core(&state.read()));
    }));
    let (control, shutdown) = CoreLifecycle::new();
    let worker_control = control.clone();
    let worker = thread::spawn(move || run_test_driver(core, requests, shutdown, &worker_control));
    (handle, control, worker, publications)
}

fn run_test_driver(
    mut core: Core,
    requests: mpsc::Receiver<Request>,
    shutdown: mpsc::Receiver<()>,
    control: &CoreLifecycle,
) -> Core {
    core.run(requests, shutdown, control);
    core
}

fn run_until_disconnected(core: Core, requests: mpsc::Receiver<Request>) -> Core {
    let (control, shutdown) = CoreLifecycle::new();
    run_test_driver(core, requests, shutdown, &control)
}

fn pcm_fixture() -> (
    CoreHandle,
    Arc<audio::capture::PcmControl>,
    mpsc::Receiver<Request>,
) {
    let pcm = Arc::new(audio::capture::PcmControl::new().unwrap());
    let (sender, receiver) = async_channel::bounded(1);
    let handle = CoreHandle {
        state: Arc::new(RwLock::new(CoreState::default())),
        pcm: Arc::clone(&pcm),
        sender,
        revision_updates: Arc::new(RwLock::new(Vec::new())),
        task_waiters: Arc::new(Mutex::new(TaskWaiters::default())),
        mpris_status: Arc::new(MprisStatusInbox::default()),
    };
    (handle, pcm, receiver)
}

fn write_pcm(path: &Path) {
    write_pcm_frames(path, 1);
}

fn write_pcm_frames(path: &Path, frames: u32) {
    crate::test_support::write_cd_frame_wav(path, frames).unwrap();
}

// Commit a deletion, then fail its scalar queue projection independently of
// decoding or audio output. The retained connection can repair each read stage.
fn committed_queue_scalar_refresh_failure(
    core: &mut Core,
    directory: &Path,
) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(directory.join("library.db")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE saved_queue_scalar AS SELECT * FROM rivu_meta;
         CREATE TRIGGER fail_delete_queue_scalar AFTER DELETE ON tracks WHEN OLD.id=2
         BEGIN DELETE FROM rivu_meta; END;",
        )
        .unwrap();
    core.command(Command::RemoveTracks { track_ids: vec![2] })
        .unwrap_err();
    assert!(core.store.track(2).unwrap().is_none());
    assert!(core.transport.projection_stale);
    connection
}

fn repair_queue_scalar(connection: &rusqlite::Connection) {
    connection
        .execute_batch(
            "DROP TRIGGER fail_delete_queue_scalar;
         INSERT INTO rivu_meta SELECT * FROM saved_queue_scalar;
         DROP TABLE saved_queue_scalar;",
        )
        .unwrap();
}

fn fail_queue_projection_after(directory: &Path, event: &str) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(directory.join("library.db")).unwrap();
    let row = if event == "INSERT" { "NEW" } else { "OLD" };
    connection
        .execute_batch(&format!(
            "CREATE TABLE saved_queue_meta AS SELECT * FROM rivu_meta;
             CREATE TRIGGER fail_queue_projection AFTER {event} ON playlist_entries
             WHEN {row}.playlist_id=0 BEGIN DELETE FROM rivu_meta; END;"
        ))
        .unwrap();
    connection
}

fn repair_queue_projection(connection: &rusqlite::Connection) {
    connection
        .execute_batch(
            "DROP TRIGGER fail_queue_projection;
             INSERT INTO rivu_meta SELECT * FROM saved_queue_meta;
             DROP TABLE saved_queue_meta;",
        )
        .unwrap();
}

fn register_cue(core: &mut Core, path: &Path, segment: CueSegment, title: &str) -> i64 {
    let source = core
        .store
        .stored_scan_files(&[path.to_path_buf()])
        .unwrap()
        .into_iter()
        .find(|source| source.path == path)
        .unwrap();
    let media = source.media.unwrap();
    let duration = segment
        .end_seconds()
        .or(media.duration)
        .map(|end| end - segment.start_seconds());
    let sheet = segment.sheet.clone();
    let number = segment.number;
    let record = library::CueRecord::registered(
        Arc::new(ScanRecord {
            path: source.path,
            size: source.size,
            modified_ns: source.modified_ns,
            fingerprint: source.fingerprint,
            probe_provenance: source.probe_provenance,
            media: media.clone(),
        }),
        segment,
        library::RegisteredCueMetadata {
            title: title.into(),
            artist: media.artist,
            album: media.album,
            track_number: Some(number),
            disc_number: media.disc_number,
            release_date: media.release_date,
        },
        duration,
    );
    let impact = core
        .store
        .apply_scan(&ScanResult {
            segments: vec![record],
            ..ScanResult::default()
        })
        .unwrap();
    core.apply_catalog_changes(impact).unwrap();
    core.store
        .track_id_for_identity(crate::store::TrackIdentity::Cue(&sheet, number))
        .unwrap()
        .unwrap()
}

fn pending(core: &mut Core, queue_id: u64) {
    core.state.queue.current_id = Some(queue_id);
    core.save_queue().unwrap();

    core.refresh_queue_tracks().unwrap();
    core.state.playback.status = PlaybackStatus::Playing;
    let duration = core.state.current_track().unwrap().duration;
    core.state.playback.duration = duration;
    core.transport.session = Some(PlaybackSession {
        loaded_track: Arc::clone(core.state.current_track.as_ref().unwrap()),
        source: core
            .playback_source(core.state.current_track().unwrap(), None)
            .unwrap(),
        duration: duration.filter(|duration| duration.is_finite() && *duration > 0.0),
        pending_bitrate: None,
        heard: 0.0,
        started: false,
        counted: false,
        last_heard_at: None,
        history_removed: false,
        paused_at: None,
    });
    core.transport.admit_source();
}

fn ended_event(
    generation: u64,
    completed_duration: Option<f64>,
    bitrate_bps: Option<u64>,
) -> AudioEvent {
    AudioEvent::Ended {
        generation,
        completed_duration,
        bitrate_bps,
    }
}

fn progress_event(
    generation: u64,
    seek_revision: u64,
    position_seconds: f64,
    listened_seconds: f64,
) -> AudioEvent {
    AudioEvent::Progress {
        generation,
        seek_revision,
        position_seconds,
        listened_seconds,
    }
}

fn started_event(core: &Core, duration: Option<f64>) -> AudioEvent {
    let track = core.state.current_track().unwrap();
    AudioEvent::Started {
        generation: core.transport.generation,
        info: MediaInfo {
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            duration,
            codec: track.codec.clone(),
            channels: track.channels,
            sample_rate: track.sample_rate,
            bitrate_bps: None,
            bitrate_exact: false,
            track_number: None,
            disc_number: None,
            bits_per_sample: None,
            release_date: None,
            replaygain_track_gain: None,
        },
    }
}

fn started(core: &mut Core, duration: Option<f64>) -> Result<()> {
    core.audio_event(started_event(core, duration))
}

fn playing(core: &mut Core, queue_id: u64) {
    pending(core, queue_id);
    started(core, Some(10.0)).unwrap();
}

fn progress(core: &mut Core, position_seconds: f64, listened_seconds: f64) {
    core.audio_event(progress_event(
        core.transport.generation,
        core.transport.progress_seek_revision,
        position_seconds,
        listened_seconds,
    ))
    .unwrap();
}

fn play_count(core: &Core, track_id: i64) -> u64 {
    core.store.track(track_id).unwrap().unwrap().play_count
}

fn missing(core: &mut Core, command: Command, track_id: i64) {
    let path = core.track(track_id).unwrap().path.clone();
    let error = core.command(command).unwrap_err();
    assert!(format!("{error:#}").contains(&path.display().to_string()));
}

fn queue_entries(core: &Core) -> Vec<(u64, i64)> {
    core.store
        .queue_page(None, 0, MAX_QUERY_ROWS)
        .unwrap()
        .rows
        .into_iter()
        .map(|row| (row.id, row.track.id))
        .collect()
}

fn assert_queue_saved(core: &Core) {
    let projection = core.read_queue_projection().unwrap();
    assert_eq!(projection.current_id, core.state.queue.current_id);
    assert_eq!(
        projection.current_position,
        core.state.queue.current_position
    );
    assert_eq!(projection.total, core.state.queue.total);
}
