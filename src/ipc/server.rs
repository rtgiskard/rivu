use crate::app::AppHandle;
use crate::core::CoreHandle;
use anyhow::{Context, Result, bail};
use async_channel::{Receiver, Sender};
use async_io::Async;
use bytes::BytesMut;
use futures::{
    FutureExt, StreamExt,
    io::{AsyncRead, AsyncReadExt},
    stream::FuturesUnordered,
};
use rand::RngExt;
use rivu_protocol::AppCommand;
use rivu_protocol::transport::{
    bridge_timeout, consume_request_frame, decode_frame_length, read_into_pending, timeout,
    timeout_at, write_error_frame, write_frame_buffered,
};
use rivu_protocol::wire::{
    CommandReceipt, CommandRefusal, CommandReply, HELLO_TIMEOUT, HelloResponse, MAX_CLIENTS,
    MAX_REQUEST, SessionState, UNKNOWN_INSTANCE, WireRequest, WireResponse, wire_state,
};
use rivu_protocol::{
    model::Query,
    query_tracking::QueryEpoch,
    response::{
        QueryError, QueryResponse, StateRequest, StateResponse, StateSections, StateWatch,
        TaskOutcome,
    },
};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
type UnixStream = Async<std::os::unix::net::UnixStream>;
type UnixListener = Async<std::os::unix::net::UnixListener>;
/// Holds the abstract listener before any database or audio startup side effects.
/// The kernel releases the address after the last listening descriptor closes.
pub struct SocketOwner {
    data_dir: PathBuf,
    instance_id: u32,
    listener: std::os::unix::net::UnixListener,
}

impl SocketOwner {
    pub fn acquire(data_dir: &Path) -> Result<Self> {
        fs::create_dir_all(data_dir)?;
        let address = rivu_protocol::wire::address(data_dir)?;
        let listener = std::os::unix::net::UnixListener::bind_addr(&address)
            .context("Cannot acquire Rivu IPC address; another Rivu may own this data directory")?;
        listener.set_nonblocking(true)?;
        let instance_id = loop {
            let id = rand::rng().random();
            if id != UNKNOWN_INSTANCE {
                break id;
            }
        };
        Ok(Self {
            data_dir: data_dir.to_owned(),
            instance_id,
            listener,
        })
    }

    pub fn instance_id(&self) -> u32 {
        self.instance_id
    }

    pub(crate) fn migration_stdio(&self) -> std::io::Result<std::process::Stdio> {
        let fd: std::os::fd::OwnedFd = self.listener.try_clone()?.into();
        Ok(fd.into())
    }
}

/// Async transport owned by App; application execution stays alive until this
/// service and every connection retire, before SocketOwner releases authority.
pub struct Server {
    data_dir: PathBuf,
    instance_id: u32,
    shutdown: Sender<()>,
    worker: Option<async_executor::Task<()>>,
}

impl Server {
    pub(crate) fn start(
        owner: &SocketOwner,
        handle: CoreHandle,
        app: AppHandle,
        executor: &std::sync::Arc<async_executor::Executor<'static>>,
    ) -> Result<Self> {
        let data_dir = owner.data_dir.clone();
        let listener = Async::new(owner.listener.try_clone()?)?;
        let (shutdown, shutdown_rx) = async_channel::bounded(1);
        let instance_id = owner.instance_id();
        let executor_handle = executor.clone();
        let supervisor = app.clone();
        let worker = executor.spawn(async move {
            if std::panic::AssertUnwindSafe(run_server(
                listener,
                handle,
                app,
                shutdown_rx,
                executor_handle,
                instance_id,
            ))
            .catch_unwind()
            .await
            .is_err()
            {
                supervisor.fail_service(anyhow::anyhow!("Main IPC server panicked"));
            }
        });
        tracing::info!(path = %data_dir.display(), "ipc_server_started");
        Ok(Self {
            data_dir,
            instance_id,
            shutdown,
            worker: Some(worker),
        })
    }

    pub fn instance_id(&self) -> u32 {
        self.instance_id
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        tracing::info!(path = %self.data_dir.display(), "ipc_server_stopping");
        self.shutdown.close();
        if let Some(worker) = self.worker.take() {
            async_io::block_on(worker);
        }
    }
}
async fn run_command(app: &AppHandle, command: AppCommand) -> Result<CommandReceipt> {
    let duration = bridge_timeout(command.wait_timeout());
    timeout(duration, app.request_ack_async(command))
        .await
        .context("Reading IPC command receipt timed out")
}

