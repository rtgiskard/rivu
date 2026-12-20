use super::*;
use rivu_analysis::VisualizerDemand;
use rivu_protocol::pcm::{PcmHeader, REQUEST_SIZE, write_status};

pub(super) struct Fixture {
    pub(super) window: SharedPcmWindow,
    pub(super) client: VisualClient,
    pub(super) server: AsyncStream,
    pub(super) wakes: Receiver<()>,
}

impl Fixture {
    pub(super) async fn wait_for_analysis(&self, ready: impl Fn(&AnalysisFrame) -> bool) {
        rivu_protocol::transport::timeout(Duration::from_secs(5), async {
            while !ready(&self.client.analysis.read()) {
                self.wakes.recv().await.unwrap();
            }
        })
        .await
        .unwrap();
    }
}

pub(super) fn fixture() -> Fixture {
    let window = SharedPcmWindow::new().unwrap();
    let reader = SharedPcmWindow::open(&window.share_path()).unwrap();
    let (socket, server) = UnixStream::pair().unwrap();
    socket.set_nonblocking(true).unwrap();
    server.set_nonblocking(true).unwrap();
    let (notifications, receiver) = async_channel::bounded(1);
    let (wake, wakes) = async_channel::bounded(1);
    let state = Arc::new(ClientState {
        desired: Mutex::new(Desired {
            settings: AnalysisSettings {
                fps: 60,
                fft_size: 512,
                ..AnalysisSettings::from(&ConfigSettings::default())
            },
            ..Desired::default()
        }),
        current: RwLock::new(None),
        wakeup: RwLock::new(Some(Arc::new(move || {
            let _ = wake.try_send(());
        }))),
        error: Mutex::new(ErrorState::default()),
        stopped: AtomicBool::new(false),
        summary: Mutex::new(WaveformSummary::default()),
        waveform: Arc::new(RwLock::new(WaveformFrame::default())),
    });
    let analysis = Arc::new(RwLock::new(AnalysisFrame::default()));
    let worker_state = state.clone();
    let staging = analysis.clone();
    let stream = Async::new(socket.try_clone().unwrap()).unwrap();
    let worker = thread::spawn(move || {
        if let Err(error) = async_io::block_on(run_client(
            stream,
            reader,
            &staging,
            &worker_state,
            receiver,
        )) && !worker_state.stopped.load(Ordering::Acquire)
        {
            worker_state.fail(error.to_string());
        }
    });
    Fixture {
        window,
        client: VisualClient {
            analysis,
            waveform: Arc::clone(&state.waveform),
            state,
            notifications,
            socket,
            worker: Mutex::new(Some(worker)),
        },
        server: Async::new(server).unwrap(),
        wakes,
    }
}

pub(super) fn header(state: PcmState, start_frame: u64) -> PcmHeader {
    PcmHeader {
        epoch: state.epoch,
        intent: state.intent,
        generation: state.generation,
        capture: state.capture,
        start_frame,
        output_frame: start_frame,
        media_start: start_frame as f64 / f64::from(state.sample_rate.max(1)),
        media_step: f64::from(state.sample_rate.max(1)).recip(),
        sample_rate: state.sample_rate,
        ..PcmHeader::default()
    }
}

pub(super) fn stereo(window: &SharedPcmWindow, header: PcmHeader, value: f32, frames: usize) {
    assert!(window.publish(header, &[0, 1], (0..frames * 2).map(|_| value)));
}

pub(super) async fn current_after(f: &Fixture, sequence: u64) -> AnalysisFrame {
    rivu_protocol::transport::timeout(Duration::from_secs(5), async {
        loop {
            let mut accepted = None;
            f.client.consume_current_analysis(|frame| {
                if frame.sequence > sequence && frame.settings.is_some() {
                    accepted = Some(frame.clone());
                    true
                } else {
                    false
                }
            });
            if let Some(frame) = accepted {
                return frame;
            }
            f.wakes.recv().await.unwrap();
        }
    })
    .await
    .expect("shared PCM analysis did not advance")
}

