//! One track's decode-to-output pipeline and audible playback accounting.

use super::{
    MediaInfo, PlaybackMetadata, PlaybackRange,
    graph::GraphRunner,
    output::{Output, OutputError, OutputOptions},
    source::{DECODE_WORK_BUDGET, DecodeStep, Source},
    speed::{PlaybackSpeed, SpeedEvent, SpeedStage},
    timeline::{mapped_span, published_range, record_mapping, remaining_frames},
};
use crate::capture::{PcmAudioIdentity, PcmControl, PcmProducer};
use anyhow::{Result, bail};
use crossbeam_channel::Receiver;
use rivu_dsp::equalizer::{config::EqualizerConfig, iir::Equalizer};
use rivu_format::config::{ReplayGainPeakPolicy, VisualizationSignal};
#[cfg(test)]
use rivu_format::decoder_hint::DecoderHint;
use std::{collections::VecDeque, path::PathBuf, sync::Arc};

mod diagnostics;

const PENDING_BUFFER_CAPACITY: usize = 16_384;
// Bound output/tap admission independently of device queue and decoder packet
// sizes. A ready refill returns through command/control handling before more work.
const MAX_REFILL_FRAMES: usize = 16_384;

#[derive(Clone, Copy)]
enum PendingTap {
    Direct(VisualizationSignal),
    Before,
    None,
}

pub(super) struct PlaybackOptions {
    pub(super) path: PathBuf,
    pub(super) range: Option<PlaybackRange>,
    pub(super) metadata: Arc<PlaybackMetadata>,
    pub(super) generation: u64,
    pub(super) start: f64,
    pub(super) paused: bool,
    pub(super) device: Option<String>,
    pub(super) volume: f32,
    pub(super) replaygain_enabled: bool,
    pub(super) replaygain_peak_policy: ReplayGainPeakPolicy,
    pub(super) pipewire_auto_mix: bool,
    pub(super) visualization_enabled: bool,
    pub(super) equalizer: Arc<EqualizerConfig>,
    pub(super) source_info: Option<MediaInfo>,
    pub(super) listened_seconds: f64,
    pub(super) graph: Option<GraphRunner>,
    pub(super) speed: PlaybackSpeed,
}

pub(super) struct Playback {
    source: Source,
    output: Output,
    // After every processing and analysis tap, before the output ring.
    speed: SpeedStage,
    equalizer: Equalizer,
    graph: Option<GraphRunner>,
    graph_skip_frames: usize,
    graph_input_frames: u64,
    graph_output_frames: u64,
    graph_output_remaining: Option<u64>,
    // Explicit source boundaries in latency-trimmed output frame coordinates.
    // Preguard-only boundaries are never published.
    graph_gaps: VecDeque<u64>,
    graph_mapping: VecDeque<(u64, f64)>,
    graph_media: (u64, f64),
    source_eof: bool,
    // Audition keeps the selected source's metadata/timeline, not PCM metadata.
    source_info: Option<MediaInfo>,
    replaygain_gain: f32,
    replaygain_status: rivu_protocol::model::ReplayGainStatus,
    pending: Vec<f32>,
    pending_start: f64,
    pending_position: u64,
    pending_discontinuity: bool,
    pending_tap: PendingTap,
    before_skip_frames: usize,
    before_output_frames: u64,
    offset_frames: usize,
    generation: u64,
    metadata: Arc<PlaybackMetadata>,
    base_position: f64,
    media_clock: MediaClock,
    // Track seconds heard before this output segment, at each segment's speed.
    prior_heard: f64,
    eof: bool,
    paused: bool,
    visualization: VisualizationCapture,
    render_source: super::AudioRenderSnapshot,
    diagnostics: diagnostics::OutputHistory,
    source_loudness: diagnostics::SourceLoudness,
}

/// Sparse media boundary map in source frames, after DSP latency trim and
/// before speed conversion. Only the output owner's confirmed cursor advances it.
struct MediaClock {
    anchor: (u64, f64),
    boundaries: VecDeque<(u64, f64)>,
    consumed: u64,
}

impl MediaClock {
    fn new(position: f64) -> Self {
        Self {
            anchor: (0, position),
            boundaries: VecDeque::new(),
            consumed: 0,
        }
    }

