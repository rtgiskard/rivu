//! Command handling, playback lifecycle, refill scheduling, and analyzer policy.

use super::{
    AudioAdmission, AudioCommand, AudioEvent, AudioFailureKind, AudioShutdownReceiver,
    AudioSnapshot, PlaybackMetadata, QueuedAudioCommand,
    graph::GraphRunner,
    output::validate_device,
    playback::{Playback, PlaybackOptions},
    source::{FileInput, FileLoad, FileLoader, Source, SourceSelection},
};
use crate::capture::PcmControl;
use anyhow::anyhow;
use async_channel::TryRecvError;
use crossbeam_channel::{Receiver, select};
use futures::FutureExt;
use parking_lot::Mutex;
use rivu_dsp::equalizer::config::EqualizerConfig;
use rivu_format::decoder_hint::DecoderHint;
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

// Bound FIFO dequeues, including coalesced controls and read-ahead barriers.
const MAX_COMMANDS_PER_ROUND: usize = 64;

struct CommandInbox {
    receiver: async_channel::Receiver<QueuedAudioCommand>,
    // A read-ahead barrier stays in FIFO order.
    pending: Option<QueuedAudioCommand>,
    // Settle every admitted fence, including commands replaced by newer targets.
    admitted_intents: usize,
}

impl CommandInbox {
    fn has_ready(&self) -> bool {
        self.pending.is_some() || !self.receiver.is_empty()
    }

    fn try_dequeue(&self, remaining: &mut usize) -> Result<QueuedAudioCommand, TryRecvError> {
        if *remaining == 0 {
            return Err(TryRecvError::Empty);
        }
        let command = self.receiver.try_recv()?;
        *remaining -= 1;
        Ok(command)
    }

    fn try_recv_round(&mut self, remaining: &mut usize) -> Result<AudioCommand, TryRecvError> {
        let command = if let Some(command) = self.pending.take() {
            // Read-ahead already counted this command against a round budget.
            command
        } else {
            self.try_dequeue(remaining)?
        };
        self.admitted_intents += usize::from(command.pcm_intent);
        let mut command = command.command;
        if matches!(command, AudioCommand::Seek { .. } | AudioCommand::Speed(_)) {
            while let Ok(queued) = self.try_dequeue(remaining) {
                if !matches!(
                    (&command, &queued.command),
                    (AudioCommand::Seek { .. }, AudioCommand::Seek { .. })
                        | (AudioCommand::Speed(_), AudioCommand::Speed(_))
                ) {
                    self.pending = Some(queued);
                    break;
                }
                command = queued.command;
                self.admitted_intents += usize::from(queued.pcm_intent);
            }
        }
        Ok(command)
    }
}

#[derive(Default)]
enum OpeningInput {
    #[default]
    File,
    Pcm(super::PcmAudio),
    Loading(FileLoad),
}

// Only the worker owns an unfinished decoder and can commit its opening.
// A file intake result is private to this opening, even if two use the same path.
struct Opening {
    path: PathBuf,
    input: OpeningInput,
    range: Option<super::PlaybackRange>,
    decoder_hint: DecoderHint,
    generation: u64,
    metadata: Arc<PlaybackMetadata>,
    start: f64,
    // Defer source-specific validation until its actual backend/timebase is known.
    pending_seek: Option<(f64, u64)>,
    paused: bool,
    source: Option<Source>,
    source_info: Option<super::MediaInfo>,
    listened_seconds: f64,
    graph: Option<GraphRunner>,
    expected_identity: Option<super::SourceIdentity>,
}

