use anyhow::{Context, Result};
use futures::Stream;
use rivu::config::{Config, ConfigPersistence};
use rivu_audio::{
    AudioCommand, AudioEngine, AudioEvent, PlaybackMetadata, PlaybackSpeed, SeekAfterEnd,
};
use rivu_presentation::audition::{AuditionCommand, AuditionEvent};
use std::{
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

#[cfg(feature = "tui")]
pub(super) fn run_terminal(path: PathBuf, config_path: &Path) -> Result<()> {
    let config = Config::load(config_path)?;
    rivu_tui::run_audition(&path, &config.ui_language, || {
        connect(Rc::new(start(path.clone(), &config)?), path.clone())
    })
}

#[cfg(feature = "gui")]
pub(super) fn run_window(path: PathBuf, config_path: &Path) -> Result<()> {
    // Retain the engine until the window loop returns. Its destructor joins
    // the worker and must not block GPUI while handling a window event.
    let mut owner = None;
    let (config, loaded) = match Config::load(config_path) {
        Ok(config) => (config, Ok(())),
        Err(error) => (Config::default(), Err(error)),
    };
    let source = (|| {
        loaded?;
        let engine = Rc::new(start(path.clone(), &config)?);
        owner = Some(Rc::clone(&engine));
        connect(engine, path.clone())
    })();
    let result = rivu_gui::run_audition(path, config, source);
    drop(owner);
    result
}

fn connect(
    engine: Rc<AudioEngine>,
    path: PathBuf,
) -> Result<(
    impl Stream<Item = AuditionEvent>,
    impl Fn(AuditionCommand) -> Result<bool>,
)> {
    let events = engine
        .events
        .clone()
        .context("Audio event receiver unavailable")?;
    let events = futures::stream::unfold(events, |events| async move {
        loop {
            let event = match events.recv().await.ok()? {
                AudioEvent::Started { info, .. } => AuditionEvent::Started(info.duration),
                AudioEvent::Progress {
                    seek_revision,
                    position_seconds,
                    ..
                } => AuditionEvent::Position {
                    revision: seek_revision,
                    seconds: position_seconds,
                },
                AudioEvent::SeekRejected {
                    revision, snapshot, ..
                } => AuditionEvent::Position {
                    revision,
                    seconds: snapshot.position_seconds,
                },
                AudioEvent::Ended { .. } => AuditionEvent::Ended,
                AudioEvent::Failed { message, .. }
                | AudioEvent::OutputSettingsFailed { message, .. }
                | AudioEvent::EqualizerSettingsFailed { message, .. } => {
                    AuditionEvent::Failed(message)
                }
                _ => continue,
            };
            return Some((event, events));
        }
    });
    let control = move |command| {
        let result = engine.send(match command {
            AuditionCommand::Pause(paused) => AudioCommand::Pause(paused),
            AuditionCommand::Seek { seconds, revision } => AudioCommand::Seek { seconds, revision },
            AuditionCommand::Stop => AudioCommand::Stop,
            AuditionCommand::Restart(generation) => {
                load(&engine, path.clone(), generation)?;
                return Ok(true);
            }
            AuditionCommand::Speed(speed) => {
                AudioCommand::Speed(PlaybackSpeed::new(speed).context("Invalid audition speed")?)
            }
        });
        match result {
            Ok(()) => Ok(true),
            Err(error) if error.is::<SeekAfterEnd>() => Ok(false),
            Err(error) => Err(error),
        }
    };
    Ok((events, control))
}

fn start(path: PathBuf, config: &Config) -> Result<AudioEngine> {
    let engine = AudioEngine::new(config.media_read_buffer_mib)?;
    engine.send(AudioCommand::VisualizationEnabled(false))?;
    engine.send(AudioCommand::Volume(config.volume))?;
    engine.send(AudioCommand::FfmpegEnabled(config.ffmpeg_enabled))?;
    engine.send(AudioCommand::OutputSettings {
        request: 0,
        device: None,
        auto_mix: config.pipewire_auto_mix,
    })?;
    load(&engine, path, 1)?;
    Ok(engine)
}

fn load(engine: &AudioEngine, path: PathBuf, generation: u64) -> Result<()> {
    engine.send(AudioCommand::Load {
        path,
        range: None,
        decoder_hint: Default::default(),
        metadata: Arc::new(PlaybackMetadata::default()),
        generation,
        start_seconds: 0.0,
        paused: false,
    })
}
