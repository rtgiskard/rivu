//! Remote desktop state and bounded, instance-bound IPC workers.
//! Logical query deadlines notify the view without releasing its physical wait.
use crate::projection::GuiSnapshot;
use crate::transport::visual::{VisualClient, waveform_source};
use anyhow::{Context, Result};
use async_channel::{Receiver, Sender};
use futures::channel::oneshot;
use parking_lot::{Mutex, RwLock};
use rivu_analysis::{AnalysisFrame, AnalysisSettings, DisplayDemand};
use rivu_client::{
    ClientSession, CommandFailure, InstanceChanged, SessionCancellation, client_session_with_cancel,
};
use rivu_format::config::{Config, ConfigSettings};
use rivu_protocol::query_tracking::{QueryEpoch, QueryTicket};
use rivu_protocol::{
    ADMISSION_TIMEOUT, AppCommand, REPLY_TIMEOUT,
    model::{Command, ConfigMutation, ConfigPatch, Query, TaskTarget},
    response::{
        AckStatus, ObservedState, QueryError, QueryResponse, QueryRevisionScope, StateResponse,
        StateRevisions, StateSections, TaskLookup,
    },
    wire::CommandReply,
};
use rivu_visuals::WaveformFrame;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    thread::{self, JoinHandle},
};

type Wakeup = Arc<dyn Fn() + Send + Sync>;
type QueryTimeout = Arc<dyn Fn(QueryResponse) + Send + Sync>;
const QUERY_WORKERS: usize = 4;
const QUEUE_CAPACITY: usize = 32;

struct Published {
    observed: ObservedState,
    publication: u64,
    error: Option<String>,
    disconnected: bool,
}

impl Published {
    fn gui_snapshot(&self) -> GuiSnapshot {
        let mut snapshot = GuiSnapshot::from_client(
            self.observed.snapshot(),
            self.observed.applied(),
            self.publication,
        );
        if let Some(error) = &self.error {
            snapshot.system.last_error = Some(error.clone());
        }
        snapshot.system.shutting_down |= self.disconnected;
        snapshot
    }
}

#[derive(Default)]
struct ConnectionState {
    disconnected: bool,
    fatal_error: Option<String>,
    callback: Option<Wakeup>,
}

struct Shared {
    data_dir: PathBuf,
    instance_id: u32,
    published: RwLock<Published>,
    // Serialize command read-and-merge with application of state wait deltas.
    refresh: Mutex<()>,
    stop: SessionCancellation,
    wakeup: RwLock<Option<Wakeup>>,
    disconnect: Mutex<ConnectionState>,
    visual: Arc<VisualClient>,
    shutdown_admitted: Mutex<bool>,
}

fn analysis_invalidated_by_config(previous: &ConfigSettings, next: &ConfigSettings) -> bool {
    !AnalysisSettings::from(previous).signal_compatible_with(AnalysisSettings::from(next))
        || previous.visualization_enabled != next.visualization_enabled
        || previous.pipewire_auto_mix != next.pipewire_auto_mix
        || (next.visualization_signal == rivu_format::config::VisualizationSignal::After
            && (previous.equalizer != next.equalizer
                || previous.processing_bypassed != next.processing_bypassed))
}

impl Shared {
    fn notify(&self) {
        self.wake();
    }