impl Opening {
    fn poll(
        &mut self,
        buffer_len: usize,
        ffmpeg_enabled: bool,
        file_loader: &FileLoader,
    ) -> anyhow::Result<bool> {
        if self.source.is_none() {
            let source = if matches!(self.input, OpeningInput::Pcm(_)) {
                let OpeningInput::Pcm(pcm) = std::mem::take(&mut self.input) else {
                    unreachable!();
                };
                Source::from_pcm(pcm, self.start)?
            } else {
                let input = match &mut self.input {
                    OpeningInput::Loading(load) => match load.poll()? {
                        Some(input) => input,
                        None => return Ok(false),
                    },
                    OpeningInput::File => {
                        let path = self.path.clone();
                        let hint = self.decoder_hint;
                        self.input =
                            OpeningInput::Loading(file_loader.start(move |cancelled| {
                                FileInput::read_path(&path, hint, Some(cancelled))
                            })?);
                        return Ok(false);
                    }
                    OpeningInput::Pcm(_) => unreachable!(),
                };
                let source = Source::begin_open_from_input(
                    &self.path,
                    input,
                    buffer_len,
                    self.decoder_hint,
                    ffmpeg_enabled,
                    SourceSelection {
                        range: self.range,
                        start: self.start,
                    },
                )?;
                if let Some(expected) = self.expected_identity
                    && source.identity() != expected
                {
                    anyhow::bail!(
                        "Opened source differs from the source admitted for graph audition"
                    );
                }
                source
            };
            self.input = OpeningInput::File;
            self.source = Some(source);
        }
        if let Some((seconds, _)) = self.pending_seek {
            self.source.as_mut().unwrap().seek(seconds)?;
            self.start = seconds;
            self.pending_seek = None;
        }
        self.source.as_mut().unwrap().poll_open()
    }

    fn opening_wait(&self) -> Option<&Receiver<()>> {
        if let OpeningInput::Loading(load) = &self.input {
            Some(load.ready())
        } else {
            self.source.as_ref().and_then(Source::opening_wait)
        }
    }

    fn uses_ffmpeg(&self) -> bool {
        self.source.as_ref().map_or(
            !matches!(self.input, OpeningInput::Pcm(_)) && self.decoder_hint == DecoderHint::Ffmpeg,
            Source::uses_ffmpeg,
        )
    }
}

