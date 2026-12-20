//! Session-bus MPRIS2 adapter. The application owns one media manager; this
//! module owns enable transitions, cancellable registration and publication.
//! Owned executor tasks cancel publication, drain accepted replies with a
//! deadline, then close the connection before application executor retirement.
//! Playback changes come from the core subscription, never a polling loop.
use rivu_audio::PlaybackSpeed;
use rivu_metadata::artwork::{Artwork, ArtworkIdentity, ArtworkManager};

use crate::{
    app::AppHandle,
    core::{CoreHandle, RevisionInterest},
    execution::BlockingExecutor,
    projection::MprisSnapshot,
};
use anyhow::{Context, Result, anyhow};
use futures::{FutureExt, channel::oneshot};
use rivu_presentation::time::display_duration;
use rivu_protocol::AppCommand;
use rivu_protocol::model::{Command, PlaybackStatus, RepeatMode, Track};
use std::{
    collections::HashMap,
    panic::AssertUnwindSafe,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use zbus::{
    Connection, ObjectPath, OwnedVariant, Str, Variant, connection::Builder, fdo,
    object_server::SignalEmitter,
};

const BUS_NAME: &str = "org.mpris.MediaPlayer2.rivu";
const OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
const NO_TRACK: &str = "/org/mpris/MediaPlayer2/TrackList/NoTrack";
const MICROS_PER_SECOND: f64 = 1_000_000.0;
type Metadata = HashMap<String, OwnedVariant>;

pub(crate) struct MprisController {
    stop: Option<oneshot::Sender<()>>,
    worker: Option<async_executor::Task<()>>,
}

impl MprisController {
    pub(crate) fn start(
        handle: CoreHandle,
        app: AppHandle,
        artwork: Arc<ArtworkManager>,
        executor: &Arc<async_executor::Executor<'static>>,
        workers: Arc<BlockingExecutor>,
    ) -> Self {
        let changes = handle.subscribe_revisions(RevisionInterest::MprisService);
        let service_executor = Arc::clone(executor);
        let (stop, stopped) = oneshot::channel();
        let worker = executor.spawn(async move {
            let mut stopped = stopped.fuse();
            let mut service: Option<Mpris> = None;
            let mut registration: Option<Registration> = None;
            let mut observed_intent = None;
            loop {
                let state = handle.mpris_service_state();
                if state.shutting_down {
                    break;
                }
                let intent = (state.enabled, state.enable_generation);
                if observed_intent != Some(intent) {
                    // Consume before registration: a failed attempt is not a retry intent.
                    observed_intent = Some(intent);
                    if let Some(pending) = registration.take() {
                        pending.cancel().await;
                    }
                    if let Some(active) = service.take() {
                        active.retire().await;
                    }
                    // Retirement may outlive disable/re-enable or shutdown.
                    let current = handle.mpris_service_state();
                    if current.shutting_down
                        || (current.enabled, current.enable_generation) != intent
                    {
                        continue;
                    }
                    if state.enabled {
                        registration = Some(Registration::spawn(
                            &service_executor,
                            register(handle.clone(), app.clone(), Arc::clone(&artwork)),
                        ));
                    } else {
                        handle.report_mpris_status("Desktop media controls disabled".to_owned());
                    }
                }
                let event = {
                    let registered = async {
                        match registration.as_mut() {
                            Some(pending) => pending.result().await,
                            None => futures::future::pending().await,
                        }
                    }
                    .fuse();
                    let failed = async {
                        match service.as_mut() {
                            Some(active) => active.failure().await,
                            None => futures::future::pending().await,
                        }
                    }
                    .fuse();
                    futures::pin_mut!(registered, failed);
                    futures::select_biased! {
                        _ = stopped => break,
                        changed = changes.recv().fuse() => {
                            if changed.is_err() {
                                break;
                            }
                            continue;
                        }
                        failure = failed => Err(failure),
                        connection = registered => Ok(connection),
                    }
                };
                let connection = match event {
                    Ok(connection) => connection,
                    Err(failure) => {
                        if let Some(active) = service.take() {
                            active
                                .retire_failed(&handle, failure, observed_intent)
                                .await;
                        }
                        continue;
                    }
                };
                registration = None;
                // Reconcile intent again: registration may finish with
                // disable or shutdown already queued by the core.
                let state = handle.mpris_service_state();
                let current_attempt = state.enabled
                    && !state.shutting_down
                    && observed_intent == Some((true, state.enable_generation));
                match connection {
                    Ok(connection) if current_attempt => {
                        service = Some(Mpris::start(
                            connection,
                            handle.clone(),
                            app.clone(),
                            Arc::clone(&artwork),
                            &service_executor,
                            Arc::clone(&workers),
                        ));
                    }
                    Ok(connection) => retire_connection(connection).await,
                    Err(error) if current_attempt => {
                        handle.report_mpris_status(format!("MPRIS unavailable: {error:#}"));
                    }
                    Err(_) => {}
                }
            }
            if let Some(pending) = registration {
                pending.cancel().await;
            }
            if let Some(active) = service {
                active.retire().await;
            }
        });
        Self {
            stop: Some(stop),
            worker: Some(worker),
        }
    }
}

impl Drop for MprisController {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            // App owns this boundary, outside GPUI and before executor stop.
            if async_io::block_on(AssertUnwindSafe(worker).catch_unwind()).is_err() {
                tracing::warn!("mpris_manager_task_panicked");
            }
        }
    }
}