    fn wake(&self) {
        let callback = self.wakeup.read().clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    fn disconnected(&self) {
        let callback = {
            let mut connection = self.disconnect.lock();
            if connection.disconnected {
                return;
            }
            connection.disconnected = true;
            connection.callback.clone()
        };
        self.stop.cancel();
        self.visual.stop();
        if let Some(callback) = callback {
            callback();
        }
    }

    fn error(&self, message: String, fatal: bool) {
        if fatal {
            let mut connection = self.disconnect.lock();
            if connection.disconnected {
                return;
            }
            connection
                .fatal_error
                .get_or_insert_with(|| message.clone());
            drop(connection);
            self.stop.cancel();
        }
        {
            let mut published = self.published.write();
            published.error = Some(message);
            published.disconnected |= fatal;
            published.publication = published.publication.wrapping_add(1);
        }
        if fatal {
            self.disconnected();
        }
        self.notify();
    }

    fn dismiss_error(&self) {
        let changed = {
            let mut published = self.published.write();
            let changed = published.error.take().is_some();
            if changed {
                published.publication = published.publication.wrapping_add(1);
            }
            changed
        };
        if changed {
            self.notify();
        }
    }

    fn merge(&self, response: StateResponse) -> bool {
        let shutdown = {
            let mut published = self.published.write();
            if self.stop.is_cancelled() {
                return false;
            }
            let previous = published.observed.snapshot();
            let configure_visual = response.configuration.is_some();
            let generation_changed = response
                .current_track
                .as_ref()
                .is_some_and(|next| next.source_generation != previous.source_generation);
            let source_changed = generation_changed
                || response.current_track.as_ref().is_some_and(|next| {
                    waveform_source(next.track.as_deref())
                        != waveform_source(previous.current_track.as_deref())
                });
            let playback_invalidated = response.playback.as_ref().is_some_and(|next| {
                next.playback.seek_revision != previous.playback.seek_revision
                    || next.playback.status != previous.playback.status
            });
            let invalidate_analysis = playback_invalidated
                || source_changed
                || response
                    .system
                    .as_ref()
                    .is_some_and(|next| next.selected_device != previous.system.selected_device)
                || response.configuration.as_ref().is_some_and(|next| {
                    analysis_invalidated_by_config(&previous.configuration.config, &next.config)
                });
            if invalidate_analysis {
                self.visual.invalidate();
            }
            published.observed.apply(self.instance_id, response);
            let state = published.observed.snapshot();
            if configure_visual {
                self.visual.configure(&state.configuration.config);
            }
            if source_changed {
                self.visual.configure_source(
                    state.current_track.as_deref(),
                    state.source_generation,
                    state.playback.duration,
                );
            }
            let shutdown = state.system.shutting_down;
            published.publication = published.publication.wrapping_add(1);
            shutdown
        };
        if shutdown {
            self.disconnected();
        }
        self.notify();
        true
    }

    fn refresh_state(&self, session: &mut ClientSession) -> Result<()> {
        let _owner = self.refresh.lock();
        let current = self.published.read().observed.applied();
        let response = session.get_state_since(StateSections::ALL, current)?;
        self.apply_state_delta(response)
    }

    fn apply_waited_state(&self, baseline: StateRevisions, response: StateResponse) -> Result<()> {
        let _owner = self.refresh.lock();
        if self.published.read().observed.applied() != baseline {
            // The command worker applied newer state while this wait was in flight.
            // The next wait captures the applied baseline again.
            return Ok(());
        }
        self.apply_state_delta(response)
    }

    // The caller holds refresh across the baseline check and the merge.
    fn apply_state_delta(&self, response: StateResponse) -> Result<()> {
        if !response.sections().is_empty() {
            anyhow::ensure!(
                self.merge(response),
                "GUI disconnected before state refresh"
            );
        }
        anyhow::ensure!(
            !self.stop.is_cancelled(),
            "GUI disconnected before authoritative refresh"
        );
        Ok(())
    }

    fn query_error(&self, scope: QueryRevisionScope, error: QueryError) -> QueryResponse {
        let published = self.published.read();
        let snapshot = published.observed.snapshot();
        QueryResponse {
            revisions: snapshot
                .library
                .query_revisions_for_scope(scope, &snapshot.queue),
            result: Err(error),
        }
    }
}

/// A server reply and subsequent observation are independent facts.
#[derive(Debug)]
pub(crate) struct CommandDelivery {
    pub(crate) result: std::result::Result<CommandReply, DeliveryFailure>,
    pub(crate) observation: CommandObservation,
}

#[derive(Debug)]
pub(crate) struct DeliveryFailure {
    status: AckStatus,
    message: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CommandObservation {
    Refreshed,
    Unavailable(String),
    NotRequested,
}

impl CommandDelivery {
    fn not_sent(message: &str) -> Self {
        Self {
            result: Err(DeliveryFailure {
                status: AckStatus::NotAdmitted,
                message: message.into(),
            }),
            observation: CommandObservation::NotRequested,
        }
    }