pub(super) struct Worker {
    commands: CommandInbox,
    admission: Arc<Mutex<AudioAdmission>>,
    commands_ready: Receiver<()>,
    events: async_channel::Sender<AudioEvent>,
    shutdown: AudioShutdownReceiver,
    analyzer: Arc<PcmControl>,
    playback: Option<Playback>,
    opening: Option<Opening>,
    file_loader: FileLoader,
    device: Option<String>,
    volume: f32,
    speed: super::PlaybackSpeed,
    replaygain_enabled: bool,
    replaygain_peak_policy: rivu_format::config::ReplayGainPeakPolicy,
    media_read_buffer_len: usize,
    visualization_enabled: bool,
    ffmpeg_enabled: bool,
    pipewire_auto_mix: bool,
    equalizer: Arc<EqualizerConfig>,
    last_snapshot: AudioSnapshot,
    seek_revision: u64,
    progress: Instant,
    last_progress: Option<(u64, u64, f64, f64)>,
    diagnostics_at: Instant,
    diagnostics_dirty: bool,
}
impl Worker {
    pub(super) fn new(
        commands: async_channel::Receiver<QueuedAudioCommand>,
        admission: Arc<Mutex<AudioAdmission>>,
        commands_ready: Receiver<()>,
        events: async_channel::Sender<AudioEvent>,
        shutdown: AudioShutdownReceiver,
        analyzer: Arc<PcmControl>,
        media_read_buffer_len: usize,
    ) -> Self {
        Self {
            commands: CommandInbox {
                receiver: commands,
                pending: None,
                admitted_intents: 0,
            },
            admission,
            commands_ready,
            events,
            shutdown,
            analyzer,
            playback: None,
            opening: None,
            file_loader: FileLoader::default(),
            device: None,
            volume: 0.7,
            speed: super::PlaybackSpeed::NORMAL,
            replaygain_enabled: false,
            replaygain_peak_policy: rivu_format::config::ReplayGainPeakPolicy::Off,
            media_read_buffer_len,
            visualization_enabled: true,
            ffmpeg_enabled: false,
            pipewire_auto_mix: true,
            equalizer: Arc::new(EqualizerConfig::default()),
            last_snapshot: AudioSnapshot::default(),
            seek_revision: 0,
            progress: Instant::now(),
            last_progress: None,
            diagnostics_at: Instant::now(),
            diagnostics_dirty: true,
        }
    }
    fn event(&self, event: AudioEvent) {
        if let Some(send) = deliver_event(&self.events, &self.shutdown.events, event) {
            futures::executor::block_on(send);
        }
    }
    fn stop(&mut self) -> AudioSnapshot {
        self.analyzer.stop();
        if let Some(opening) = self.opening.take() {
            self.last_snapshot = AudioSnapshot {
                generation: opening.generation,
                position_seconds: opening.start,
                listened_seconds: opening.listened_seconds,
            };
        }
        if let Some(mut playback) = self.playback.take() {
            self.last_snapshot = playback.close();
            self.event(AudioEvent::OutputDiagnostics(Arc::new(
                playback.output_diagnostics(self.volume),
            )));
        }
        self.last_snapshot
    }
    fn refresh_pcm(&self) {
        self.analyzer.set_playback_active(
            self.playback
                .as_ref()
                .is_some_and(|playback| !playback.paused()),
        );
    }
    fn begin_opening(
        &mut self,
        path: PathBuf,
        selection: SourceSelection,
        decoder_hint: DecoderHint,
        metadata: Arc<PlaybackMetadata>,
        generation: u64,
        paused: bool,
    ) -> &mut Opening {
        self.stop();
        self.seek_revision = 0;
        self.opening.insert(Opening {
            path,
            input: OpeningInput::File,
            range: selection.range,
            start: selection.start,
            decoder_hint,
            metadata,
            generation,
            paused,
            pending_seek: None,
            source: None,
            source_info: None,
            listened_seconds: 0.0,
            graph: None,
            expected_identity: None,
        })
    }
    fn command(&mut self, command: AudioCommand) -> bool {
        self.diagnostics_dirty |= matches!(
            &command,
            AudioCommand::Load { .. }
                | AudioCommand::Audition { .. }
                | AudioCommand::GraphAudition { .. }
                | AudioCommand::Metadata { .. }
                | AudioCommand::Pause(_)
                | AudioCommand::Seek { .. }
                | AudioCommand::Volume(_)
                | AudioCommand::Speed(_)
                | AudioCommand::ReplayGain { .. }
                | AudioCommand::Equalizer(_)
                | AudioCommand::OutputSettings { .. }
        );
        match command {
            AudioCommand::Shutdown => {
                self.stop();
                return false;
            }
            AudioCommand::Stop => {
                self.stop();
            }
            AudioCommand::StopAndSnapshot(reply) => {
                let snapshot = self.stop();
                // Completion belongs to the source, not to the lifetime of its waiter.
                self.event(AudioEvent::DecoderStopped { snapshot });
                let _ = reply.send(snapshot);
            }
            AudioCommand::VisualizationEnabled(enabled) => {
                self.analyzer.set_visualization_enabled(enabled);
                self.visualization_enabled = enabled;
                if let Some(playback) = self.playback.as_mut() {
                    playback.set_visualization_enabled(enabled);
                }
                self.refresh_pcm();
            }
            AudioCommand::VisualizationSignal(signal) => {
                self.analyzer.set_signal(signal);
                if let Some(playback) = self.playback.as_mut() {
                    playback.set_signal(self.analyzer.signal());
                }
            }
            AudioCommand::RenderSnapshot(reply) => {
                let snapshot = if let Some(playback) = &self.playback {
                    Ok(Some(playback.render_snapshot()))
                } else if self.opening.is_some() {
                    Err(
                        "Audio source is still opening; try the explicit scan again after it opens"
                            .to_owned(),
                    )
                } else {
                    Ok(None)
                };
                let _ = reply.send(snapshot);
            }
            AudioCommand::FfmpegEnabled(enabled) => {
                self.ffmpeg_enabled = enabled;
                if !enabled
                    && let Some(source) = self
                        .opening
                        .as_mut()
                        .and_then(|opening| opening.source.as_mut())
                {
                    source.disable_opening_fallback();
                }
                if !enabled && self.opening.as_ref().is_some_and(Opening::uses_ffmpeg) {
                    let snapshot = self.stop();
                    self.event(AudioEvent::DecoderStopped { snapshot });
                }
                if !enabled && self.playback.as_ref().is_some_and(Playback::uses_ffmpeg) {
                    let snapshot = self.stop();
                    self.event(AudioEvent::DecoderStopped { snapshot });
                }
            }
            AudioCommand::MediaReadBuffer(mebibytes) => {
                self.media_read_buffer_len = mebibytes as usize * super::BYTES_PER_MEBIBYTE;
            }
            AudioCommand::Volume(volume) => {
                self.volume = volume;
                if let Some(playback) = &self.playback {
                    playback.set_volume(volume);
                }
            }
            AudioCommand::Speed(speed) => {
                self.speed = speed;
                if self
                    .playback
                    .as_mut()
                    .is_some_and(|playback| playback.set_speed(speed))
                    && let Err(error) = self.reopen(None)
                {
                    self.fail(error);
                }
            }
            AudioCommand::ReplayGain {
                enabled,
                peak_policy,
            } => {
                self.replaygain_enabled = enabled;
                self.replaygain_peak_policy = peak_policy;
                if let Some(playback) = self.playback.as_mut() {
                    playback.set_replaygain(enabled, peak_policy, self.volume);
                }
            }
            AudioCommand::Equalizer(config) => {
                self.equalizer = Arc::clone(&config);
                let result = config
                    .validate()
                    .map_err(anyhow::Error::from)
                    .and_then(|()| {
                        if let Some(playback) = self.playback.as_mut() {
                            playback.set_equalizer(&config)
                        } else {
                            Ok(())
                        }
                    });
                if let Err(error) = result {
                    self.event(AudioEvent::EqualizerSettingsFailed {
                        generation: self
                            .playback
                            .as_ref()
                            .map(Playback::generation)
                            .or_else(|| self.opening.as_ref().map(|opening| opening.generation)),
                        config,
                        message: format!("{error:#}"),
                    });
                }
            }
            AudioCommand::Audition {
                path,
                pcm,
                range,
                decoder_hint,
                source_info,
                metadata,
                generation,
                start_seconds,
                paused,
                listened_seconds,
            } => {
                let opening = self.begin_opening(
                    path,
                    SourceSelection {
                        range,
                        start: start_seconds,
                    },
                    decoder_hint,
                    metadata,
                    generation,
                    paused,
                );
                opening.input = pcm.map_or(OpeningInput::File, OpeningInput::Pcm);
                opening.source_info = source_info;
                opening.listened_seconds = listened_seconds;
            }
            AudioCommand::GraphAudition {
                path,
                pcm,
                expected_identity,
                range,
                decoder_hint,
                source_info,
                metadata,
                generation,
                start_seconds,
                paused,
                listened_seconds,
                runner,
            } => {
                let opening = self.begin_opening(
                    path,
                    SourceSelection {
                        range,
                        start: start_seconds,
                    },
                    decoder_hint,
                    metadata,
                    generation,
                    paused,
                );
                opening.input = pcm.map_or(OpeningInput::File, OpeningInput::Pcm);
                opening.source_info = source_info;
                opening.listened_seconds = listened_seconds;
                opening.graph = Some(*runner);
                opening.expected_identity = Some(expected_identity);
            }
            AudioCommand::Load {
                path,
                range,
                decoder_hint,
                generation,
                metadata,
                start_seconds,
                paused,
            } => {
                self.begin_opening(
                    path,
                    SourceSelection {
                        range,
                        start: start_seconds,
                    },
                    decoder_hint,
                    metadata,
                    generation,
                    paused,
                );
            }
            AudioCommand::Metadata {
                generation,
                metadata,
            } => {
                if let Some(opening) = self.opening.as_mut()
                    && opening.generation == generation
                {
                    opening.metadata = metadata;
                } else if let Some(playback) = self.playback.as_mut()
                    && playback.generation() == generation
                    && let Err(error) = playback.set_metadata(metadata, self.volume)
                {
                    self.fail(error);
                }
            }
            AudioCommand::Pause(paused) => {
                if let Some(opening) = self.opening.as_mut() {
                    opening.paused = paused;
                }
                if let Some(playback) = self.playback.as_mut() {
                    playback.pause(paused);
                }
                self.refresh_pcm();
            }
            AudioCommand::Seek { seconds, revision } => {
                // Rejection also settles an intent: subsequent positions belong
                // to that correction, not to any older queued progress.
                self.seek_revision = revision;
                let result = if let Some(opening) = self.opening.as_mut() {
                    super::validate_seek_position(seconds)
                        .and_then(|()| {
                            super::validate_seek_position(
                                opening.range.map_or(0.0, |range| range.start_seconds) + seconds,
                            )
                        })
                        .map_err(anyhow::Error::from)
                        .and_then(|()| {
                            if let Some(source) = opening.source.as_mut() {
                                source.seek(seconds)?;
                                opening.start = seconds;
                            } else {
                                opening.pending_seek = Some((seconds, revision));
                            }
                            Ok(())
                        })
                } else {
                    self.reopen(Some(seconds))
                };
                if let Err(error) = result {
                    if error.is::<super::SeekRejected>() {
                        self.reject_seek(revision, error);
                    } else {
                        self.fail(error);
                    }
                }
            }
            AudioCommand::OutputSettings {
                request,
                device,
                auto_mix,
            } => {
                let device_changed = self.device != device;
                let mix_changed = self.pipewire_auto_mix != auto_mix;
                // An explicit device re-selection can retry validation while idle.
                // Startup initialization (request zero) does not retry unchanged output.
                let idle_apply = self.playback.is_none() && self.opening.is_none() && request != 0;
                if device_changed || mix_changed || idle_apply {
                    // Desired settings survive failure; later loads must not use the old sink.
                    self.device = device;
                    self.pipewire_auto_mix = auto_mix;
                    let result = if self.playback.is_some() {
                        // The replacement stream resolves its target against fresh inventory.
                        self.reopen(None)
                    } else if device_changed || idle_apply {
                        validate_device(self.device.as_deref())
                    } else {
                        Ok(())
                    };
                    if let Err(error) = result {
                        if self.playback.is_some() || self.opening.is_some() {
                            // This generation was stopped, even if a newer
                            // device request supersedes the failed setting.
                            self.fail(error);
                        } else {
                            self.event(AudioEvent::OutputSettingsFailed {
                                request,
                                device: self.device.clone(),
                                auto_mix,
                                message: format!("{error:#}"),
                            });
                        }
                    }
                }
            }
        }
        true
    }
    fn reopen(&mut self, target: Option<f64>) -> anyhow::Result<()> {
        if let Some(playback) = self.playback.as_mut() {
            playback.restart_output(
                target,
                self.device.as_deref(),
                self.volume,
                self.pipewire_auto_mix,
                &self.analyzer,
            )?;
            self.refresh_pcm();
        } else if target.is_some() {
            anyhow::bail!("Cannot seek: no active playback");
        }
        Ok(())
    }
    fn reject_seek(&self, revision: u64, error: anyhow::Error) {
        let snapshot = if let Some(opening) = &self.opening {
            AudioSnapshot {
                generation: opening.generation,
                position_seconds: opening.start,
                listened_seconds: opening.listened_seconds,
            }
        } else if let Some(playback) = &self.playback {
            AudioSnapshot {
                generation: playback.generation(),
                position_seconds: playback.position(),
                listened_seconds: playback.heard(),
            }
        } else {
            return;
        };
        self.event(AudioEvent::SeekRejected {
            revision,
            snapshot,
            message: format!("{error:#}"),
        });
    }