    fn reset(&mut self, position: f64) {
        self.anchor = (0, position);
        self.boundaries.clear();
        self.consumed = 0;
    }

    fn consume(&mut self, start: f64, count: usize, rate: u32) {
        if count == 0 {
            return;
        }
        record_mapping(
            &mut self.boundaries,
            self.anchor,
            self.consumed,
            count,
            0,
            start,
            rate,
        );
        self.consumed += count as u64;
    }

    fn retire(&mut self, output: &Output, speed: f64) {
        if self.boundaries.is_empty() {
            return;
        }
        let heard = output.heard_frames() as f64 * speed;
        if heard > 0.0 {
            while self
                .boundaries
                .front()
                .is_some_and(|entry| entry.0 as f64 <= heard)
            {
                self.anchor = self.boundaries.pop_front().expect("confirmed boundary");
            }
        }
    }

    fn position(&self, output_frames: u64, speed: f64, rate: u32) -> f64 {
        let source_frame = output_frames as f64 * speed;
        if source_frame == 0.0 {
            return self.anchor.1;
        }
        self.span(output_frames, speed, rate).0
    }

    fn span(&self, output_frame: u64, speed: f64, rate: u32) -> (f64, Option<u64>, bool) {
        let source_frame = output_frame as f64 * speed;
        let index = self
            .boundaries
            .partition_point(|entry| entry.0 as f64 <= source_frame);
        let (frame, media) = if index == 0 {
            self.anchor
        } else {
            self.boundaries[index - 1]
        };
        let next = self
            .boundaries
            .get(index)
            .map(|entry| ((entry.0 as f64 / speed).ceil() as u64).max(output_frame + 1));
        let start = media + (source_frame - frame as f64) / f64::from(rate);
        let boundary = output_frame == 0 || source_frame - (frame as f64) < speed;
        (start, next, boundary)
    }
}

struct VisualizationCapture {
    visualization_enabled: bool,
    producer: Option<PcmProducer>,
    signal: VisualizationSignal,
    tap_identity: Option<PcmAudioIdentity>,
    // Missing Before samples during capture warmup are not a source gap.
    before_started: bool,
    // Destructive DSP needs a separate Before signal, bounded by its output
    // latency plus one PCM fragment. Other taps borrow admitted PCM directly.
    before: VecDeque<f32>,
    before_position: u64,
}

impl VisualizationCapture {
    fn reset_tap(&mut self) {
        self.before = VecDeque::new();
        self.tap_identity = None;
        self.before_started = false;
    }

    fn sync_tap(&mut self) -> Option<PcmAudioIdentity> {
        let identity = if !self.visualization_enabled {
            None
        } else {
            self.producer.as_ref().and_then(PcmProducer::identity)
        };
        if identity != self.tap_identity || identity.is_none() {
            self.reset_tap();
            self.tap_identity = identity;
        }
        identity
    }

    fn stage_before(
        &mut self,
        position: u64,
        pcm: &[f32],
        channels: usize,
        limit: usize,
    ) -> Result<()> {
        if self.sync_tap().is_none() || pcm.is_empty() {
            return Ok(());
        }
        if self.before.len() / channels + pcm.len() / channels > limit {
            bail!("Before analysis staging exceeds graph latency plus packet bound");
        }
        if self.before.is_empty() {
            self.before_position = position;
        }
        self.before.extend(pcm.iter().copied());
        Ok(())
    }

