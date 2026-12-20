use anyhow::{Context, Result, bail};
use async_io::Async;
use bytes::BytesMut;
use futures_lite::future;
use rivu_protocol::transport::{
    read_response_frame, timeout, unpack_error, unpack_hello, validate_state,
    write_request_frame_buffered,
};
use rivu_protocol::wire::{
    SessionState, WireCommand, WireQuery, WireReadQuery, WireRequest, WireResponse, state_response,
};
use rivu_protocol::{
    AppCommand,
    model::{Query, TaskTarget},
    query_wait_timeout,
    response::{
        AckStatus, QueryError, QueryResponse, StateRequest, StateResponse, StateRevisions,
        StateSections, StateWatch, TaskLookup, TaskOutcome,
    },
    wire::{CommandRefusal, CommandReply},
};
use std::{
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// Only transport evidence of an absent listener permits starting an instance.
pub fn is_no_instance(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            )
        })
    })
}

#[derive(Debug)]
pub struct InstanceChanged;

impl std::fmt::Display for InstanceChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .write_str("Rivu instance changed; connection does not match the expected instance")
    }
}

impl std::error::Error for InstanceChanged {}

/// Transport evidence for a failed command exchange; no mutation is replayed.
#[derive(Debug)]
pub struct CommandFailure {
    pub status: AckStatus,
}

impl std::fmt::Display for CommandFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self.status {
            AckStatus::NotAdmitted => "Command not admitted (not sent)",
            _ => "Command outcome unknown; do not automatically retry",
        })
    }
}

impl std::error::Error for CommandFailure {}

#[derive(Clone, Default)]
pub struct SessionCancellation {
    state: Arc<SessionCancellationState>,
}

#[derive(Default)]
struct SessionCancellationState {
    cancelled: AtomicBool,
    notify: event_listener::Event,
}

impl SessionCancellation {
    pub fn cancel(&self) {
        self.state.cancelled.store(true, Ordering::Release);
        self.state.notify.notify(usize::MAX);
    }

    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::Acquire)
    }

    pub async fn cancelled(&self) {
        // Register before checking the sticky flag so cancellation cannot fall
        // between the check and installing this waiter's wakeup.
        let listener = self.state.notify.listen();
        if !self.is_cancelled() {
            listener.await;
        }
    }
}

enum ResponseWait<'a> {
    Bounded(Duration),
    Indefinite,
    RetainedQuery {
        id: u64,
        cancelled: std::pin::Pin<&'a mut dyn Future<Output = ()>>,
    },
}

/// Serial IPC requests share a socket, handshake, and framing buffers.
/// A failed exchange discards the socket; only a later request reconnects, and
/// the failed request is never replayed because its mutation may have executed.
pub struct ClientSession {
    data_dir: PathBuf,
    stream: Option<Async<UnixStream>>,
    stop: SessionCancellation,
    read_buffer: BytesMut,
    write_buffer: Vec<u8>,
    session: SessionState,
    expected_instance: Option<u32>,
    next_query_id: u64,
    #[cfg(test)]
    response_clock: Option<Arc<test_support::ResponseClock>>,
}

/// Create a session for a data directory; connect and handshake on its first request.
pub fn client_session(data_dir: &Path) -> ClientSession {
    client_session_with_cancel(data_dir, SessionCancellation::default())
}

pub fn client_session_with_cancel(data_dir: &Path, stop: SessionCancellation) -> ClientSession {
    ClientSession {
        data_dir: data_dir.to_owned(),
        stream: None,
        stop,
        read_buffer: BytesMut::new(),
        write_buffer: Vec::new(),
        session: SessionState::Unbound,
        expected_instance: None,
        next_query_id: 0,
        #[cfg(test)]
        response_clock: None,
    }
}

impl ClientSession {
    pub fn instance_id(&self) -> Option<u32> {
        match self.session {
            SessionState::Unbound => None,
            SessionState::Bound(instance_id) => Some(instance_id),
        }
    }