    fn worker_stopped() -> Self {
        Self {
            result: Err(DeliveryFailure {
                status: AckStatus::Unknown,
                message: "GUI command outcome unknown; do not automatically retry".into(),
            }),
            observation: CommandObservation::Unavailable(
                "GUI command worker stopped before observation".into(),
            ),
        }
    }

    fn observe(&mut self, refresh: impl FnOnce() -> Result<()>) {
        self.observation = match refresh() {
            Ok(()) => CommandObservation::Refreshed,
            Err(error) => CommandObservation::Unavailable(format!(
                "Authoritative GUI refresh failed: {error:#}; do not retry"
            )),
        };
    }

    pub(crate) fn reply(&self) -> Option<&CommandReply> {
        self.result.as_ref().ok()
    }

    pub(crate) fn status(&self) -> AckStatus {
        match &self.result {
            Ok(reply) => reply.status(),
            Err(failure) => failure.status,
        }
    }

    pub(crate) fn is_success(&self) -> bool {
        self.status() == AckStatus::Succeeded
    }

    pub(crate) fn error(&self) -> Option<&str> {
        match &self.result {
            Ok(reply) => reply.error(),
            Err(failure) => Some(&failure.message),
        }
    }

    /// Draft rebases/writeback require both owner success and a fresh read.
    pub(crate) fn observed_result(&self) -> std::result::Result<(), String> {
        if !self.is_success() {
            return Err(self.error().unwrap_or("Command failed").into());
        }
        match &self.observation {
            CommandObservation::Refreshed => Ok(()),
            CommandObservation::Unavailable(error) => Err(error.clone()),
            CommandObservation::NotRequested => Err("Authoritative state was not requested".into()),
        }
    }
}

struct CommandRequest {
    command: AppCommand,
    reply: Option<oneshot::Sender<CommandDelivery>>,
}
struct QueryRequest {
    query: Query,
    refresh_state: bool,
    ticket: Option<QueryTicket>,
    owner: QueryTicket,
    reply: oneshot::Sender<QueryResponse>,
}

#[expect(
    clippy::large_enum_variant,
    reason = "bounded queue slots hold the common query inline"
)]
enum ReadRequest {
    Query(QueryRequest),
    Task {
        target: TaskTarget,
        owner: QueryTicket,
        reply: oneshot::Sender<Result<TaskLookup>>,
    },
}

/// Owns remote workers only. Dropping the desktop never sends Core Shutdown.
pub(crate) struct FrontendRuntime {
    pub(crate) handle: FrontendHandle,
    workers: Vec<JoinHandle<()>>,
}

#[derive(Clone)]
pub(crate) struct FrontendHandle {
    shared: Arc<Shared>,
    commands: Sender<CommandRequest>,
    shutdown: Sender<CommandRequest>,
    queries: Sender<ReadRequest>,
    query_timeout: Option<QueryTimeout>,
    pub(crate) analysis: Arc<RwLock<AnalysisFrame>>,
    pub(crate) waveform: Arc<RwLock<WaveformFrame>>,
}