    #[cfg(test)]
    fn submit_tap(
        &mut self,
        tap: PendingTap,
        position: u64,
        output_frame: u64,
        pcm: &[f32],
        channels: usize,
    ) {
        let rate = self
            .producer
            .as_ref()
            .and_then(PcmProducer::identity)
            .map_or(1, |identity| identity.sample_rate());
        self.submit_mapped_tap(
            tap,
            position,
            output_frame,
            (position as f64 / f64::from(rate), f64::from(rate).recip()),
            pcm,
            channels,
        );
    }
    fn submit_mapped_tap(
        &mut self,
        tap: PendingTap,
        position: u64,
        output_frame: u64,
        (media_start, media_step): (f64, f64),
        pcm: &[f32],
        channels: usize,
    ) {
        let Some(identity) = self.sync_tap() else {
            return;
        };
        if pcm.is_empty() {
            return;
        }
        let producer = self.producer.as_mut().expect("active tap producer");
        match tap {
            PendingTap::Direct(signal) if signal == self.signal => {
                producer.push_mapped(output_frame, media_start, media_step, pcm);
            }
            PendingTap::Before if self.signal == VisualizationSignal::Before => {
                let frames = pcm.len() / channels;
                let skip = position
                    .saturating_sub(self.before_position)
                    .min((self.before.len() / channels) as u64) as usize;
                drop(self.before.drain(..skip * channels));
                self.before_position += skip as u64;
                let lead = self
                    .before_position
                    .saturating_sub(position)
                    .min(frames as u64) as usize;
                let count = (frames - lead).min(self.before.len() / channels);
                if self.before_started && (lead != 0 || skip != 0) {
                    producer.discontinuity();
                }
                producer.push_samples_for(
                    identity,
                    output_frame + lead as u64,
                    media_start + lead as f64 * media_step,
                    media_step,
                    self.before.drain(..count * channels),
                );
                self.before_position += count as u64;
                self.before_started |= count != 0;
                if self.before_started && count + lead != frames {
                    producer.discontinuity();
                }
            }
            _ => producer.discontinuity(),
        }
    }

    /// Publish stretched audio with the same media boundaries as the cursor.
    fn stretch_tap<'a>(
        &'a mut self,
        clock: &'a mut MediaClock,
        input_start: f64,
        speed: f64,
        rate: u32,
        channels: usize,
    ) -> impl FnMut(SpeedEvent<'_>) + 'a {
        move |event| match event {
            SpeedEvent::Consumed(frames) => clock.consume(input_start, frames, rate),
            SpeedEvent::Stretched(mut output_frame, mut pcm) => {
                let Some(identity) = self.sync_tap() else {
                    return;
                };
                let producer = self.producer.as_mut().expect("active tap producer");
                let step = speed / f64::from(rate);
                while !pcm.is_empty() {
                    let (start, next, boundary) = clock.span(output_frame, speed, rate);
                    let mut frames = pcm.len() / channels;
                    if let Some(next) = next {
                        frames = frames.min((next - output_frame) as usize);
                    }
                    if boundary {
                        producer.discontinuity();
                    }
                    let (block, rest) = pcm.split_at(frames * channels);
                    producer.push_samples_for(
                        identity,
                        output_frame,
                        start,
                        step,
                        block.iter().copied(),
                    );
                    output_frame += frames as u64;
                    pcm = rest;
                }
            }
        }
    }
}

