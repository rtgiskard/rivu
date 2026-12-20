use super::*;

pub(crate) fn pcm() -> tempfile::NamedTempFile {
    pcm_samples(16_000)
}

pub(super) fn pcm_samples(samples: u32) -> tempfile::NamedTempFile {
    crate::test_support::i16_wav_file("", 1, 8_000, (0..samples).map(|i| (i % 16_000) as i16))
}

pub(crate) fn test_playback_selected(
    path: &std::path::Path,
    range: Option<PlaybackRange>,
) -> (Playback, impl FnMut(&mut [f32], u64) + use<>) {
    let mut source = Source::begin_open(
        path,
        64 * 1024,
        DecoderHint::Auto,
        false,
        crate::source::SourceSelection { range, start: 0.0 },
    )
    .unwrap();
    crate::source::test_support::finish_fixture_open(&mut source);
    let rate = source.info().sample_rate;
    let (output, render) = crate::output::test_backend(rate, false, source.layout());
    let equalizer =
        Equalizer::new(&EqualizerConfig::default(), rate, source.layout().len()).unwrap();
    let (_, replaygain_status) = crate::volume::replaygain(
        &PlaybackMetadata::default(),
        false,
        ReplayGainPeakPolicy::Off,
        source.replaygain_track_peak(),
        false,
    );
    let source_loudness = diagnostics::SourceLoudness::new(&source, true);
    let playback = Playback {
        speed: SpeedStage::new(PlaybackSpeed::NORMAL, source.layout().len(), rate).unwrap(),
        source,
        output,
        equalizer,
        graph: None,
        graph_skip_frames: 0,
        graph_input_frames: 0,
        graph_output_frames: 0,
        graph_output_remaining: None,
        graph_gaps: VecDeque::new(),
        graph_mapping: VecDeque::new(),
        graph_media: (0, 0.0),
        source_eof: false,
        source_info: None,
        replaygain_gain: 1.0,
        replaygain_status,
        pending: Vec::new(),
        pending_start: 0.0,
        pending_position: 0,
        pending_discontinuity: false,
        pending_tap: PendingTap::None,
        before_skip_frames: 0,
        before_output_frames: 0,
        offset_frames: 0,
        generation: 1,
        metadata: Arc::default(),
        base_position: 0.0,
        media_clock: MediaClock::new(0.0),
        prior_heard: 0.0,
        eof: false,
        paused: false,
        visualization: VisualizationCapture {
            visualization_enabled: true,
            producer: None,
            signal: VisualizationSignal::After,
            tap_identity: None,
            before_started: false,
            before: VecDeque::new(),
            before_position: 0,
        },
        render_source: crate::AudioRenderSnapshot::original(
            path.to_owned(),
            range,
            DecoderHint::Auto,
            VisualizationSignal::After,
            Arc::new(EqualizerConfig::default()),
        ),
        diagnostics: diagnostics::OutputHistory::default(),
        source_loudness,
    };
    (playback, render)
}