const FRAME_TIMEOUT: Duration = Duration::from_secs(5);
const WAIT_INPUT_BUDGET: usize = 32;

#[derive(Default)]
struct RequestReader {
    pending: BytesMut,
    body_length: Option<usize>, // Validated when the four-byte prefix completes.
    deadline: Option<Instant>,
    #[cfg(test)]
    frame_timeout: Option<Duration>,
}

impl RequestReader {
    async fn read(&mut self, stream: &mut (impl AsyncRead + Unpin)) -> Result<Result<WireRequest>> {
        loop {
            if let Some(frame) = self.read_step(stream).await? {
                return Ok(frame);
            }
        }
    }

    // A valid control never owns a reply. Any other frame interrupts the
    // wait and must not be dispatched as a subsequent request.
    async fn read_wait_interrupt(
        &mut self,
        stream: &mut (impl AsyncRead + Unpin),
        mut on_cancel: impl FnMut(u64),
    ) -> Result<()> {
        loop {
            for _ in 0..WAIT_INPUT_BUDGET {
                match self.read_step(stream).await? {
                    Some(Ok(WireRequest::CancelRead(id))) => on_cancel(id),
                    Some(_) => return Ok(()),
                    None => {}
                }
            }
            // Even an always-ready socket (controls or a fragmented body) must yield.
            futures_lite::future::yield_now().await;
        }
    }

    // Perform at most one bounded read. Finish and consume this frame before
    // reading any byte of the next, even if the socket already holds both.
    async fn read_step(
        &mut self,
        stream: &mut (impl AsyncRead + Unpin),
    ) -> Result<Option<Result<WireRequest>>> {
        let receive = async {
            if let Some(length) = self.body_length {
                let need = 4 + length - self.pending.len();
                return read_into_pending(stream, &mut self.pending, need.min(8192)).await;
            }
            // An idle session needs no allocation to wait for its first byte.
            let prefix = &mut [0; 4][..4 - self.pending.len()];
            let read = stream.read(prefix).await?;
            self.pending.extend_from_slice(&prefix[..read]);
            Ok(read)
        };
        let read = if let Some(deadline) = self.deadline {
            if Instant::now() >= deadline {
                bail!("IPC request frame completion timed out");
            }
            timeout_at(deadline, receive)
                .await
                .context("IPC request frame completion timed out")?
        } else {
            receive.await
        }
        .context("Reading IPC frame")?;
        if read == 0 {
            bail!("IPC connection closed while reading frame");
        }
        let now = Instant::now();
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            bail!("IPC request frame completion timed out");
        }
        if self.body_length.is_none()
            && let Some(prefix) = self.pending.first_chunk::<4>()
        {
            self.body_length = Some(decode_frame_length(*prefix, MAX_REQUEST)?);
        }
        if let Some(length) = self.body_length
            && self.pending.len() == 4 + length
        {
            self.body_length = None;
            self.deadline = None;
            return Ok(Some(consume_request_frame(&mut self.pending, length)));
        }
        // The reader, not the waiting future, owns the first byte's deadline.
        self.deadline.get_or_insert_with(|| {
            let timeout = FRAME_TIMEOUT;
            #[cfg(test)]
            let timeout = self.frame_timeout.unwrap_or(timeout);
            now + timeout
        });
        Ok(None)
    }
}

async fn wait_for_query(
    stream: &mut (impl AsyncRead + Unpin),
    reader: &mut RequestReader,
    handle: &CoreHandle,
    query: Query,
    id: u64,
    shutdown: &Receiver<()>,
) -> Result<Option<Result<QueryResponse>>> {
    let mut owner = QueryEpoch::default();
    let ticket = owner.ticket();
    futures::select_biased! {
        _ = shutdown.recv().fuse() => Ok(None),
        frame = reader.read_wait_interrupt(stream, |cancelled_id| {
            if cancelled_id == id {
                owner.cancel();
            }
        }).fuse() => {
            frame?;
            Ok(Some(Err(anyhow::anyhow!("Concurrent IPC requests are not allowed during a query"))))
        },
        response = handle.query_retained_if_current(query, ticket).fuse() => Ok(Some(Ok(response))),
    }
}