    fn fail(&mut self, error: anyhow::Error) {
        let generation = self.stop().generation;
        self.event(AudioEvent::Failed {
            generation,
            kind: failure_kind(&error),
            message: format!("{error:#}"),
        });
    }
    fn poll_opening(&mut self) {
        let Some(opening) = self.opening.as_mut() else {
            return;
        };
        let generation = opening.generation;
        let result = opening.poll(
            self.media_read_buffer_len,
            self.ffmpeg_enabled,
            &self.file_loader,
        );
        // Shutdown may disconnect during a single, non-interruptible backend
        // call. Do not create output or publish completion after cancellation.
        if matches!(
            self.shutdown.signal.try_recv(),
            Err(crossbeam_channel::TryRecvError::Disconnected)
        ) {
            self.stop();
            return;
        }
        match result {
            Ok(false) => {}
            Ok(true) => {
                let opening = self.opening.take().unwrap();
                self.last_snapshot = AudioSnapshot {
                    generation,
                    position_seconds: opening.start,
                    listened_seconds: opening.listened_seconds,
                };
                let result = Playback::from_source(
                    opening.source.unwrap(),
                    PlaybackOptions {
                        path: opening.path,
                        range: opening.range,
                        generation,
                        metadata: opening.metadata,
                        start: opening.start,
                        paused: opening.paused,
                        device: self.device.clone(),
                        volume: self.volume,
                        replaygain_enabled: self.replaygain_enabled,
                        replaygain_peak_policy: self.replaygain_peak_policy,
                        pipewire_auto_mix: self.pipewire_auto_mix,
                        visualization_enabled: self.visualization_enabled,
                        equalizer: Arc::clone(&self.equalizer),
                        source_info: opening.source_info,
                        listened_seconds: opening.listened_seconds,
                        graph: opening.graph,
                        speed: self.speed,
                    },
                    &self.analyzer,
                );
                if matches!(
                    self.shutdown.signal.try_recv(),
                    Err(crossbeam_channel::TryRecvError::Disconnected)
                ) {
                    if let Ok(mut playback) = result {
                        playback.close();
                    }
                    return;
                }
                match result {
                    Ok(playback) => {
                        self.event(AudioEvent::Started {
                            generation,
                            info: playback.info().clone(),
                        });
                        self.playback = Some(playback);
                        self.refresh_pcm();
                        self.diagnostics_dirty = true;
                    }
                    Err(error) => self.event(AudioEvent::Failed {
                        generation,
                        kind: failure_kind(&error),
                        message: format!("{error:#}"),
                    }),
                }
            }
            Err(error)
                if error.is::<super::SeekRejected>()
                    && self.opening.as_ref().is_some_and(|opening| {
                        opening.source.is_some() && opening.pending_seek.is_some()
                    }) =>
            {
                let (_, revision) = self.opening.as_mut().unwrap().pending_seek.take().unwrap();
                self.reject_seek(revision, error);
            }
            Err(error) => self.fail(error),
        }
    }