    /// Pin a related session to the watcher's initial Hello identity. Unlike
    /// state revisions, this identity survives disconnects and rejects a new
    /// server before any operation or its initial snapshot can be accepted.
    pub fn bind_instance(&mut self, instance_id: u32) -> Result<()> {
        anyhow::ensure!(instance_id != 0, "Cannot bind IPC instance 0");
        if self
            .expected_instance
            .is_some_and(|expected| expected != instance_id)
            || self
                .instance_id()
                .is_some_and(|current| current != instance_id)
        {
            return Err(InstanceChanged.into());
        }
        self.expected_instance = Some(instance_id);
        Ok(())
    }

    pub fn cancellation(&self) -> SessionCancellation {
        self.stop.clone()
    }

    pub fn cancel(&self) {
        self.stop.cancel();
    }

    fn disconnect(&mut self) {
        self.stream = None;
        self.session = SessionState::Unbound;
        self.read_buffer.clear();
        if self.read_buffer.capacity() > rivu_protocol::transport::RETAINED_BUFFER_LIMIT {
            self.read_buffer = BytesMut::new();
        }
        rivu_protocol::transport::release_large_buffer(&mut self.write_buffer);
    }

    fn ensure_handshake(&mut self) -> Result<()> {
        if !self.session.is_bound() {
            self.get_state(StateSections::default())?;
        }
        Ok(())
    }

    fn exchange(&mut self, request: &WireRequest, wait_timeout: Duration) -> Result<WireResponse> {
        self.exchange_until(request, ResponseWait::Bounded(wait_timeout), &mut false)
    }

    fn exchange_until(
        &mut self,
        request: &WireRequest,
        wait: ResponseWait<'_>,
        write_started: &mut bool,
    ) -> Result<WireResponse> {
        #[cfg(test)]
        let response_clock = self
            .response_clock
            .as_deref()
            .filter(|_| matches!(request, WireRequest::Command(_) | WireRequest::Query(_)))
            .map(|clock| (clock, clock.now()));
        let result = async_io::block_on(async {
            future::or(
                async {
                    self.stop.cancelled().await;
                    bail!("IPC request cancelled")
                },
                async {
                    if self.stream.is_none() {
                        self.stream = Some(
                            rivu_protocol::wire::connect(&self.data_dir)
                                .await
                                .with_context(|| {
                                    format!(
                                        "Cannot connect to Rivu at {}. Start `rivu serve` first.",
                                        self.data_dir.display()
                                    )
                                })?,
                        );
                    }
                    let stream = self.stream.as_mut().unwrap();
                    write_request_frame_buffered(
                        stream,
                        request,
                        &mut self.write_buffer,
                        write_started,
                    )
                    .await?;
                    let response = read_response_frame(stream, &mut self.read_buffer);
                    let response = match wait {
                        ResponseWait::RetainedQuery { id, cancelled } => {
                            match future::or(async { Some(response.await) }, async {
                                cancelled.await;
                                None
                            })
                            .await
                            {
                                Some(response) => response,
                                None => {
                                    // CancelRead has no reply. Drain the original read's slot.
                                    write_request_frame_buffered(
                                        stream,
                                        &WireRequest::CancelRead(id),
                                        &mut self.write_buffer,
                                        &mut false,
                                    )
                                    .await?;
                                    read_response_frame(stream, &mut self.read_buffer).await
                                }
                            }
                        }
                        ResponseWait::Indefinite => response.await,
                        ResponseWait::Bounded(duration) => {
                            let deadline = rivu_protocol::transport::response_timeout(duration);
                            #[cfg(test)]
                            let response = match response_clock {
                                Some((clock, started)) => {
                                    clock.timeout_at(started + deadline, response).await
                                }
                                None => timeout(deadline, response).await,
                            };
                            #[cfg(not(test))]
                            let response = timeout(deadline, response).await;
                            response.context("Reading IPC response timed out")?
                        }
                    }?;
                    if self.stop.is_cancelled() {
                        bail!("IPC request cancelled");
                    }
                    Ok(response)
                },
            )
            .await
        });
        if result.is_err() {
            self.disconnect();
        }
        result
    }

    /// Read every selected section, regardless of its revision.
    pub fn get_state(&mut self, sections: StateSections) -> Result<StateResponse> {
        self.read_state(sections.into())
    }