impl Playback {
    pub(super) fn from_source(
        source: Source,
        options: PlaybackOptions,
        analyzer: &Arc<PcmControl>,
    ) -> Result<Self> {
        let PlaybackOptions {
            path,
            range,
            metadata,
            generation,
            start,
            paused,
            device,
            volume,
            replaygain_enabled,
            replaygain_peak_policy,
            pipewire_auto_mix,
            visualization_enabled,
            equalizer,
            source_info,
            listened_seconds,
            graph,
            speed,
        } = options;
        let channels = source.layout().len();
        if let Some(info) = &source_info
            && (info.sample_rate != source.info().sample_rate
                || usize::from(info.channels) != channels)
        {
            bail!("Processed audition format differs from the selected source");
        }
        let scan_equalizer = Arc::clone(&equalizer);
        let equalizer = Equalizer::new(&equalizer, source.info().sample_rate, channels)?;
        if let Some(graph) = &graph
            && (graph.sample_rate() != source.info().sample_rate || graph.channels() != channels)
        {
            bail!(
                "Opened source format differs from admitted realtime graph; no resampling or channel fallback is allowed"
            );
        }
        let graph_skip_frames = graph.as_ref().map_or(0, GraphRunner::latency_frames);
        let graph_output_remaining = remaining_frames(
            graph.as_ref().and_then(GraphRunner::published_frames),
            start,
            source.info().sample_rate,
        );
        analyzer.set_generation(generation);
        let (replaygain_gain, replaygain_status) = crate::volume::replaygain(
            &metadata,
            replaygain_enabled,
            replaygain_peak_policy,
            source.replaygain_track_peak(),
            source.pcm().is_some() || graph.is_some(),
        );
        let output = Output::new(
            source.info().sample_rate,
            source.layout(),
            OutputOptions {
                device: device.as_deref(),
                gain: crate::volume::gain(volume) * replaygain_gain,
                paused,
                auto_mix: pipewire_auto_mix,
                metadata: Arc::clone(&metadata),
            },
            analyzer,
        )?;
        let mut render_source = super::AudioRenderSnapshot::active(
            &source,
            path,
            range,
            analyzer.signal(),
            scan_equalizer,
        );
        render_source.graph = graph.as_ref().map(GraphRunner::snapshot);
        let before_skip_frames = graph.as_ref().map_or(0, GraphRunner::source_lead_frames);
        let source_loudness =
            diagnostics::SourceLoudness::new(&source, source_info.is_none() || graph.is_some());
        Ok(Self {
            speed: SpeedStage::new(speed, channels, source.info().sample_rate)?,
            source,
            output,
            equalizer,
            graph,
            graph_skip_frames,
            graph_input_frames: 0,
            graph_output_frames: 0,
            graph_output_remaining,
            graph_gaps: VecDeque::new(),
            graph_mapping: VecDeque::new(),
            graph_media: (0, start),
            source_eof: false,
            source_info,
            replaygain_gain,
            replaygain_status,
            pending: Vec::with_capacity(PENDING_BUFFER_CAPACITY * channels),
            pending_start: start,
            pending_position: 0,
            pending_discontinuity: false,
            pending_tap: PendingTap::None,
            before_skip_frames,
            before_output_frames: 0,
            offset_frames: 0,
            generation,
            metadata,
            base_position: start,
            media_clock: MediaClock::new(start),
            prior_heard: listened_seconds,
            eof: false,
            paused,
            visualization: VisualizationCapture {
                visualization_enabled,
                producer: Some(analyzer.audio_producer()),
                signal: analyzer.signal(),
                tap_identity: None,
                before_started: false,
                before: VecDeque::new(),
                before_position: 0,
            },
            render_source,
            diagnostics: diagnostics::OutputHistory::default(),
            source_loudness,
        })
    }
    // Explicit input rejection leaves the source and current output/analysis epoch intact.
    // Decoder execution errors may have changed state and remain fatal.
    pub(super) fn restart_output(
        &mut self,
        target: Option<f64>,
        device: Option<&str>,
        volume: f32,
        auto_mix: bool,
        analyzer: &Arc<PcmControl>,
    ) -> Result<()> {
        let metadata = Arc::clone(&self.metadata);
        let gain = crate::volume::gain(volume) * self.replaygain_gain;
        self.restart_output_with(target, |source, paused| {
            Output::new(
                source.info().sample_rate,
                source.layout(),
                OutputOptions {
                    device,
                    gain,
                    paused,
                    auto_mix,
                    metadata,
                },
                analyzer,
            )
        })
    }