    fn finish_traversal(&mut self) {
        let playback = self.playback.as_ref().expect("finished playback");
        // Return to the next control round if a seek beat this traversal's
        // EOF. Never hold admission across device close or event delivery.
        if !self
            .admission
            .lock()
            .claim_eof(playback.generation(), self.seek_revision)
        {
            return;
        }
        let bitrate_bps = playback.completed_bitrate();
        let completed_duration = playback.completed_duration();
        let AudioSnapshot {
            generation,
            position_seconds,
            listened_seconds,
        } = self.stop();
        self.event(AudioEvent::Progress {
            generation,
            seek_revision: self.seek_revision,
            position_seconds,
            listened_seconds,
        });
        self.event(AudioEvent::Ended {
            generation,
            completed_duration,
            bitrate_bps,
        });
    }

    fn control_round(&mut self) -> bool {
        self.control_commands(MAX_COMMANDS_PER_ROUND)
    }

    fn control_commands(&mut self, mut remaining: usize) -> bool {
        if matches!(
            self.shutdown.signal.try_recv(),
            Err(crossbeam_channel::TryRecvError::Disconnected)
        ) {
            self.stop();
            return false;
        }
        while let Ok(command) = self.commands.try_recv_round(&mut remaining) {
            if matches!(
                self.shutdown.signal.try_recv(),
                Err(crossbeam_channel::TryRecvError::Disconnected)
            ) {
                self.stop();
                return false;
            }
            self.analyzer
                .apply_audio_intents(std::mem::take(&mut self.commands.admitted_intents) as u64);
            if !self.command(command) {
                return false;
            }
        }
        if self.commands.receiver.is_closed() && !self.commands.has_ready() {
            self.stop();
            return false;
        }
        true
    }