#[derive(Default)]
struct ConnectionWatch {
    subscription: Option<(StateSections, Receiver<()>)>,
}

fn wait_for_state<'a>(
    stream: &'a mut UnixStream,
    reader: &'a mut RequestReader,
    write_buffer: &'a mut Vec<u8>,
    handle: &'a CoreHandle,
    connection: &'a mut ConnectionWatch,
    watch: StateWatch,
    shutdown: &'a Receiver<()>,
) -> impl Future<Output = Result<Option<StateResponse>>> + 'a {
    let request = StateRequest {
        sections: watch.sections,
        since: Some(watch.revisions),
    };
    if connection
        .subscription
        .as_ref()
        .is_some_and(|(sections, _)| *sections != watch.sections)
    {
        connection.subscription = None;
    }
    // Consume the coalesced wakeup before reading the state it announces. A
    // publication after that read must keep its wakeup for the next wait.
    if let Some((_, updates)) = &connection.subscription {
        let _ = updates.try_recv();
    }
    let initial = handle.read_state(request);
    let updates = if initial.sections().is_empty() {
        let registering = connection.subscription.is_none();
        let (_, receiver) = connection.subscription.get_or_insert_with(|| {
            (
                watch.sections,
                handle.subscribe_revisions(crate::core::RevisionInterest::Sections(watch.sections)),
            )
        });
        Some((receiver, registering))
    } else {
        None
    };
    async move {
        let Some((updates, registering)) = updates else {
            return Ok(Some(initial));
        };
        // Only a newly registered receiver can have missed the publication
        // between the initial read and registration. Reconcile it before waiting.
        if registering {
            let _ = updates.try_recv();
            let response = handle.read_state(request);
            if !response.sections().is_empty() {
                return Ok(Some(response));
            }
        }
        loop {
            futures::select_biased! {
                _ = shutdown.recv().fuse() => return Ok(None),
                interrupted = reader.read_wait_interrupt(stream, |_| {}).fuse() => {
                    interrupted?;
                    break;
                },
                changed = updates.recv().fuse() => { if changed.is_err() { return Ok(None); } }
            }
            let response = handle.read_state(request);
            if !response.sections().is_empty() {
                return Ok(Some(response));
            }
        }
        write_error_frame(
            stream,
            write_buffer,
            "Concurrent IPC requests are not allowed during a state wait",
        )
        .await?;
        Ok(None)
    }
}

// True if the task replied and the session can accept another request.
async fn serve_task_wait(
    stream: &mut UnixStream,
    reader: &mut RequestReader,
    write_buffer: &mut Vec<u8>,
    task: impl Future<Output = Result<TaskOutcome, QueryError>>,
    shutdown: &Receiver<()>,
) -> Result<bool> {
    let outcome = futures::select_biased! {
        _ = shutdown.recv().fuse() => return Ok(false),
        frame = reader.read_wait_interrupt(stream, |_| {}).fuse() => {
            frame?;
            None
        }
        outcome = task.fuse() => Some(outcome),
    };
    if let Some(outcome) = outcome {
        write_frame_buffered(stream, &WireResponse::Task(outcome), write_buffer).await?;
        Ok(true)
    } else {
        write_error_frame(
            stream,
            write_buffer,
            "Concurrent IPC requests are not allowed during a task wait",
        )
        .await?;
        Ok(false)
    }
}