/// Every registration attempt is owned, including cancellation during connect,
/// authentication or name acquisition. Completed connections still drain replies.
struct Registration {
    worker: async_executor::Task<Result<Connection>>,
}

impl Registration {
    fn spawn(
        executor: &Arc<async_executor::Executor<'static>>,
        attempt: impl Future<Output = Result<Connection>> + Send + 'static,
    ) -> Self {
        Self {
            worker: executor.spawn(attempt),
        }
    }

    async fn result(&mut self) -> Result<Connection> {
        AssertUnwindSafe(&mut self.worker)
            .catch_unwind()
            .await
            .unwrap_or_else(|_| Err(anyhow!("MPRIS registration task panicked")))
    }

    async fn cancel(self) {
        match AssertUnwindSafe(self.worker.cancel()).catch_unwind().await {
            Ok(Some(Ok(connection))) => retire_connection(connection).await,
            Err(_) => tracing::warn!("mpris_registration_task_panicked"),
            Ok(_) => {}
        }
    }
}

async fn register(
    handle: CoreHandle,
    app: AppHandle,
    artwork: Arc<ArtworkManager>,
) -> Result<Connection> {
    // zbus's default-rt shares its native runtime and helper across work polled
    // by other executors; async-io drives our tasks/deadlines, not its reactor.
    // The builder uses DO_NOT_QUEUE: another Rivu must fail, not silently wait
    // for the name or replace the running player's controls. Setter errors are
    // deferred to build(), including session-address discovery failures.
    Builder::session()
        .name(BUS_NAME)
        .allow_name_replacements(false)
        .replace_existing_names(false)
        .method_timeout(Duration::from_secs(5))
        .serve_at(OBJECT_PATH, Root { app })
        .serve_at(
            OBJECT_PATH,
            Player {
                handle,
                artwork,
                artwork_result: parking_lot::Mutex::new(None),
            },
        )
        .build()
        .await
        .context("Registering org.mpris.MediaPlayer2.rivu")
}

enum ServiceFailure {
    Disconnected,
    Publication(zbus::Error),
    PublisherPanicked,
}

struct Mpris {
    connection: Connection,
    cancel: oneshot::Sender<()>,
    publisher: async_executor::Task<()>,
    publisher_failure: futures::future::Fuse<oneshot::Receiver<ServiceFailure>>,
}