    /// Read selected sections whose revisions differ from the applied baseline.
    /// An unbound session always reads a complete selected snapshot via Hello;
    /// tokens from a previous connection are not trusted before instance binding.
    pub fn get_state_since(
        &mut self,
        sections: StateSections,
        revisions: StateRevisions,
    ) -> Result<StateResponse> {
        self.read_state(StateRequest {
            sections,
            since: Some(revisions),
        })
    }

    fn read_state(&mut self, request: StateRequest) -> Result<StateResponse> {
        let sections = request.sections;
        if !self.session.is_bound() {
            let response = self.exchange(&WireRequest::Hello(sections), query_wait_timeout())?;
            let (instance, state) = unpack_hello(response, sections, |instance| {
                if self
                    .expected_instance
                    .is_some_and(|expected| expected != instance)
                {
                    return Err(InstanceChanged.into());
                }
                Ok(())
            })
            .inspect_err(|_| self.disconnect())?;
            self.session = SessionState::Bound(instance);
            return Ok(state);
        }
        let response = self.exchange(&WireRequest::ReadState(request), query_wait_timeout())?;
        self.decode_state(response, request)
    }

    fn decode_state(
        &mut self,
        response: WireResponse,
        request: StateRequest,
    ) -> Result<StateResponse> {
        match unpack_error(response)? {
            WireResponse::State(state) => {
                validate_state(state_response(state), request).inspect_err(|_| self.disconnect())
            }
            _ => {
                self.disconnect();
                bail!("IPC response was not a state response")
            }
        }
    }

    pub fn query(&mut self, query: Query) -> Result<QueryResponse> {
        self.ensure_handshake()?;
        let read = self.next_query(query);
        self.exchange_query(read, ResponseWait::Bounded(query_wait_timeout()))
    }

    /// Wait for the reply without a transport response deadline. If the owner
    /// retires after submission, send cancellation and keep draining the reply.
    /// Session shutdown disconnects immediately and never replays a request.
    pub fn query_retained_until(
        &mut self,
        query: Query,
        cancelled: impl Future<Output = ()>,
    ) -> Result<QueryResponse> {
        self.ensure_handshake()?;
        let mut cancelled = std::pin::pin!(cancelled);
        if async_io::block_on(future::poll_once(cancelled.as_mut())).is_some()
            && !self.stop.is_cancelled()
        {
            return Ok(QueryResponse {
                revisions: Default::default(),
                result: Err(QueryError::Cancelled),
            });
        }
        let read = self.next_query(query);
        let id = read.id;
        self.exchange_query(read, ResponseWait::RetainedQuery { id, cancelled })
    }

    fn next_query(&mut self, query: Query) -> WireReadQuery {
        self.next_query_id = self.next_query_id.wrapping_add(1);
        WireReadQuery {
            id: self.next_query_id,
            query: WireQuery::from(query),
        }
    }

    fn exchange_query(
        &mut self,
        read: WireReadQuery,
        wait: ResponseWait<'_>,
    ) -> Result<QueryResponse> {
        let response = self.exchange_until(&WireRequest::Query(read), wait, &mut false)?;
        // A protocol error can be a terminal rejection of the connection.
        // Typed query failures remain inside QueryResponse and are reusable.
        let response = unpack_error(response).inspect_err(|_| self.disconnect())?;
        match response {
            WireResponse::Query(response) => Ok(response),
            _ => {
                self.disconnect();
                bail!("IPC response was not a query response")
            }
        }
    }

    /// Register this session as a desktop host until its socket disconnects.
    pub fn register_desktop(&mut self) -> Result<CommandReply> {
        self.ensure_handshake()?;
        match unpack_error(self.exchange(&WireRequest::RegisterDesktop, query_wait_timeout())?)? {
            WireResponse::Command(reply @ CommandReply::Receipt(_)) => Ok(reply),
            _ => {
                self.disconnect();
                bail!("IPC response was not a desktop registration receipt")
            }
        }
    }

    pub fn lookup_task(&mut self, target: TaskTarget) -> Result<TaskLookup> {
        self.ensure_handshake()?;
        let response = self.exchange(&WireRequest::LookupTask(target), query_wait_timeout())?;
        match response {
            WireResponse::TaskLookup(lookup) => {
                if let TaskLookup::Found(status) = &lookup
                    && status.target() != target
                {
                    self.disconnect();
                    bail!("IPC task lookup returned a different task")
                }
                Ok(lookup)
            }
            response => {
                self.disconnect();
                unpack_error(response)?;
                bail!("IPC response was not a task lookup response")
            }
        }
    }