async fn serve_connection(
    mut stream: UnixStream,
    handle: CoreHandle,
    app: AppHandle,
    instance_id: u32,
    shutdown: Receiver<()>,
) -> Result<()> {
    let mut reader = RequestReader::default();
    let mut write_buffer = Vec::new();
    let mut session = SessionState::Unbound;
    let mut state_watch = ConnectionWatch::default();
    let mut desktop_registration = None;
    loop {
        // Socket readiness alone does not impose a cooperative execution budget.
        futures_lite::future::yield_now().await;
        if shutdown.is_closed() {
            return Ok(());
        }
        let decoded = if session.is_bound() {
            futures::select! {
                frame = reader.read(&mut stream).fuse() => frame?,
                _ = shutdown.recv().fuse() => return Ok(()),
            }
        } else {
            futures::select! {
                frame = timeout(HELLO_TIMEOUT, reader.read(&mut stream)).fuse() => {
                    match frame {
                        Ok(frame) => frame?,
                        Err(_) => {
                            tracing::warn!("ipc_hello_timeout");
                            return Ok(());
                        }
                    }
                }
                _ = shutdown.recv().fuse() => return Ok(()),
            }
        };
        let request = match decoded {
            Ok(request) => request,
            Err(error) => {
                if session.is_bound()
                    && let Some(refusal) = error.downcast_ref::<CommandRefusal>()
                {
                    tracing::warn!(error = %refusal, "ipc_invalid_command");
                    let response = WireResponse::Command(CommandReply::Refused(refusal.clone()));
                    write_frame_buffered(&mut stream, &response, &mut write_buffer).await?;
                    return Ok(());
                }
                tracing::warn!(error = %error, "ipc_invalid_request");
                write_error_frame(
                    &mut stream,
                    &mut write_buffer,
                    format!("Invalid IPC request: {error}"),
                )
                .await?;
                return Ok(());
            }
        };
        if !session.is_bound() && !matches!(request, WireRequest::Hello(_)) {
            tracing::warn!("ipc_hello_required");
            write_error_frame(
                &mut stream,
                &mut write_buffer,
                "IPC session requires a Hello handshake",
            )
            .await?;
            continue;
        }
        match request {
            WireRequest::Hello(sections) => {
                if session.is_bound() {
                    tracing::warn!("ipc_duplicate_hello");
                    write_error_frame(
                        &mut stream,
                        &mut write_buffer,
                        "IPC session is already handshaken",
                    )
                    .await?;
                    continue;
                }
                let response = WireResponse::Hello(HelloResponse {
                    instance_id: instance_id.to_le_bytes(),
                    state: wire_state(handle.state(sections)),
                });
                write_frame_buffered(&mut stream, &response, &mut write_buffer).await?;
                session = SessionState::Bound(instance_id);
            }
            WireRequest::ReadState(request) => {
                let response = WireResponse::State(wire_state(handle.read_state(request)));
                write_frame_buffered(&mut stream, &response, &mut write_buffer).await?;
            }
            WireRequest::Query(read) => {
                let query = match Query::try_from(read.query) {
                    Ok(query) => query,
                    Err(error) => {
                        tracing::warn!(error = %error, "ipc_invalid_query");
                        write_error_frame(
                            &mut stream,
                            &mut write_buffer,
                            format!("Invalid IPC query: {error}"),
                        )
                        .await?;
                        continue;
                    }
                };
                let Some(response) =
                    wait_for_query(&mut stream, &mut reader, &handle, query, read.id, &shutdown)
                        .await?
                else {
                    return Ok(());
                };
                let response = match response {
                    Ok(response) => WireResponse::Query(response),
                    Err(error) => {
                        write_error_frame(&mut stream, &mut write_buffer, error.to_string())
                            .await?;
                        return Ok(());
                    }
                };
                write_frame_buffered(&mut stream, &response, &mut write_buffer).await?;
            }
            // Cancellation arriving after its reply is deliberately inert.
            WireRequest::CancelRead(_) => {}
            WireRequest::RegisterDesktop => {
                let result = if desktop_registration.is_some() {
                    Err(anyhow::anyhow!(
                        "Desktop already registered on this session"
                    ))
                } else {
                    desktop_registration = Some(app.register_desktop());
                    Ok(())
                };
                let ack = CommandReceipt::from_result(result, handle.publication_revision());
                let response = WireResponse::Command(ack.into());
                write_frame_buffered(&mut stream, &response, &mut write_buffer).await?;
            }
            WireRequest::Command(command) => {
                let command = match AppCommand::try_from(command) {
                    Ok(command) => command,
                    Err(error) => {
                        tracing::warn!(error = %error, "ipc_invalid_command");
                        let response = WireResponse::Command(CommandReply::Refused(
                            CommandRefusal::InvalidCommand(format!("Invalid IPC command: {error}")),
                        ));
                        write_frame_buffered(&mut stream, &response, &mut write_buffer).await?;
                        continue;
                    }
                };
                let response = match run_command(&app, command).await {
                    Ok(ack) => WireResponse::Command(ack.into()),
                    Err(error) => {
                        tracing::warn!(error = %error, "ipc_command_failed");
                        write_error_frame(
                            &mut stream,
                            &mut write_buffer,
                            format!("IPC command failed: {error:#}"),
                        )
                        .await?;
                        continue;
                    }
                };
                write_frame_buffered(&mut stream, &response, &mut write_buffer).await?;
            }
            WireRequest::LookupTask(target) => {
                let response = match handle.lookup_task(target).await {
                    Ok(status) => WireResponse::TaskLookup(status),
                    Err(error) => WireResponse::Error(format!("Task lookup failed: {error:#}")),
                };
                write_frame_buffered(&mut stream, &response, &mut write_buffer).await?;
            }
            WireRequest::WaitTask(target) => {
                if !serve_task_wait(
                    &mut stream,
                    &mut reader,
                    &mut write_buffer,
                    handle.wait_task(target),
                    &shutdown,
                )
                .await?
                {
                    return Ok(());
                }
            }
            WireRequest::WaitState(watch) => {
                let Some(state) = wait_for_state(
                    &mut stream,
                    &mut reader,
                    &mut write_buffer,
                    &handle,
                    &mut state_watch,
                    watch,
                    &shutdown,
                )
                .await?
                else {
                    return Ok(());
                };
                let response = WireResponse::State(wire_state(state));
                write_frame_buffered(&mut stream, &response, &mut write_buffer).await?;
            }
        }
    }
}