impl Mpris {
    fn start(
        connection: Connection,
        handle: CoreHandle,
        app: AppHandle,
        artwork: Arc<ArtworkManager>,
        executor: &Arc<async_executor::Executor<'static>>,
        workers: Arc<BlockingExecutor>,
    ) -> Self {
        let updates = handle.subscribe_revisions(RevisionInterest::Mpris);
        // Subscribe before capturing the baseline so updates queued during
        // initial publication are still compared against what was sent.
        let initial = handle.mpris_snapshot();
        let initial_can_raise = app.can_raise();
        let (cancel, mut cancelled) = oneshot::channel();
        let (failure_notice, publisher_failure) = oneshot::channel();
        let bus = connection.clone();
        // Publish success before scheduling: an immediate bus-loss report must
        // never be overwritten by a publisher that has not started yet.
        handle.report_mpris_status("Connected to desktop media controls".to_owned());
        let publisher = executor.spawn(async move {
            let mut previous = initial;
            let mut previous_can_raise = initial_can_raise;
            let mut artwork_load = None;
            let publication = AssertUnwindSafe(async {
                let mut metadata = None;
                let mut loaded_artwork = None;
                if !publish_until_cancelled(
                    &mut cancelled,
                    publish_changes(
                        &bus,
                        None,
                        &previous,
                        &mut metadata,
                        &artwork,
                        previous_can_raise,
                    ),
                )
                .await?
                    || previous.shutting_down
                {
                    return Ok(());
                }
                loop {
                    if artwork_load.is_none() {
                        artwork_load = load_artwork(
                            &workers,
                            &handle.mpris_snapshot(),
                            &artwork,
                            &loaded_artwork,
                        );
                    }
                    let event = {
                        let completion = async {
                            match artwork_load.as_mut() {
                                Some(load) => (&mut load.completion).await,
                                None => futures::future::pending().await,
                            }
                        }
                        .fuse();
                        futures::pin_mut!(completion);
                        futures::select_biased! {
                            _ = (&mut cancelled).fuse() => break,
                            _ = bus.closed().fuse() => break,
                            update = updates.recv().fuse() => {
                                if update.is_err() { break; }
                                PublisherEvent::Revision
                            },
                            result = completion => PublisherEvent::Artwork(result),
                        }
                    };
                    match event {
                        PublisherEvent::Revision => {
                            let current = handle.mpris_snapshot();
                            // Selection changes release the old metadata lease even
                            // while another physical load still occupies the slot.
                            if !loaded_artwork.as_ref().is_some_and(|identity| {
                                current.current_track().is_some_and(|track| {
                                    identity.matches(crate::artwork_source(track))
                                })
                            }) {
                                loaded_artwork = None;
                            }
                            let current_can_raise = app.can_raise();
                            if !publish_until_cancelled(
                                &mut cancelled,
                                publish_changes(
                                    &bus,
                                    Some((&previous, previous_can_raise)),
                                    &current,
                                    &mut metadata,
                                    &artwork,
                                    current_can_raise,
                                ),
                            )
                            .await?
                            {
                                break;
                            }
                            if current.shutting_down {
                                break;
                            }
                            previous = current;
                            previous_can_raise = current_can_raise;
                        }
                        PublisherEvent::Artwork(result) => {
                            // Only physical completion frees this single-flight slot.
                            artwork_load = None;
                            if !publish_until_cancelled(&mut cancelled, async {
                                publish_artwork(
                                    &bus,
                                    &handle,
                                    result?,
                                    &mut metadata,
                                    &mut loaded_artwork,
                                )
                                .await
                            })
                            .await?
                            {
                                break;
                            }
                        }
                    }
                }
                Ok(())
            })
            .catch_unwind()
            .await;
            finish_publication(publication, failure_notice, artwork_load).await;
        });
        Self {
            connection,
            cancel,
            publisher,
            publisher_failure: publisher_failure.fuse(),
        }
    }

    async fn failure(&mut self) -> ServiceFailure {
        let publisher = async {
            match (&mut self.publisher_failure).await {
                Ok(failure) => failure,
                // Normal cancellation or shutdown doesn't report a failure.
                Err(_) => futures::future::pending().await,
            }
        }
        .fuse();
        futures::pin_mut!(publisher);
        futures::select_biased! {
            failure = publisher => failure,
            _ = self.connection.closed().fuse() => ServiceFailure::Disconnected,
        }
    }

    async fn retire_failed(
        self,
        handle: &CoreHandle,
        failure: ServiceFailure,
        observed_intent: Option<(bool, u64)>,
    ) {
        // Report before waiting for physical artwork retirement. The consumed
        // enable intent is unchanged, so recovery requires an explicit toggle.
        let state = handle.mpris_service_state();
        if state.enabled
            && !state.shutting_down
            && observed_intent == Some((true, state.enable_generation))
        {
            let message = match failure {
                ServiceFailure::Disconnected => {
                    "MPRIS unavailable: session bus disconnected".to_owned()
                }
                ServiceFailure::Publication(error) => format!("publisher stopped: {error}"),
                ServiceFailure::PublisherPanicked => {
                    "publisher stopped: publisher task panicked".to_owned()
                }
            };
            handle.report_mpris_status(message);
        }
        self.retire().await;
    }