pub(super) async fn subscribe(f: &mut Fixture) {
    f.client.set_display_demand(DisplayDemand {
        enabled: true,
        spectrum: true,
        visualizer: VisualizerDemand {
            pcm: true,
            ..VisualizerDemand::default()
        },
    });
    assert!(next_subscription(&mut f.server).await.0);
    // Wait until the local capture has retired the initial shared prefix.
    write_status(
        &mut f.server,
        PcmState {
            epoch: 2,
            ..PcmState::default()
        },
        1,
        PcmPosition::default(),
    )
    .await
    .unwrap();
    f.wait_for_analysis(|frame| frame.audio_epoch == 2).await;
}

/// Next subscription request, decoded. Fails instead of hanging when the
/// client never sends it while the control socket stays open.
pub(super) async fn next_subscription(server: &mut AsyncStream) -> (bool, u64) {
    let request = rivu_protocol::transport::timeout(
        Duration::from_secs(5),
        ControlReader::<REQUEST_SIZE>::new().read(server),
    )
    .await
    .expect("visual client sent no control request")
    .unwrap();
    match ControlRequest::decode(&request).unwrap() {
        ControlRequest::Subscribe { enabled, revision } => (enabled, revision),
        other => panic!("expected subscription, got {other:?}"),
    }
}

pub(crate) fn with_gap_invalidation(
    consume: impl FnOnce(&VisualClient, &AnalysisFrame, &AnalysisFrame),
) {
    async_io::block_on(async {
        let mut f = fixture();
        subscribe(&mut f).await;
        let state = PcmState {
            active: true,
            sample_rate: 48_000,
            heard_frame: u64::MAX,
            ..PcmState::default()
        };
        stereo(&f.window, header(state, 0), 0.5, 512);
        write_status(&mut f.server, state, 1, PcmPosition::default())
            .await
            .unwrap();
        let first = current_after(&f, 0).await;
        for index in 0..PCM_QUEUE_BLOCKS * 2 {
            stereo(
                &f.window,
                header(state, 512 + index as u64 * 512),
                0.75,
                512,
            );
        }
        write_status(&mut f.server, state, 1, PcmPosition::default())
            .await
            .unwrap();
        let caught_up = current_after(&f, first.sequence).await;
        assert_eq!(caught_up.rms_left, 0.75);
        assert!(caught_up.generation > first.generation);
        assert!(
            caught_up.sample_time
                < first.sample_time + Duration::from_secs_f64(64.0 * 512.0 / 48_000.0)
        );
        let start = 512 + (PCM_QUEUE_BLOCKS * 2) as u64 * 512;
        let mut gap = header(state, start);
        gap.gap = true;
        stereo(&f.window, gap, 0.25, 256);
        write_status(&mut f.server, state, 1, PcmPosition::default())
            .await
            .unwrap();
        rivu_protocol::transport::timeout(Duration::from_secs(5), async {
            loop {
                let frame = f.client.analysis.read().clone();
                if frame.generation > caught_up.generation && frame.settings.is_none() {
                    assert!(f.client.analysis_frame_is_current(&frame));
                    assert!(frame.visualizer.pcm.is_empty());
                    assert!(frame.spectrum_db.is_empty());
                    consume(&f.client, &caught_up, &frame);
                    break;
                }
                f.wakes.recv().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert!(!f.client.analysis_frame_is_current(&caught_up));
        stereo(&f.window, header(state, start + 256), 0.25, 256);
        write_status(&mut f.server, state, 1, PcmPosition::default())
            .await
            .unwrap();
        let fresh = current_after(&f, caught_up.sequence).await;
        assert_eq!(fresh.rms_left, 0.25);
        assert!(
            fresh
                .visualizer
                .pcm
                .iter()
                .all(|sample| *sample == [0.25; 2])
        );
    });
}