impl FrontendRuntime {
    pub(crate) fn connect(data_dir: &Path, instance_id: u32) -> Result<Self> {
        let stop = SessionCancellation::default();
        let mut watcher = client_session_with_cancel(data_dir, stop.clone());
        watcher.bind_instance(instance_id)?;
        let initial = watcher.get_state(StateSections::ALL)?;
        let visual = Arc::new(VisualClient::connect(data_dir, instance_id)?);
        let mut observed = ObservedState::new(instance_id);
        observed.apply(instance_id, initial);
        visual.configure(&observed.snapshot().configuration.config);
        visual.configure_source(
            observed.snapshot().current_track.as_deref(),
            observed.snapshot().source_generation,
            observed.snapshot().playback.duration,
        );
        let shared = Arc::new(Shared {
            data_dir: data_dir.to_owned(),
            instance_id,
            published: RwLock::new(Published {
                error: None,
                publication: observed.snapshot().system.revision,
                observed,
                disconnected: false,
            }),
            refresh: Mutex::new(()),
            stop,
            wakeup: RwLock::new(None),
            disconnect: Mutex::new(ConnectionState::default()),
            visual: Arc::clone(&visual),
            shutdown_admitted: Mutex::new(false),
        });
        let weak = Arc::downgrade(&shared);
        visual.set_wakeup(Arc::new(move || {
            if let Some(shared) = weak.upgrade() {
                shared.wake();
            }
        }));
        let weak = Arc::downgrade(&shared);
        visual.set_error_callback(Arc::new(move |message| {
            if let Some(shared) = weak.upgrade() {
                shared.error(message, true);
            }
        }));
        let (commands, command_rx) = async_channel::bounded(QUEUE_CAPACITY);
        // Quit has its own single admission slot, independent of edit pressure.
        let (shutdown, shutdown_rx) = async_channel::bounded(1);
        let (queries, query_rx) = async_channel::bounded(QUEUE_CAPACITY);
        let mut runtime = Self {
            handle: FrontendHandle {
                shared: Arc::clone(&shared),
                commands,
                shutdown,
                queries,
                query_timeout: None,
                analysis: Arc::clone(&visual.analysis),
                waveform: Arc::clone(&visual.waveform),
            },
            workers: Vec::with_capacity(QUERY_WORKERS + 2),
        };
        let session = runtime.handle.session()?;
        runtime.spawn("rivu-gui-command", move |shared| {
            command_worker(shared, session, command_rx, shutdown_rx)
        })?;
        for _ in 0..QUERY_WORKERS {
            let session = runtime.handle.session()?;
            let receiver = query_rx.clone();
            runtime.spawn("rivu-gui-query", move |shared| {
                query_worker(shared, session, receiver)
            })?;
        }
        runtime.spawn("rivu-gui-watch", move |shared| {
            while !shared.stop.is_cancelled() {
                let current = shared.published.read().observed.applied();
                let response = match watcher.wait_state_until(current.into()) {
                    Ok(Some(response)) => response,
                    Ok(None) => break,
                    Err(error) => {
                        shared.error(format!("GUI state watcher disconnected: {error:#}"), true);
                        break;
                    }
                };
                if let Err(error) = shared.apply_waited_state(current, response) {
                    if !shared.stop.is_cancelled() {
                        shared.error(format!("GUI state refresh failed: {error:#}"), true);
                    }
                    break;
                }
            }
        })?;
        Ok(runtime)
    }

    fn spawn(
        &mut self,
        name: &str,
        operation: impl FnOnce(Arc<Shared>) + Send + 'static,
    ) -> Result<()> {
        let shared = Arc::clone(&self.handle.shared);
        self.workers
            .push(thread::Builder::new().name(name.into()).spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    operation(Arc::clone(&shared))
                }));
                if result.is_err() {
                    shared.error("GUI IPC worker panicked".into(), true);
                }
            })?);
        Ok(())
    }

    pub(crate) fn shutdown(&mut self) -> Result<()> {
        self.handle.commands.close();
        self.handle.shutdown.close();
        self.handle.queries.close();
        self.handle.shared.disconnected();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        match self.handle.shared.disconnect.lock().fatal_error.take() {
            Some(error) => Err(anyhow::anyhow!(error)),
            None => Ok(()),
        }
    }
}