    async fn retire(self) {
        let _ = self.cancel.send(());
        if AssertUnwindSafe(self.publisher)
            .catch_unwind()
            .await
            .is_err()
        {
            tracing::warn!("mpris_publisher_cleanup_panicked");
        }
        retire_connection(self.connection).await;
    }
}

async fn finish_publication(
    publication: std::thread::Result<zbus::Result<()>>,
    failure_notice: oneshot::Sender<ServiceFailure>,
    artwork_load: Option<ArtworkLoad>,
) {
    match publication {
        Ok(Ok(())) => (),
        Ok(Err(error)) => {
            tracing::warn!(error = %error, "mpris_publisher_stopped");
            // A socket write can fail before zbus's reader notices the disconnect.
            let failure = match error {
                zbus::Error::InputOutput(_) => ServiceFailure::Disconnected,
                error => ServiceFailure::Publication(error),
            };
            let _ = failure_notice.send(failure);
        }
        Err(_) => {
            tracing::warn!("mpris_publisher_task_panicked");
            let _ = failure_notice.send(ServiceFailure::PublisherPanicked);
        }
    }
    // Keep the waiter through physical completion even on panic or cancel.
    if let Some(load) = artwork_load {
        load.retire().await;
    }
}

/// Cancellation releases backpressured bus sends without detaching their task.
async fn publish_until_cancelled(
    cancelled: &mut oneshot::Receiver<()>,
    publication: impl Future<Output = zbus::Result<()>>,
) -> zbus::Result<bool> {
    let publication = publication.fuse();
    futures::pin_mut!(publication);
    futures::select_biased! {
        _ = cancelled.fuse() => Ok(false),
        result = publication => result.map(|()| true),
    }
}

async fn retire_connection(connection: Connection) {
    // zbus's native helper keeps bus I/O running while async-io drives deadlines.
    // Removing entry points and taking exclusive guards drains accepted Quit
    // acknowledgements: zbus holds read guards through sending method replies.
    if rivu_protocol::transport::timeout(Duration::from_secs(1), drain_interfaces(&connection))
        .await
        .is_err()
    {
        tracing::warn!("mpris_connection_drain_timed_out");
    }
    // Close all clones and release the name even when a peer retains a call.
    match rivu_protocol::transport::timeout(Duration::from_secs(1), connection.close()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(error = %error, "mpris_connection_close_failed"),
        Err(_) => tracing::warn!("mpris_connection_close_timed_out"),
    }
}

async fn drain_interfaces(connection: &Connection) {
    let server = connection.object_server();
    let root = server.interface::<_, Root>(OBJECT_PATH).await.ok();
    let player = server.interface::<_, Player>(OBJECT_PATH).await.ok();
    let _ = server.remove::<Root, _>(OBJECT_PATH).await;
    let _ = server.remove::<Player, _>(OBJECT_PATH).await;
    if let Some(root) = root {
        let _guard = root.get_mut().await;
    }
    if let Some(player) = player {
        let _guard = player.get_mut().await;
    }
}

