use super::*;
use crate::library::{ScanRecord, ScanResult};
use rivu_audio::MediaInfo;
use std::path::PathBuf;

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

pub(super) fn pcm_fixture() -> (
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

pub(crate) struct TestQueryPort {
    requests: mpsc::Receiver<Request>,
    _analysis: Arc<rivu_audio::capture::PcmControl>,
}

pub(crate) struct TestQueryReply {
    reply: oneshot::Sender<CoreResponse>,
    ticket: Option<QueryTicket>,
}

impl TestQueryPort {
    pub(crate) async fn receive(&self) -> TestQueryReply {
        let request = self.requests.recv().await.unwrap();
        let Operation::Query { ticket, .. } = request.operation else {
            panic!("expected query operation");
        };
        TestQueryReply {
            reply: request.reply.unwrap(),
            ticket,
        }
    }
}

impl TestQueryReply {
    pub(crate) fn is_cancelled(&self) -> bool {
        self.reply.is_canceled()
    }

    pub(crate) async fn cancelled(&mut self) {
        self.reply.cancellation().await;
    }

    pub(crate) async fn owner_cancelled(&self) {
        self.ticket.as_ref().unwrap().cancelled().await;
    }

    pub(crate) fn ticket_is_current(&self) -> bool {
        self.ticket.as_ref().unwrap().is_current()
    }

    pub(crate) fn respond(self, response: QueryResponse) {
        self.reply.send(CoreResponse::Query(response)).unwrap();
    }
}

impl CoreHandle {
    // The production query port with a controlled consumer, sharing the existing
    // test executor and analysis fixture rather than introducing a mock transport.
    pub(crate) fn test_query_port() -> (Self, TestQueryPort) {
        let (handle, analysis, requests) = pcm_fixture();
        (
            handle,
            TestQueryPort {
                requests,
                _analysis: analysis,
            },
        )
    }

    pub(crate) fn test_revision_subscriptions(&self) -> (usize, usize) {
        let subscribers = self.revision_updates.read();
        (
            subscribers.len(),
            subscribers
                .iter()
                .filter(|subscriber| !subscriber.sender.is_closed())
                .count(),
        )
    }

    pub(crate) fn test_advance_revision(&self, notify: bool) -> StateRevisions {
        let revisions = {
            let mut state = self.state.write();
            state.revisions.library += 1;
            state.revisions
        };
        if notify {
            self.revision_updates.write().retain(|subscriber| {
                if matches!(subscriber.interest, RevisionInterest::Sections(sections) if sections.library)
                {
                    !matches!(
                        subscriber.sender.try_send(()),
                        Err(mpsc::TrySendError::Closed(_))
                    )
                } else {
                    !subscriber.sender.is_closed()
                }
            });
        }
        revisions
    }
}