    fn opening_round(&mut self) -> bool {
        if self.opening.as_ref().is_some_and(|opening| {
            opening.source.is_none() && !matches!(opening.input, OpeningInput::Pcm(_))
        }) {
            // Only catch up to commands already queued; producers cannot extend this round.
            let queued = self.commands.receiver.len();
            if !self.control_commands(queued) {
                return false;
            }
        }
        self.poll_opening();
        true
    }

    pub(super) fn run(mut self) {
        loop {
            if !self.control_round() {
                return;
            }
            if self.opening.is_some() {
                if !self.opening_round() {
                    return;
                }
                if let Some(ready) = self.opening.as_ref().and_then(Opening::opening_wait)
                    && !self.commands.has_ready()
                {
                    select! {
                        recv(self.shutdown.signal) -> _ => break,
                        recv(self.commands_ready) -> wake => if wake.is_err() { break; },
                        recv(ready) -> _ => {},
                    }
                }
                continue;
            }
            if self.playback.is_none() {
                if self.commands.has_ready() {
                    continue;
                }
                select! {
                    recv(self.shutdown.signal) -> _ => break,
                    recv(self.commands_ready) -> wake => if wake.is_err() { break; },
                }
                continue;
            }
            // Fatal backend errors must still be delivered while paused,
            // and must not be hidden by an otherwise completed drain.
            if let Ok(error) = self.playback.as_ref().unwrap().errors().try_recv() {
                self.fail(anyhow!(error));
                continue;
            }
            // Read only the current output's state after processing commands.
            // Reopening reads the system default afresh rather than acting on
            // an old device name carried by a notification.
            if self.playback.as_ref().unwrap().default_target_changed() {
                if let Err(error) = self.reopen(None) {
                    self.fail(error);
                } else {
                    self.diagnostics_dirty = true;
                }
                continue;
            }
            let refill_ready = match self.playback.as_mut().unwrap().fill() {
                Ok(ready) => ready,
                Err(error) => {
                    self.fail(error);
                    continue;
                }
            };
            let playback = self.playback.as_ref().unwrap();
            if playback.paused() || self.progress.elapsed() >= Duration::from_millis(100) {
                let snapshot = (
                    playback.generation(),
                    self.seek_revision,
                    playback.position(),
                    playback.heard(),
                );
                if self.last_progress != Some(snapshot) {
                    self.event(AudioEvent::Progress {
                        generation: snapshot.0,
                        seek_revision: snapshot.1,
                        position_seconds: snapshot.2,
                        listened_seconds: snapshot.3,
                    });
                    self.last_progress = Some(snapshot);
                }
                self.progress = Instant::now();
            }
            if (self.diagnostics_dirty
                && (self.playback.as_ref().unwrap().paused()
                    || self.diagnostics_at.elapsed() >= Duration::from_millis(100)))
                || self.diagnostics_at.elapsed() >= Duration::from_secs(1)
            {
                let state = self
                    .playback
                    .as_mut()
                    .unwrap()
                    .output_diagnostics(self.volume);
                self.diagnostics_dirty = self
                    .events
                    .try_send(AudioEvent::OutputDiagnostics(Arc::new(state)))
                    .is_err();
                self.diagnostics_at = Instant::now();
            }
            if self.playback.as_ref().unwrap().finished() {
                self.finish_traversal();
                continue;
            }
            // Neither a command-budget yield nor a partial refill needs a timer.
            if self.commands.has_ready() || refill_ready {
                continue;
            }
            let playback = self.playback.as_ref().unwrap();
            let notifications = playback.notifications().clone();
            // Pause waits for commands or output notifications (route changes,
            // backend errors and the final device-clock tail).
            // Stable paused playback never schedules a status/GUI polling tick.
            if playback.paused() {
                select! {
                    recv(self.shutdown.signal) -> _ => break,
                    recv(self.commands_ready) -> wake => if wake.is_err() { break; },
                    recv(notifications) -> _ => {},
                }
            } else {
                let deadline = playback
                    .refill_delay()
                    .min(Duration::from_millis(100).saturating_sub(self.progress.elapsed()));
                select! {
                    recv(self.shutdown.signal) -> _ => break,
                    recv(self.commands_ready) -> wake => if wake.is_err() { break; },
                    recv(notifications) -> _ => {},
                    default(deadline) => {},
                }
            }
        }
        self.stop();
    }
}

// Backpressure stays on the scheduling thread, never the real-time callback.
// The bounded channel cannot silently lose lifecycle events while a receiver
// remains connected. Shutdown explicitly cancels a blocked send.
fn deliver_event<'a>(
    events: &'a async_channel::Sender<AudioEvent>,
    shutdown: &'a async_channel::Receiver<()>,
    event: AudioEvent,
) -> Option<impl Future<Output = ()> + 'a> {
    if matches!(event, AudioEvent::Progress { .. }) {
        let _ = events.try_send(event);
        return None;
    }
    Some(async move {
        let cancelled = shutdown.recv().fuse();
        let send = events.send(event).fuse();
        futures::pin_mut!(cancelled, send);
        futures::select_biased! {
            _ = cancelled => {},
            _ = send => {},
        }
    })
}
fn failure_kind(error: &anyhow::Error) -> AudioFailureKind {
    if super::source::is_source_failure(error) {
        AudioFailureKind::Source
    } else {
        AudioFailureKind::Other
    }
}

#[cfg(test)]
mod tests;