struct Root {
    app: AppHandle,
}

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) -> fdo::Result<()> {
        if !self.app.can_raise() {
            return Err(fdo::Error::NotSupported(
                "Rivu has no graphical host".into(),
            ));
        }
        self.app.raise().map_err(|error| {
            if !self.app.can_raise() {
                fdo::Error::NotSupported("Rivu has no graphical host".into())
            } else {
                fdo::Error::Failed(error.to_string())
            }
        })
    }

    async fn quit(&self) -> fdo::Result<()> {
        let ack = self.app.request_ack_async(AppCommand::Shutdown).await;
        if ack.is_success() {
            Ok(())
        } else {
            Err(fdo::Error::Failed(
                ack.error().unwrap_or("Shutdown failed").into(),
            ))
        }
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn can_quit(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_raise(&self) -> bool {
        self.app.can_raise()
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn has_track_list(&self) -> bool {
        false
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn identity(&self) -> &str {
        "Rivu"
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn supported_uri_schemes(&self) -> Vec<&str> {
        Vec::new()
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn supported_mime_types(&self) -> Vec<&str> {
        Vec::new()
    }
}

struct Player {
    handle: CoreHandle,
    artwork: Arc<ArtworkManager>,
    artwork_result: parking_lot::Mutex<Option<Artwork>>,
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    async fn next(&self) -> fdo::Result<()> {
        request(&self.handle, Command::Next).await
    }

    async fn previous(&self) -> fdo::Result<()> {
        request(&self.handle, Command::Previous).await
    }

    async fn pause(&self) -> fdo::Result<()> {
        request(&self.handle, Command::Pause).await
    }

    async fn play_pause(&self) -> fdo::Result<()> {
        request(&self.handle, Command::Toggle).await
    }

    async fn stop(&self) -> fdo::Result<()> {
        request(&self.handle, Command::Stop).await
    }

    async fn play(&self) -> fdo::Result<()> {
        request(&self.handle, Command::Resume).await
    }

    async fn seek(&self, offset: i64) -> fdo::Result<()> {
        let Some(queue_id) = self.handle.mpris_snapshot().queue.current_id else {
            return Ok(());
        };
        acknowledge(self.handle.mpris_seek(queue_id, offset).await)
    }

    async fn set_position(&self, track_id: ObjectPath<'_>, position: i64) -> fdo::Result<()> {
        let Some(queue_id) = track_id
            .as_str()
            .strip_prefix("/org/mpris/MediaPlayer2/track/q")
            .and_then(|id| id.parse::<u64>().ok())
        else {
            return Ok(());
        };
        if track_id.as_str() != track_path(queue_id) {
            return Ok(());
        }
        acknowledge(self.handle.mpris_set_position(queue_id, position).await)
    }

    fn open_uri(&self, uri: &str) -> fdo::Result<()> {
        let _ = uri;
        Err(fdo::Error::NotSupported(
            "Import music into Rivu before playing it".into(),
        ))
    }

    #[zbus(signal)]
    async fn seeked(emitter: &SignalEmitter<'_>, position: i64) -> zbus::Result<()>;

    #[zbus(property)]
    fn playback_status(&self) -> &'static str {
        playback_status(self.handle.mpris_snapshot().playback.status)
    }

    // The core publisher owns change emission, including changes originating
    // from D-Bus. Disable automatic setter signals to avoid duplicates and
    // notifications for assignments that leave the actual value unchanged.
    #[zbus(property(emits_changed_signal = "false"))]
    fn loop_status(&self) -> &'static str {
        loop_status(self.handle.mpris_snapshot().playback.repeat)
    }

    #[zbus(property)]
    async fn set_loop_status(&self, value: &str) -> fdo::Result<()> {
        let mode = match value {
            "None" => RepeatMode::Off,
            "Track" => RepeatMode::One,
            "Playlist" => RepeatMode::All,
            _ => {
                return Err(fdo::Error::InvalidArgs(
                    "LoopStatus must be None, Track or Playlist".into(),
                ));
            }
        };
        request(&self.handle, Command::Repeat { mode }).await
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn rate(&self) -> f64 {
        self.handle.mpris_snapshot().playback.speed
    }

    #[zbus(property)]
    async fn set_rate(&self, value: f64) -> fdo::Result<()> {
        if !value.is_finite() {
            return Err(fdo::Error::InvalidArgs("Rate must be finite".into()));
        }
        // MPRIS requires Rate 0.0 to act as Pause; other values outside
        // MinimumRate..=MaximumRate saturate like Volume does.
        if value == 0.0 {
            return request(&self.handle, Command::Pause).await;
        }
        request(
            &self.handle,
            Command::Speed {
                value: value.clamp(PlaybackSpeed::MIN, PlaybackSpeed::MAX),
            },
        )
        .await
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn shuffle(&self) -> bool {
        self.handle.mpris_snapshot().playback.shuffle
    }

    #[zbus(property)]
    async fn set_shuffle(&self, enabled: bool) -> fdo::Result<()> {
        request(&self.handle, Command::Shuffle { enabled }).await
    }

    #[zbus(property)]
    fn metadata(&self) -> Metadata {
        let track = TrackMetadata::from_snapshot(&self.handle.mpris_snapshot(), &self.artwork);
        *self.artwork_result.lock() = track.as_ref().and_then(|track| track.art_url.clone());
        metadata_map(track.as_ref())
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn volume(&self) -> f64 {
        f64::from(self.handle.mpris_snapshot().playback.volume)
    }

    #[zbus(property)]
    async fn set_volume(&self, value: f64) -> fdo::Result<()> {
        if !value.is_finite() {
            return Err(fdo::Error::InvalidArgs("Volume must be finite".into()));
        }
        // MPRIS requires negative volume to mean mute; the core has no gain
        // above unity, so values above unity saturate at its actual maximum.
        request(
            &self.handle,
            Command::Volume {
                value: value.clamp(0.0, 1.0) as f32,
            },
        )
        .await
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        microseconds(self.handle.mpris_snapshot().playback.position)
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn minimum_rate(&self) -> f64 {
        PlaybackSpeed::MIN
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn maximum_rate(&self) -> f64 {
        PlaybackSpeed::MAX
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        can_go_next(&self.handle.mpris_snapshot())
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        can_go_previous(&self.handle.mpris_snapshot())
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        can_play(&self.handle.mpris_snapshot())
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        can_pause(&self.handle.mpris_snapshot())
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        can_seek(&self.handle.mpris_snapshot())
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn can_control(&self) -> bool {
        true
    }
}

async fn request(handle: &CoreHandle, command: Command) -> fdo::Result<()> {
    acknowledge(handle.request_ack(command).await)
}

fn acknowledge(response: rivu_protocol::wire::CommandReceipt) -> fdo::Result<()> {
    if response.is_success() {
        Ok(())
    } else {
        Err(fdo::Error::Failed(
            response.error().unwrap_or("Core command failed").into(),
        ))
    }
}

fn playback_status(status: PlaybackStatus) -> &'static str {
    match status {
        PlaybackStatus::Stopped => "Stopped",
        PlaybackStatus::Playing => "Playing",
        PlaybackStatus::Paused => "Paused",
    }
}

fn loop_status(mode: RepeatMode) -> &'static str {
    match mode {
        RepeatMode::Off => "None",
        RepeatMode::All => "Playlist",
        RepeatMode::One => "Track",
    }
}

fn can_play(state: &MprisSnapshot) -> bool {
    state.queue.total != 0
}

fn can_pause(state: &MprisSnapshot) -> bool {
    state.current_track().is_some()
}

fn can_seek(state: &MprisSnapshot) -> bool {
    state.playback.status != PlaybackStatus::Stopped && state.queue.current_id.is_some()
}

fn can_go_next(state: &MprisSnapshot) -> bool {
    rivu_presentation::navigation::Navigation::availability(&state.queue, &state.playback).next
}

fn can_go_previous(state: &MprisSnapshot) -> bool {
    rivu_presentation::navigation::Navigation::availability(&state.queue, &state.playback).previous
}

fn microseconds(seconds: f64) -> i64 {
    if seconds.is_nan() || seconds <= 0.0 {
        return 0;
    }
    (seconds * MICROS_PER_SECOND) as i64
}

fn track_path(queue_id: u64) -> String {
    format!("/org/mpris/MediaPlayer2/track/q{queue_id}")
}

#[derive(PartialEq)]
struct TrackMetadata {
    queue_id: u64,
    title: String,
    artist: String,
    album: String,
    url: String,
    length: Option<i64>,
    art_url: Option<Artwork>,
}

impl TrackMetadata {
    fn from_snapshot(state: &MprisSnapshot, artwork: &ArtworkManager) -> Option<Self> {
        Self::with_artwork(state, |track| {
            artwork
                .cached(crate::artwork_source(track))
                .or_else(|| artwork.cached_default())
        })
    }

    fn with_artwork(
        state: &MprisSnapshot,
        art: impl FnOnce(&Track) -> Option<Artwork>,
    ) -> Option<Self> {
        let queue_id = state.queue.current_id?;
        let track = state.current_track()?;
        Some(Self {
            queue_id,
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            url: url::Url::from_file_path(&track.path).ok()?.into(),
            art_url: art(track),
            length: display_duration(state.playback.duration, track.duration).map(microseconds),
        })
    }
}

fn metadata_map(track: Option<&TrackMetadata>) -> Metadata {
    let mut metadata = Metadata::new();
    let path = track.map_or_else(|| NO_TRACK.to_owned(), |track| track_path(track.queue_id));
    metadata.insert(
        "mpris:trackid".into(),
        ObjectPath::try_from(path)
            .expect("static prefix and decimal queue ID form an object path")
            .into(),
    );
    if let Some(track) = track {
        if let Some(length) = track.length {
            metadata.insert("mpris:length".into(), length.into());
        }
        if let Some(art_url) = &track.art_url {
            metadata.insert("mpris:artUrl".into(), Str::from(art_url.uri()).into());
        }
        metadata.insert("xesam:title".into(), Str::from(track.title.as_str()).into());
        metadata.insert(
            "xesam:artist".into(),
            Variant::from(vec![track.artist.as_str()])
                .try_to_owned()
                .expect("string arrays contain no file descriptors"),
        );
        metadata.insert("xesam:album".into(), Str::from(track.album.as_str()).into());
        metadata.insert("xesam:url".into(), Str::from(track.url.as_str()).into());
    }
    metadata
}

/// Keep the publisher's metadata cache tied to the selected track snapshot,
/// including path-only scans that do not change the queue's row revision.
fn refresh_metadata(
    previous: &MprisSnapshot,
    current: &MprisSnapshot,
    metadata: &mut Option<TrackMetadata>,
    artwork: &ArtworkManager,
) -> bool {
    let track_changed = match (&previous.current_track, &current.current_track) {
        (Some(previous), Some(current)) => !Arc::ptr_eq(previous, current),
        (None, None) => false,
        _ => true,
    };
    if !track_changed
        && previous.queue.current_id == current.queue.current_id
        && previous.playback.duration == current.playback.duration
        && previous.queue.current_position.is_some() == current.queue.current_position.is_some()
    {
        return false;
    }
    let next = TrackMetadata::from_snapshot(current, artwork);
    if *metadata == next {
        return false;
    }
    *metadata = next;
    true
}

struct ArtworkLoad {
    cancelled: Arc<AtomicBool>,
    completion:
        futures::future::BoxFuture<'static, zbus::Result<(ArtworkIdentity, Option<Artwork>)>>,
}

impl ArtworkLoad {
    async fn retire(self) {
        // Skip cold I/O if its bounded execution slot has not started it. If it has, await the
        // actual closure rather than dropping its logical waiter.
        self.cancelled.store(true, Ordering::Release);
        let _ = self.completion.await;
    }
}

enum PublisherEvent {
    Revision,
    Artwork(zbus::Result<(ArtworkIdentity, Option<Artwork>)>),
}

// Installed only in the isolated disconnect-test process.
#[cfg(test)]
static ARTWORK_POLLED: std::sync::OnceLock<crossbeam_channel::Sender<()>> =
    std::sync::OnceLock::new();

/// Cold probes use the application's bounded blocking executor, never its reactor.
/// publisher retains this future until physical completion, including shutdown.
fn load_artwork(
    workers: &Arc<BlockingExecutor>,
    requested: &MprisSnapshot,
    artwork: &Arc<ArtworkManager>,
    loaded: &Option<ArtworkIdentity>,
) -> Option<ArtworkLoad> {
    let track = requested
        .current_track()
        .filter(|_| !requested.shutting_down)?;
    if loaded
        .as_ref()
        .is_some_and(|identity| identity.matches(crate::artwork_source(track)))
    {
        return None;
    }
    let identity = ArtworkIdentity::new(crate::artwork_source(track));
    let manager = Arc::clone(artwork);
    let track = Arc::clone(requested.current_track.as_ref()?);
    let workers = Arc::clone(workers);
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancellation = Arc::clone(&cancelled);
    let completion = async move {
        #[cfg(test)]
        if let Some(polled) = ARTWORK_POLLED.get() {
            let _ = polled.try_send(());
        }
        let result = workers
            .execute(move || {
                if cancellation.load(Ordering::Acquire) {
                    None
                } else {
                    manager
                        .load(crate::artwork_source(&track))
                        .or_else(|| manager.export_default())
                }
            })
            .await
            .map_err(|error| zbus::Error::Failure(format!("Loading MPRIS artwork: {error:#}")))?;
        Ok((identity, result))
    }
    .boxed();
    Some(ArtworkLoad {
        cancelled,
        completion,
    })
}

/// Re-read playback after physical completion: stale artwork may only warm the cache.
async fn publish_artwork(
    connection: &Connection,
    handle: &CoreHandle,
    (identity, result): (ArtworkIdentity, Option<Artwork>),
    metadata: &mut Option<TrackMetadata>,
    loaded: &mut Option<ArtworkIdentity>,
) -> zbus::Result<()> {
    let current = handle.mpris_snapshot();
    if current.shutting_down
        || !current
            .current_track()
            .is_some_and(|track| identity.matches(crate::artwork_source(track)))
    {
        return Ok(());
    }
    *loaded = Some(identity);
    let next = TrackMetadata::with_artwork(&current, |_| result);
    if *metadata != next {
        let mut changed: HashMap<&str, Variant<'_>> = HashMap::new();
        changed.insert("Metadata", Variant::from(metadata_map(next.as_ref())));
        connection
            .emit_signal(
                None::<&str>,
                OBJECT_PATH,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &(PLAYER_INTERFACE, changed, Vec::<&str>::new()),
            )
            .await?;
        *metadata = next;
    }
    Ok(())
}

async fn publish_changes(
    connection: &Connection,
    previous: Option<(&MprisSnapshot, bool)>,
    current: &MprisSnapshot,
    metadata: &mut Option<TrackMetadata>,
    artwork: &ArtworkManager,
    current_can_raise: bool,
) -> zbus::Result<()> {
    // No baseline means the first publication after registration. Emit all
    // signal-driven properties, then use this same snapshot for later diffs.
    let (previous, previous_can_raise) = previous.unzip();
    let mut changed: HashMap<&str, Variant<'_>> = HashMap::new();
    if previous.is_none_or(|before| before.playback.status != current.playback.status) {
        changed.insert(
            "PlaybackStatus",
            playback_status(current.playback.status).into(),
        );
    }
    if previous.is_none_or(|before| before.playback.repeat != current.playback.repeat) {
        changed.insert("LoopStatus", loop_status(current.playback.repeat).into());
    }
    if previous.is_none_or(|before| before.playback.shuffle != current.playback.shuffle) {
        changed.insert("Shuffle", current.playback.shuffle.into());
    }
    if previous.is_none_or(|before| before.playback.volume != current.playback.volume) {
        changed.insert("Volume", f64::from(current.playback.volume).into());
    }
    if previous.is_none_or(|before| before.playback.speed != current.playback.speed) {
        changed.insert("Rate", current.playback.speed.into());
    }
    let metadata_changed = match previous {
        Some(before) => refresh_metadata(before, current, metadata, artwork),
        None => {
            *metadata = TrackMetadata::from_snapshot(current, artwork);
            true
        }
    };
    if metadata_changed {
        changed.insert("Metadata", Variant::from(metadata_map(metadata.as_ref())));
    }
    for (name, capability) in [
        ("CanGoNext", can_go_next as fn(&MprisSnapshot) -> bool),
        ("CanGoPrevious", can_go_previous),
        ("CanPause", can_pause),
        ("CanPlay", can_play),
        ("CanSeek", can_seek),
    ] {
        let current = capability(current);
        if previous.map(capability) != Some(current) {
            changed.insert(name, current.into());
        }
    }
    if !changed.is_empty() {
        connection
            .emit_signal(
                None::<&str>,
                OBJECT_PATH,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &(PLAYER_INTERFACE, changed, Vec::<&str>::new()),
            )
            .await?;
    }
    if previous_can_raise != Some(current_can_raise) {
        let mut changed: HashMap<&str, Variant<'_>> = HashMap::new();
        changed.insert("CanRaise", current_can_raise.into());
        connection
            .emit_signal(
                None::<&str>,
                OBJECT_PATH,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &("org.mpris.MediaPlayer2", changed, Vec::<&str>::new()),
            )
            .await?;
    }
    // Position itself never sends PropertiesChanged. Core explicitly marks
    // discontinuities, including seeks from non-D-Bus clients, so small seeks
    // are not lost to a clock-drift threshold and regular progress stays quiet.
    if previous
        .is_some_and(|before| before.playback.seek_revision != current.playback.seek_revision)
    {
        connection
            .emit_signal(
                None::<&str>,
                OBJECT_PATH,
                PLAYER_INTERFACE,
                "Seeked",
                &(microseconds(current.playback.position),),
            )
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