    pub fn wait_task(&mut self, target: TaskTarget) -> Result<TaskOutcome> {
        self.ensure_handshake()?;
        let response = self.exchange_until(
            &WireRequest::WaitTask(target),
            ResponseWait::Indefinite,
            &mut false,
        )?;
        match response {
            WireResponse::Task(Ok(outcome)) => {
                use rivu_protocol::model::{RelocationPhase, ScanPhase};
                let terminal = match &outcome {
                    TaskOutcome::Scan(task) => matches!(
                        task.progress.phase,
                        ScanPhase::Completed | ScanPhase::Cancelled | ScanPhase::Failed
                    ),
                    TaskOutcome::Relocation(task) => matches!(
                        task.phase,
                        RelocationPhase::Completed
                            | RelocationPhase::Cancelled
                            | RelocationPhase::Failed
                    ),
                    TaskOutcome::Processing(task) => task.phase.is_terminal(),
                };
                if outcome.target() == target && terminal {
                    Ok(outcome)
                } else {
                    self.disconnect();
                    bail!("IPC response contained an unexpected task outcome")
                }
            }
            WireResponse::Task(Err(error)) => Err(error.into()),
            response => {
                self.disconnect();
                unpack_error(response)?;
                bail!("IPC response was not a task response")
            }
        }
    }

    pub fn request_command(&mut self, command: impl Into<AppCommand>) -> Result<CommandReply> {
        self.ensure_handshake().context(CommandFailure {
            status: AckStatus::NotAdmitted,
        })?;
        let command: AppCommand = command.into();
        let wait_timeout = command.wait_timeout();
        let request = WireRequest::Command(WireCommand::from(command));
        let mut write_started = false;
        let result = self
            .exchange_until(
                &request,
                ResponseWait::Bounded(wait_timeout),
                &mut write_started,
            )
            .and_then(unpack_error)
            .and_then(|response| match response {
                WireResponse::Command(reply) => Ok(reply),
                _ => bail!("IPC response was not a command reply"),
            });
        if result.is_err()
            || matches!(
                result,
                Ok(CommandReply::Refused(CommandRefusal::MalformedCommand(_)))
            )
        {
            self.disconnect();
        }
        result.context(CommandFailure {
            status: if write_started {
                AckStatus::Unknown
            } else {
                AckStatus::NotAdmitted
            },
        })
    }

    /// Wait for a selected section to differ from the supplied baseline.
    pub fn wait_state(&mut self, watch: StateWatch) -> Result<StateResponse> {
        self.wait_state_until(watch)?
            .ok_or_else(|| anyhow::anyhow!("State wait cancelled"))
    }

    /// Like `wait_state`, returning `None` on local session cancellation.
    pub fn wait_state_until(&mut self, watch: StateWatch) -> Result<Option<StateResponse>> {
        let response = self
            .ensure_handshake()
            .and_then(|()| {
                self.exchange_until(
                    &WireRequest::WaitState(watch),
                    ResponseWait::Indefinite,
                    &mut false,
                )
            })
            .and_then(|response| {
                let state = self.decode_state(
                    response,
                    StateRequest {
                        sections: watch.sections,
                        since: Some(watch.revisions),
                    },
                )?;
                anyhow::ensure!(
                    !state.sections().is_empty(),
                    "IPC state wait returned no changed sections"
                );
                Ok(state)
            });
        match response {
            Ok(state) => Ok(Some(state)),
            Err(error) => {
                self.disconnect();
                if self.stop.is_cancelled() {
                    Ok(None)
                } else {
                    Err(error)
                }
            }
        }
    }
}

pub fn query(data_dir: &Path, query: Query) -> Result<QueryResponse> {
    client_session(data_dir).query(query)
}

pub fn get_state(data_dir: &Path, sections: StateSections) -> Result<StateResponse> {
    client_session(data_dir).get_state(sections)
}

pub fn request_command(data_dir: &Path, command: impl Into<AppCommand>) -> Result<CommandReply> {
    client_session(data_dir).request_command(command)
}

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