async fn run_server(
    listener: UnixListener,
    handle: CoreHandle,
    app: AppHandle,
    shutdown: Receiver<()>,
    executor: std::sync::Arc<async_executor::Executor<'static>>,
    instance_id: u32,
) {
    let mut clients = FuturesUnordered::new();
    enum Event {
        Accepted(std::io::Result<(UnixStream, std::os::unix::net::SocketAddr)>),
        Completed(Option<Result<()>>),
        Shutdown,
    }
    loop {
        futures_lite::future::yield_now().await;
        let event = {
            let completed = async {
                if clients.is_empty() {
                    std::future::pending().await
                } else {
                    clients.next().await
                }
            };
            futures::select! {
                accepted = listener.accept().fuse() => Event::Accepted(accepted),
                _ = shutdown.recv().fuse() => Event::Shutdown,
                result = completed.fuse() => Event::Completed(result),
            }
        };
        match event {
            Event::Accepted(accepted) => {
                let (mut stream, _) = match accepted {
                    Ok(connection) => connection,
                    Err(error) => {
                        tracing::warn!(error = %error, "ipc_accept_failed");
                        continue;
                    }
                };
                if let Err(error) = rivu_protocol::wire::verify_peer(&stream) {
                    tracing::warn!(error = %error, "ipc_peer_rejected");
                    continue;
                }
                // Reclaim completed sessions without polling idle sockets.
                for _ in 0..MAX_CLIENTS {
                    match clients.next().now_or_never() {
                        Some(Some(result)) => log_connection_result(result),
                        _ => break,
                    }
                }
                if clients.len() < MAX_CLIENTS {
                    let connection = serve_connection(
                        stream,
                        handle.clone(),
                        app.clone(),
                        instance_id,
                        shutdown.clone(),
                    );
                    clients.push(executor.spawn(async move {
                        std::panic::AssertUnwindSafe(connection)
                            .catch_unwind()
                            .await
                            .unwrap_or_else(|_| {
                                Err(anyhow::anyhow!("IPC connection task panicked"))
                            })
                    }));
                } else {
                    tracing::warn!(
                        clients = clients.len(),
                        max_clients = MAX_CLIENTS,
                        "ipc_client_limit_reached"
                    );
                    let mut buffer = Vec::new();
                    if let Err(error) =
                        write_error_frame(&mut stream, &mut buffer, "IPC server is busy").await
                    {
                        tracing::debug!(error = %error, "ipc_busy_response_failed");
                    }
                }
            }
            Event::Shutdown => break,
            Event::Completed(result) => {
                if let Some(result) = result {
                    log_connection_result(result);
                }
            }
        }
    }
    // Idle sessions and query waits observe shutdown. Accepted commands drain
    // their replies; cancelling query transport never interrupts its SQL owner.
    // The deadline bounds transport retirement, not physical Core ownership.
    let _ = timeout(Duration::from_secs(120), async {
        while let Some(result) = clients.next().await {
            log_connection_result(result);
        }
    })
    .await;
}

fn log_connection_result(result: Result<()>) {
    if let Err(error) = result {
        tracing::debug!(error = %error, "ipc_connection_ended");
    }
}

#[cfg(test)]
mod tests;