    fn restart_output_with(
        &mut self,
        target: Option<f64>,
        create: impl FnOnce(&Source, bool) -> Result<Output>,
    ) -> Result<()> {
        if let Some(position) = target {
            // Explicit input rejection must leave queued PCM and analysis intact.
            self.source.seek(position)?;
        }
        // Retire the owner before checking its final backend and clock status.
        // Explicit seeks already ran so rejection remains nonmutating; implicit
        // restarts must not seek from a failed retiring output's audible cursor.
        let output_heard = self.output.close();
        self.output.check_error()?;
        let position = if let Some(position) = target {
            position
        } else {
            let position = self.position();
            self.source.seek(position)?;
            position
        };
        self.archive_output_diagnostics();
        self.source_loudness = diagnostics::SourceLoudness::new(
            &self.source,
            self.source_info.is_none() || self.graph.is_some(),
        );
        let heard = self.prior_heard + self.speed.source_seconds(output_heard);
        self.equalizer.reset();
        if let Some(graph) = &mut self.graph {
            graph.reset();
            self.graph_skip_frames = graph.latency_frames();
            self.before_skip_frames = graph.source_lead_frames();
            self.graph_output_remaining = remaining_frames(
                graph.published_frames(),
                position,
                self.source.info().sample_rate,
            );
        }
        self.before_output_frames = 0;
        self.graph_input_frames = 0;
        self.graph_output_frames = 0;
        self.graph_gaps = VecDeque::new();
        self.graph_mapping = VecDeque::new();
        self.graph_media = (0, position);
        self.source_eof = false;
        let output = create(&self.source, self.paused)?;
        // Until both succeed, closing still measures the retired segment at its speed.
        self.speed.restart()?;
        self.output = output;
        self.pending.clear();
        self.pending_tap = PendingTap::None;
        self.pending_position = 0;
        self.pending_discontinuity = false;
        self.visualization.reset_tap();
        // Seeking the source is a real discontinuity, unlike restarting only
        // visualization capture after pause or display suspension.
        if let Some(producer) = &mut self.visualization.producer {
            producer.restart_traversal();
        }
        self.offset_frames = 0;
        self.base_position = position;
        self.media_clock.reset(position);
        self.prior_heard = heard;
        self.eof = false;
        Ok(())
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    pub(super) fn info(&self) -> &MediaInfo {
        self.source_info
            .as_ref()
            .unwrap_or_else(|| self.source.info())
    }

    pub(super) fn completed_duration(&self) -> Option<f64> {
        self.finished()
            .then(|| self.source.completed_duration())
            .flatten()
    }

    pub(super) fn completed_bitrate(&self) -> Option<u64> {
        if self.source_info.is_some() {
            return None;
        }
        self.finished()
            .then(|| self.source.completed_bitrate())
            .flatten()
    }

    pub(super) fn uses_ffmpeg(&self) -> bool {
        self.source.uses_ffmpeg()
    }

    pub(super) fn paused(&self) -> bool {
        self.paused
    }

    pub(super) fn pause(&mut self, paused: bool) {
        self.output.pause(paused);
        self.paused = paused;
        if paused {
            self.visualization.reset_tap();
        }
    }

    pub(super) fn set_volume(&self, volume: f32) {
        self.output
            .set_gain(crate::volume::gain(volume) * self.replaygain_gain);
    }

    pub(super) fn replaygain_status(&self) -> rivu_protocol::model::ReplayGainStatus {
        self.replaygain_status
    }

    pub(super) fn set_replaygain(
        &mut self,
        enabled: bool,
        policy: ReplayGainPeakPolicy,
        volume: f32,
    ) {
        (self.replaygain_gain, self.replaygain_status) = crate::volume::replaygain(
            &self.metadata,
            enabled,
            policy,
            self.source.replaygain_track_peak(),
            self.source.pcm().is_some() || self.graph.is_some(),
        );
        self.set_volume(volume);
    }

    pub(super) fn set_equalizer(&mut self, config: &EqualizerConfig) -> Result<()> {
        if self.equalizer.config() == config {
            return Ok(());
        }
        self.equalizer.reconfigure(config)?;
        self.render_source.equalizer = Arc::new(config.clone());
        Ok(())
    }

    pub(super) fn set_signal(&mut self, signal: VisualizationSignal) {
        if self.visualization.signal != signal {
            self.visualization.signal = signal;
            self.render_source.signal = signal;
            self.pending_tap = PendingTap::None;
            self.visualization.reset_tap();
        }
    }

    pub(super) fn render_snapshot(&self) -> super::AudioRenderSnapshot {
        self.render_source.clone()
    }

    pub(super) fn set_metadata(
        &mut self,
        metadata: Arc<PlaybackMetadata>,
        volume: f32,
    ) -> Result<()> {
        if self.metadata != metadata {
            self.output.set_metadata(Arc::clone(&metadata))?;
            self.metadata = metadata;
            self.set_replaygain(
                self.replaygain_status.enabled,
                self.replaygain_status.peak_policy,
                volume,
            );
        }
        Ok(())
    }

    pub(super) fn set_visualization_enabled(&mut self, enabled: bool) {
        if self.visualization.visualization_enabled == enabled {
            return;
        }
        if !enabled {
            self.visualization.reset_tap();
            self.visualization.before = VecDeque::new();
        }
        self.visualization.visualization_enabled = enabled;
    }

    pub(super) fn errors(&self) -> &Receiver<OutputError> {
        self.output.errors()
    }

    pub(super) fn default_target_changed(&self) -> bool {
        self.output.default_target_changed()
    }

    pub(super) fn notifications(&self) -> &Receiver<()> {
        self.output.notifications()
    }

    pub(super) fn heard(&self) -> f64 {
        self.prior_heard + self.speed.source_seconds(self.output.heard())
    }
    pub(super) fn position(&self) -> f64 {
        self.media_clock.position(
            self.output.heard_frames(),
            self.speed.speed().get(),
            self.source.info().sample_rate,
        )
    }

    /// Request a speed; true when the output must restart to apply it.
    pub(super) fn set_speed(&mut self, speed: PlaybackSpeed) -> bool {
        self.speed.set(speed);
        self.speed.speed() != speed
    }

    pub(super) fn refill_delay(&self) -> std::time::Duration {
        self.output.refill_delay(self.eof)
    }

    /// Returns whether another finite refill can run without waiting.
    pub(super) fn fill(&mut self) -> Result<bool> {
        self.fill_with(|| {})
    }

    fn fill_with(&mut self, mut after_packet: impl FnMut()) -> Result<bool> {
        self.output.check_error()?;
        if self.paused {
            return Ok(false);
        }
        self.media_clock
            .retire(&self.output, self.speed.speed().get());
        // Control changes must retire staging even when output admits no PCM.
        self.visualization.sync_tap();
        let channels = self.source.layout().len();
        let sample_rate = self.source.info().sample_rate;
        let speed = self.speed.speed().get();
        // Concurrent callback consumption belongs to the next refill, not this
        // prefix. Bound source work separately: stretching may consume frames
        // without submitting any, or submit staged frames without consuming any.
        let mut output_left = self.output.vacant_frames().min(MAX_REFILL_FRAMES);
        let mut input_left = output_left;
        let mut remaining_packets = DECODE_WORK_BUDGET;
        while output_left > 0 && input_left > 0 {
            if self.offset_frames < self.pending.len() / channels {
                input_left -= self.submit_pending(input_left, &mut output_left, channels);
                if self.offset_frames < self.pending.len() / channels {
                    break;
                }
            }
            if !self.eof && self.graph_output_remaining == Some(0) {
                self.eof = true;
            }
            if self.eof || input_left == 0 || output_left == 0 || remaining_packets == 0 {
                break;
            }
            self.pending.clear();
            self.offset_frames = 0;
            if self.source_eof {
                // Drain true upstream EOF through each node. No synthetic
                // source frames may influence terminal impulse repair/STFT.
                self.pending
                    .resize(super::graph::GRAPH_BLOCK_FRAMES * channels, 0.0);
                let frames = self
                    .graph
                    .as_mut()
                    .expect("graph drain")
                    .finish_interleaved(&mut self.pending)?;
                self.pending.truncate(frames * channels);
                self.publish_graph_pending(channels)?;
                remaining_packets -= 1;
                self.eof = frames == 0 || self.graph_output_remaining == Some(0);
                continue;
            }
            match self
                .source
                .next_frames_with_budget(&mut remaining_packets)?
            {
                DecodeStep::Frames(span) => {
                    let frames = span.samples;
                    let start_seconds = span.media_start;
                    let position = span.position;
                    let discontinuity = span.discontinuity;
                    if !frames.len().is_multiple_of(channels) {
                        bail!("Decoded audio ends in an incomplete interleaved frame");
                    }
                    let borrowed = self.graph.is_none() && self.equalizer.is_bypassed();
                    if let Some(graph) = &self.graph {
                        let lead = graph.source_lead_frames() as u64;
                        record_mapping(
                            &mut self.graph_mapping,
                            self.graph_media,
                            self.graph_input_frames,
                            frames.len() / channels,
                            lead,
                            start_seconds,
                            sample_rate,
                        );
                        if self.graph_input_frames > graph.source_lead_frames() as u64
                            && discontinuity
                        {
                            self.graph_gaps.push_back(
                                self.graph_input_frames - graph.source_lead_frames() as u64,
                            );
                        }
                        let mut remaining = crate::timeline::remaining_frames(
                            graph.published_frames(),
                            self.base_position,
                            sample_rate,
                        )
                        .map(|left| left.saturating_sub(self.before_output_frames));
                        let range = published_range(
                            frames.len() / channels,
                            &mut self.before_skip_frames,
                            &mut remaining,
                        );
                        let samples = &frames[range.start * channels..range.end * channels];
                        self.source_loudness.push(samples);
                        let stretching = self.speed.stretching();
                        if self.visualization.signal == VisualizationSignal::Before && !stretching {
                            let limit = frames.len() / channels
                                + graph
                                    .latency_frames()
                                    .saturating_sub(graph.source_lead_frames());
                            self.visualization.stage_before(
                                self.before_output_frames,
                                samples,
                                channels,
                                limit,
                            )?;
                        }
                        self.before_output_frames += (samples.len() / channels) as u64;
                    } else {
                        // next_frames transfers the whole packet to this
                        // pipeline, including the unsubmitted pending suffix.
                        // Measure it once here, never again in submit_pending.
                        self.source_loudness.push(frames);
                        if self.visualization.signal == VisualizationSignal::Before
                            && !borrowed
                            && !self.speed.stretching()
                        {
                            self.visualization.stage_before(
                                position,
                                frames,
                                channels,
                                frames.len() / channels,
                            )?;
                        }
                    }
                    if borrowed {
                        // Settled disabled EQ keeps the original borrowed fast path.
                        let prefix = frames.len().min(input_left * channels);
                        let output_frame = self.output.submitted();
                        let count = self.speed.push(
                            &mut self.output,
                            &frames[..prefix],
                            &mut output_left,
                            &mut self.visualization.stretch_tap(
                                &mut self.media_clock,
                                start_seconds,
                                speed,
                                sample_rate,
                                channels,
                            ),
                        );
                        self.pending_tap = PendingTap::Direct(self.visualization.signal);
                        self.pending_discontinuity = discontinuity;
                        if count != 0 {
                            if self.pending_discontinuity
                                && !self.speed.stretching()
                                && let Some(producer) = &mut self.visualization.producer
                            {
                                producer.discontinuity();
                            }
                            self.pending_discontinuity = false;
                        }
                        if !self.speed.stretching() {
                            self.visualization.submit_mapped_tap(
                                self.pending_tap,
                                position,
                                output_frame,
                                (start_seconds, f64::from(sample_rate).recip()),
                                &frames[..count * channels],
                                channels,
                            );
                        }
                        self.pending_start = start_seconds + count as f64 / sample_rate as f64;
                        self.pending_position = position + count as u64;
                        input_left -= count;
                        self.pending.extend_from_slice(&frames[count * channels..]);
                    } else {
                        // Process each packet once. Pending output is already
                        // processed even if settings change before its submission.
                        if let Some(graph) = &mut self.graph {
                            remaining_packets = remaining_packets.saturating_sub(
                                (frames.len() / channels)
                                    .div_ceil(super::graph::GRAPH_BLOCK_FRAMES)
                                    .saturating_sub(1),
                            );
                            self.graph_input_frames += (frames.len() / channels) as u64;
                            self.pending.reserve(frames.len());
                            for block in frames.chunks(super::graph::GRAPH_BLOCK_FRAMES * channels)
                            {
                                self.pending.extend_from_slice(graph.process_block(block)?);
                            }
                        } else {
                            self.pending.extend_from_slice(frames);
                        }
                        self.pending_start = start_seconds;
                        self.pending_position = position;
                        self.pending_discontinuity = self.graph.is_none() && discontinuity;
                        self.publish_graph_pending(channels)?;
                        input_left -= self.submit_pending(input_left, &mut output_left, channels);
                    }
                    after_packet();
                }
                DecodeStep::Yield => break,
                DecodeStep::Eof => {
                    self.source_eof = true;
                    if self.graph.is_some() {
                        if self.graph_output_remaining.is_none() {
                            self.graph_output_remaining = Some(
                                self.graph_input_frames
                                    .saturating_sub(self.graph_output_frames),
                            );
                        }
                        self.eof = self.graph_output_remaining == Some(0);
                    } else {
                        self.eof = true;
                    }
                }
            }
        }
        if self.eof
            && self.offset_frames == self.pending.len() / channels
            && self.speed.finish(
                &mut self.output,
                &mut output_left,
                &mut self.visualization.stretch_tap(
                    &mut self.media_clock,
                    self.pending_start,
                    speed,
                    sample_rate,
                    channels,
                ),
            )
        {
            self.output.finish_input();
            self.visualization.reset_tap();
            self.graph_gaps = VecDeque::new();
            self.graph_mapping = VecDeque::new();
        }
        Ok(
            (!self.eof || self.offset_frames < self.pending.len() / channels || !self.speed.idle())
                && self.output.vacant_frames() > 0,
        )
    }

    fn submit_pending(
        &mut self,
        max_frames: usize,
        output_left: &mut usize,
        channels: usize,
    ) -> usize {
        let start = self.offset_frames;
        let mut end = (start + max_frames).min(self.pending.len() / channels);
        let mut media_start =
            self.pending_start + start as f64 / f64::from(self.source.info().sample_rate);
        if self.graph.is_some() {
            let submitted =
                self.graph_output_frames - (self.pending.len() / channels) as u64 + start as u64;
            let (media, count) = mapped_span(
                &mut self.graph_mapping,
                &mut self.graph_media,
                submitted,
                end - start,
                self.source.info().sample_rate,
            );
            media_start = media;
            end = start + count;
            while self.graph_gaps.front().is_some_and(|gap| *gap <= submitted) {
                self.graph_gaps.pop_front();
                if !self.speed.stretching()
                    && let Some(producer) = &mut self.visualization.producer
                {
                    producer.discontinuity();
                }
            }
            if let Some(gap) = self.graph_gaps.front() {
                end = end.min(start + (gap - submitted) as usize);
            }
        }
        let output_frame = self.output.submitted();
        let speed = self.speed.speed().get();
        let rate = self.source.info().sample_rate;
        let count = self.speed.push(
            &mut self.output,
            &self.pending[start * channels..end * channels],
            output_left,
            &mut self.visualization.stretch_tap(
                &mut self.media_clock,
                media_start,
                speed,
                rate,
                channels,
            ),
        );
        if count != 0 && self.pending_discontinuity {
            if !self.speed.stretching()
                && let Some(producer) = &mut self.visualization.producer
            {
                producer.discontinuity();
            }
            self.pending_discontinuity = false;
        }
        if !self.speed.stretching() {
            self.visualization.submit_mapped_tap(
                self.pending_tap,
                self.pending_position + start as u64,
                output_frame,
                (
                    media_start,
                    f64::from(self.source.info().sample_rate).recip(),
                ),
                &self.pending[start * channels..(start + count) * channels],
                channels,
            );
        }
        self.offset_frames += count;
        count
    }

    fn publish_graph_pending(&mut self, channels: usize) -> Result<()> {
        let start = if self.graph.is_some() {
            self.base_position
                + self.graph_output_frames as f64 / self.source.info().sample_rate as f64
        } else {
            self.pending_start
        };
        self.pending_start = start;
        if self.graph.is_some() {
            self.pending_position = self.graph_output_frames;
        }
        self.pending_tap = if self.visualization.signal == VisualizationSignal::Before {
            PendingTap::Before
        } else {
            PendingTap::Direct(VisualizationSignal::After)
        };
        if self.graph.is_some() {
            let range = published_range(
                self.pending.len() / channels,
                &mut self.graph_skip_frames,
                &mut self.graph_output_remaining,
            );
            self.pending
                .copy_within(range.start * channels..range.end * channels, 0);
            self.pending.truncate(range.len() * channels);
            self.graph_output_frames += (self.pending.len() / channels) as u64;
        }
        // Monitor EQ remains separate from the persisted processing graph.
        self.equalizer.process(&mut self.pending)?;
        Ok(())
    }
    pub(super) fn finished(&self) -> bool {
        self.eof
            && self.offset_frames == self.pending.len() / self.source.layout().len()
            && self.speed.idle()
            && self.output.drained()
    }
    pub(super) fn close(&mut self) -> super::AudioSnapshot {
        // Closing retires the callback/device owner first. Derive both counters
        // from that single confirmed frame count, never a preceding progress tick.
        let final_output_heard = self.output.close();
        super::AudioSnapshot {
            generation: self.generation,
            position_seconds: self.position(),
            listened_seconds: self.prior_heard + self.speed.source_seconds(final_output_heard),
        }
    }
}

#[cfg(test)]
pub(super) mod test_support;
#[cfg(test)]
mod tests;