impl Drop for FrontendRuntime {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn command_worker(
    shared: Arc<Shared>,
    mut session: ClientSession,
    receiver: Receiver<CommandRequest>,
    shutdown_receiver: Receiver<CommandRequest>,
) {
    while let Ok(request) = futures_lite::future::block_on(futures_lite::future::or(
        shutdown_receiver.recv(),
        receiver.recv(),
    )) {
        if shared.stop.is_cancelled() {
            break;
        }
        let shutdown = matches!(request.command, AppCommand::Shutdown);
        if matches!(request.command, AppCommand::Core(Command::DismissError)) {
            shared.dismiss_error();
        }
        let mut instance_error = None;
        let result = session.request_command(request.command).map_err(|error| {
            let status = error
                .downcast_ref::<CommandFailure>()
                .map_or(AckStatus::Unknown, |failure| failure.status);
            if error.downcast_ref::<InstanceChanged>().is_some() {
                instance_error = Some(format!("GUI instance changed: {error:#}"));
            }
            DeliveryFailure {
                status,
                message: format!("GUI command failed: {error:#}; do not automatically retry"),
            }
        });
        let shutdown_complete = finish_command(
            &shared,
            shutdown,
            request.reply,
            result,
            instance_error,
            || {
                anyhow::ensure!(
                    !shared.stop.is_cancelled(),
                    "GUI disconnected before authoritative refresh"
                );
                shared.refresh_state(&mut session)
            },
        );
        if shutdown_complete {
            break;
        }
    }
}

fn finish_command(
    shared: &Shared,
    shutdown: bool,
    reply: Option<oneshot::Sender<CommandDelivery>>,
    result: std::result::Result<CommandReply, DeliveryFailure>,
    instance_error: Option<String>,
    refresh: impl FnOnce() -> Result<()>,
) -> bool {
    let mut delivery = CommandDelivery {
        result,
        observation: CommandObservation::NotRequested,
    };
    if shutdown && delivery.status() == AckStatus::NotAdmitted {
        *shared.shutdown_admitted.lock() = false;
    }
    if let Some(message) = instance_error {
        shared.error(message, true);
    }
    let shutdown_complete = shutdown && delivery.is_success();
    if let Some(reply) = reply {
        if !shutdown {
            delivery.observe(refresh);
        }
        if let CommandObservation::Unavailable(message) = &delivery.observation
            && !shared.stop.is_cancelled()
        {
            shared.error(message.clone(), true);
        }
        let _ = reply.send(delivery);
    } else if let Some(message) = delivery.error() {
        shared.error(message.to_owned(), false);
    }
    shutdown_complete
}

fn query_worker(shared: Arc<Shared>, mut session: ClientSession, receiver: Receiver<ReadRequest>) {
    while let Ok(request) = receiver.recv_blocking() {
        if shared.stop.is_cancelled() {
            break;
        }
        let mut request = match request {
            ReadRequest::Query(request) => request,
            ReadRequest::Task {
                target,
                owner,
                reply,
            } => {
                if owner.is_current() && !reply.is_canceled() {
                    let result = session.lookup_task(target);
                    if let Err(error) = &result
                        && error.downcast_ref::<InstanceChanged>().is_some()
                    {
                        shared.error(format!("GUI instance changed: {error:#}"), true);
                    }
                    let _ = reply.send(result);
                }
                continue;
            }
        };
        let scope = QueryRevisionScope::for_query(&request.query);
        if request.reply.is_canceled()
            || !request.owner.is_current()
            || request
                .ticket
                .as_ref()
                .is_some_and(|ticket| !ticket.is_current())
        {
            let _ = request
                .reply
                .send(shared.query_error(scope, QueryError::Cancelled));
            continue;
        }
        let cancelled = async {
            futures_lite::future::or(request.reply.cancellation(), async {
                futures_lite::future::or(request.owner.cancelled(), async {
                    if let Some(ticket) = &request.ticket {
                        ticket.cancelled().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                })
                .await;
            })
            .await;
        };
        let response = match session.query_retained_until(request.query, cancelled) {
            Ok(response) => response,
            Err(error) => {
                if error.downcast_ref::<InstanceChanged>().is_some() {
                    shared.error(format!("GUI instance changed: {error:#}"), true);
                }
                shared.query_error(scope, QueryError::from(error))
            }
        };
        let response = if !request.owner.is_current()
            || request
                .ticket
                .as_ref()
                .is_some_and(|ticket| !ticket.is_current())
        {
            shared.query_error(scope, QueryError::Cancelled)
        } else if request.refresh_state
            && response.result.is_ok()
            && let Err(error) = shared.refresh_state(&mut session)
        {
            shared.query_error(scope, QueryError::from(error))
        } else {
            response
        };
        let _ = request.reply.send(response);
    }
}

impl FrontendHandle {
    fn session(&self) -> Result<ClientSession> {
        let mut session =
            client_session_with_cancel(&self.shared.data_dir, self.shared.stop.clone());
        session.bind_instance(self.shared.instance_id)?;
        Ok(session)
    }

    pub(crate) fn data_dir(&self) -> &Path {
        &self.shared.data_dir
    }
    pub(crate) fn instance_id(&self) -> u32 {
        self.shared.instance_id
    }
    pub(crate) fn is_connected(&self) -> bool {
        !self.shared.stop.is_cancelled()
    }
    pub(crate) fn set_disconnect_callback(&self, callback: impl Fn() + Send + Sync + 'static) {
        let callback: Wakeup = Arc::new(callback);
        let disconnected = {
            let mut connection = self.shared.disconnect.lock();
            connection.callback = Some(Arc::clone(&callback));
            connection.disconnected
        };
        if disconnected {
            callback();
        }
    }
    pub(crate) fn send(&self, command: Command) -> Result<()> {
        self.send_app(command.into())
    }
    pub(crate) fn request_shutdown(&self) -> Result<()> {
        let result: Result<()> = (|| {
            anyhow::ensure!(self.is_connected(), "GUI is disconnected from Core");
            let mut admitted = self.shared.shutdown_admitted.lock();
            if !*admitted {
                self.shutdown
                    .try_send(CommandRequest {
                        command: AppCommand::Shutdown,
                        reply: None,
                    })
                    .context("GUI shutdown worker stopped; shutdown not sent")?;
                *admitted = true;
            }
            Ok(())
        })();
        if let Err(error) = &result {
            self.shared
                .error(format!("GUI quit failed: {error:#}"), false);
        }
        result
    }
    fn send_app(&self, command: AppCommand) -> Result<()> {
        anyhow::ensure!(self.is_connected(), "GUI is disconnected from Core");
        self.commands
            .try_send(CommandRequest {
                command,
                reply: None,
            })
            .context("GUI command queue is busy or stopped")
    }
    pub(crate) fn update_config(&self, change: ConfigMutation) -> Result<()> {
        self.send(Command::MutateConfig { change })
    }
    /// Admit immediate preference edits synchronously, preserving click order.
    pub(crate) fn enqueue_config(
        &self,
        change: ConfigMutation,
    ) -> Result<impl Future<Output = CommandDelivery> + use<>> {
        self.enqueue_command(Command::MutateConfig { change })
    }

    /// Admit an ordered command now and let the caller await its receipt separately.
    pub(crate) fn enqueue_command(
        &self,
        command: Command,
    ) -> Result<impl Future<Output = CommandDelivery> + use<>> {
        anyhow::ensure!(self.is_connected(), "GUI is disconnected from Core");
        let (reply, receiver) = oneshot::channel();
        self.commands
            .try_send(CommandRequest {
                command: command.into(),
                reply: Some(reply),
            })
            .context("GUI command queue is busy or stopped")?;
        Ok(async move {
            receiver
                .await
                .unwrap_or_else(|_| CommandDelivery::worker_stopped())
        })
    }
    pub(crate) async fn apply_settings(&self, patch: ConfigPatch) -> CommandDelivery {
        self.request_command(Command::MutateConfig {
            change: ConfigMutation::Settings(Box::new(patch)),
        })
        .await
    }
    pub(crate) async fn request_command(&self, command: Command) -> CommandDelivery {
        let (reply, receiver) = oneshot::channel();
        if !self.is_connected() {
            return CommandDelivery::not_sent("GUI is disconnected from Core");
        }
        match rivu_protocol::transport::timeout(
            ADMISSION_TIMEOUT,
            self.commands.send(CommandRequest {
                command: command.into(),
                reply: Some(reply),
            }),
        )
        .await
        {
            Ok(Ok(())) => {}
            _ => {
                return CommandDelivery::not_sent(
                    "GUI command queue is busy or stopped; command not sent",
                );
            }
        }
        receiver
            .await
            .unwrap_or_else(|_| CommandDelivery::worker_stopped())
    }
    pub(crate) fn with_query_timeout(
        mut self,
        notify: impl Fn(QueryResponse) + Send + Sync + 'static,
    ) -> Self {
        self.query_timeout = Some(Arc::new(notify));
        self
    }
    pub(crate) async fn lookup_task(
        &self,
        target: TaskTarget,
        on_timeout: impl FnOnce(&str),
    ) -> Result<TaskLookup> {
        let mut owner = QueryEpoch::default();
        let (reply, mut receiver) = oneshot::channel();
        let request = ReadRequest::Task {
            target,
            owner: owner.ticket(),
            reply,
        };
        anyhow::ensure!(
            self.is_connected()
                && matches!(
                    rivu_protocol::transport::timeout(
                        ADMISSION_TIMEOUT,
                        self.queries.send(request)
                    )
                    .await,
                    Ok(Ok(()))
                ),
            "GUI task lookup queue is busy or stopped"
        );
        match rivu_protocol::transport::timeout(REPLY_TIMEOUT, &mut receiver).await {
            Ok(response) => response.context("GUI task lookup disconnected")?,
            Err(error) => {
                owner.cancel();
                let message = format!("GUI task lookup timed out: {error}");
                on_timeout(&message);
                // Retain this feature's reservation until the worker finishes.
                let _ = receiver.await;
                Err(anyhow::Error::msg(message))
            }
        }
    }
    #[cfg(test)]
    pub(crate) async fn query_for_gui(&self, query: Query) -> QueryResponse {
        self.query_with_ticket(query, None, REPLY_TIMEOUT, false)
            .await
    }
    pub(crate) async fn query_and_refresh_state(&self, query: Query) -> QueryResponse {
        self.query_with_ticket(query, None, REPLY_TIMEOUT, true)
            .await
    }
    pub(crate) async fn query_if_current(
        &self,
        query: Query,
        ticket: QueryTicket,
    ) -> QueryResponse {
        self.query_with_ticket(query, Some(ticket), REPLY_TIMEOUT, false)
            .await
    }
    async fn query_with_ticket(
        &self,
        query: Query,
        ticket: Option<QueryTicket>,
        duration: std::time::Duration,
        refresh_state: bool,
    ) -> QueryResponse {
        let scope = QueryRevisionScope::for_query(&query);
        if ticket.as_ref().is_some_and(|ticket| !ticket.is_current()) {
            return self.shared.query_error(scope, QueryError::Cancelled);
        }
        let (reply, mut receiver) = oneshot::channel();
        let mut owner = QueryEpoch::default();
        let request = ReadRequest::Query(QueryRequest {
            query,
            refresh_state,
            ticket: ticket.clone(),
            owner: owner.ticket(),
            reply,
        });
        if !self.is_connected()
            || !matches!(
                rivu_protocol::transport::timeout(ADMISSION_TIMEOUT, self.queries.send(request))
                    .await,
                Ok(Ok(()))
            )
        {
            return self.shared.query_error(
                scope,
                QueryError::Message("GUI query queue is busy or stopped".into()),
            );
        }
        match rivu_protocol::transport::timeout(duration, &mut receiver).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => self.shared.query_error(
                scope,
                QueryError::Message(format!("GUI query disconnected: {error}")),
            ),
            Err(error) => {
                owner.cancel();
                let response = self.shared.query_error(
                    scope,
                    QueryError::Message(format!("GUI query response timed out: {error}")),
                );
                if ticket.as_ref().is_none_or(QueryTicket::is_current)
                    && let Some(notify) = &self.query_timeout
                {
                    notify(response.clone());
                }
                // Keep the real transport request and GUI worker slot alive.
                // A late success cannot resurrect a logically timed-out read.
                let _ = receiver.await;
                response
            }
        }
    }
    #[cfg(test)]
    pub(crate) fn query(&self, query: Query) -> QueryResponse {
        futures::executor::block_on(self.query_for_gui(query))
    }
    #[cfg(test)]
    pub(crate) fn capture_commands(&mut self) -> impl Fn() -> Option<AppCommand> + use<> {
        let (commands, requests) = async_channel::bounded(QUEUE_CAPACITY);
        self.commands = commands;
        move || requests.try_recv().ok().map(|request| request.command)
    }
    #[cfg(test)]
    pub(crate) fn publish_local_error(&self, message: Option<String>) {
        match message {
            Some(message) => self.shared.error(message, false),
            None => self.shared.dismiss_error(),
        }
    }
    pub(crate) fn gui_snapshot(&self) -> GuiSnapshot {
        let state = self.shared.published.read();
        state.gui_snapshot()
    }
    pub(crate) fn gui_snapshot_if_changed(&self, revision: u64) -> Option<GuiSnapshot> {
        let state = self.shared.published.read();
        (state.publication != revision).then(|| state.gui_snapshot())
    }
    pub(crate) fn config_snapshot(&self) -> Arc<ConfigSettings> {
        Arc::clone(
            &self
                .shared
                .published
                .read()
                .observed
                .snapshot()
                .configuration
                .config,
        )
    }

    pub(crate) fn editable_config_snapshot(&self) -> Arc<Config> {
        let (config, volume, shuffle, repeat, device) = {
            let published = self.shared.published.read();
            let snapshot = published.observed.snapshot();
            let config = Arc::clone(&snapshot.configuration.config);
            let playback = &snapshot.playback;
            let device = snapshot.system.selected_device.clone();
            (
                config,
                playback.volume,
                playback.shuffle,
                playback.repeat,
                device,
            )
        };
        Arc::new(Arc::unwrap_or_clone(config).into_config(volume, shuffle, repeat, device))
    }
    pub(crate) fn library_revision(&self) -> u64 {
        self.shared
            .published
            .read()
            .observed
            .snapshot()
            .library
            .revision
    }
    pub(crate) fn set_wakeup(&self, callback: impl Fn() + Send + Sync + 'static) {
        *self.shared.wakeup.write() = Some(Arc::new(callback));
        self.shared.notify();
    }
    pub(crate) fn clear_wakeup(&self) {
        *self.shared.wakeup.write() = None;
    }
    pub(crate) fn set_display_demand(&self, demand: DisplayDemand) {
        self.shared.visual.set_display_demand(demand);
    }
    pub(crate) fn set_waveform_demand(&self, enabled: bool) {
        self.shared.visual.set_waveform_demand(enabled);
    }
    pub(crate) fn set_waveform_presentation_visible(&self, visible: bool) {
        self.shared
            .visual
            .set_waveform_presentation_visible(visible);
    }
    pub(crate) fn consume_current_analysis(
        &self,
        consume: impl FnOnce(&AnalysisFrame) -> bool,
    ) -> bool {
        self.is_connected() && self.shared.visual.consume_current_analysis(consume)
    }
}

#[cfg(test)]
mod tests;
