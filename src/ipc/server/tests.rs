use super::*;
use futures::io::AsyncWriteExt;
use rivu_protocol::transport::encode_request_frame_into;
use std::{
    future::Future,
    task::{Context as TaskContext, Waker},
};

const SHORT_FRAME_TIMEOUT: Duration = Duration::from_millis(100);

fn short_deadline_reader() -> RequestReader {
    RequestReader {
        frame_timeout: Some(SHORT_FRAME_TIMEOUT),
        ..RequestReader::default()
    }
}

fn socket_pair() -> (UnixStream, UnixStream) {
    let (write, read) = std::os::unix::net::UnixStream::pair().unwrap();
    (Async::new(write).unwrap(), Async::new(read).unwrap())
}

#[test]
fn idle_request_wait_accepts_a_frame_after_the_completion_interval() {
    async_io::block_on(async {
        let (mut writer, mut stream) = socket_pair();
        let mut reader = short_deadline_reader();
        let receive = reader.read(&mut stream);
        let send = async {
            async_io::Timer::after(SHORT_FRAME_TIMEOUT * 2).await;
            let mut encoded = Vec::new();
            encode_request_frame_into(&WireRequest::Hello(StateSections::ALL), &mut encoded)
                .unwrap();
            writer.write_all(&encoded).await.unwrap();
        };
        let (frame, _) = futures::join!(receive, send);
        assert!(matches!(
            frame.unwrap().unwrap(),
            WireRequest::Hello(sections) if sections == StateSections::ALL
        ));
    });
}

#[test]
fn partial_request_deadline_survives_cancel_and_additional_bytes() {
    async_io::block_on(async {
        let (mut writer, mut stream) = socket_pair();
        let mut reader = RequestReader::default();
        let mut encoded = Vec::new();
        encode_request_frame_into(&WireRequest::Hello(StateSections::ALL), &mut encoded).unwrap();
        writer.write_all(&encoded[..1]).await.unwrap();
        {
            let mut reading = std::pin::pin!(reader.read(&mut stream));
            let mut context = TaskContext::from_waker(Waker::noop());
            assert!(reading.as_mut().poll(&mut context).is_pending());
        }
        let deadline = reader.deadline.expect("first prefix byte starts the clock");
        writer
            .write_all(&encoded[1..encoded.len() - 1])
            .await
            .unwrap();
        assert!(
            reader
                .read_wait_interrupt(&mut stream, |_| {})
                .now_or_never()
                .is_none()
        );
        assert_eq!(reader.deadline, Some(deadline));
        // The final byte is ready, but the original frame deadline expired
        // while its waiter was cancelled. A ready read must not win here.
        reader.deadline = Some(Instant::now() - FRAME_TIMEOUT);
        writer
            .write_all(&encoded[encoded.len() - 1..])
            .await
            .unwrap();
        assert!(matches!(
            reader.read(&mut stream).await,
            Err(error) if error.to_string().contains("frame completion timed out")
        ));
    });
}

#[test]
fn query_reply_preserves_an_incomplete_next_request() {
    async_io::block_on(async {
        let mut frame = Vec::new();
        encode_request_frame_into(&WireRequest::RegisterDesktop, &mut frame).unwrap();
        for split in [1, frame.len() - 1] {
            let (handle, queries) = CoreHandle::test_query_port();
            let (mut peer, mut stream) = socket_pair();
            let mut reader = RequestReader::default();
            let (_stop, shutdown) = async_channel::bounded(1);
            peer.write_all(&frame[..split]).await.unwrap();
            let mut waiting = Box::pin(wait_for_query(
                &mut stream,
                &mut reader,
                &handle,
                Query::Track { track_id: 1 },
                41,
                &shutdown,
            ));
            assert!(waiting.as_mut().now_or_never().is_none());
            let reply = queries.receive().now_or_never().unwrap();
            reply.respond(QueryResponse {
                revisions: Default::default(),
                result: Ok(rivu_protocol::response::ViewResponse::Track(None)),
            });
            assert!(waiting.await.unwrap().unwrap().unwrap().result.is_ok());

            peer.write_all(&frame[split..]).await.unwrap();
            assert!(matches!(
                reader.read(&mut stream).await.unwrap().unwrap(),
                WireRequest::RegisterDesktop
            ));
        }
    });
}

#[test]
fn completed_request_resets_the_deadline_for_the_next_frame() {
    async_io::block_on(async {
        let (mut writer, mut stream) = socket_pair();
        let mut reader = short_deadline_reader();
        let mut encoded = Vec::new();
        encode_request_frame_into(&WireRequest::Hello(StateSections::ALL), &mut encoded).unwrap();
        writer.write_all(&encoded).await.unwrap();
        assert!(matches!(
            reader.read(&mut stream).await.unwrap().unwrap(),
            WireRequest::Hello(sections) if sections == StateSections::ALL
        ));
        async_io::Timer::after(SHORT_FRAME_TIMEOUT * 2).await;
        encode_request_frame_into(
            &WireRequest::ReadState(StateSections::ALL.into()),
            &mut encoded,
        )
        .unwrap();
        writer.write_all(&encoded).await.unwrap();
        assert!(matches!(
            reader.read(&mut stream).await.unwrap().unwrap(),
            WireRequest::ReadState(request) if request == StateSections::ALL.into()
        ));
    });
}

#[test]
fn query_wait_eof_and_shutdown_cancel_the_core_reply_receiver() {
    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    for shutdown_connection in [false, true] {
        async_io::block_on(async {
            let (handle, queries) = CoreHandle::test_query_port();
            let (peer, mut stream) = socket_pair();
            let mut reader = RequestReader::default();
            let (stop, shutdown) = async_channel::bounded(1);
            let mut waiting = Box::pin(wait_for_query(
                &mut stream,
                &mut reader,
                &handle,
                Query::LibraryStats,
                41,
                &shutdown,
            ));
            assert!(waiting.as_mut().now_or_never().is_none());
            let reply = timeout(Duration::from_secs(2), queries.receive())
                .await
                .unwrap();
            assert!(!reply.is_cancelled());
            if shutdown_connection {
                stop.close();
            } else {
                drop(peer);
            }
            let result = timeout(Duration::from_secs(2), waiting).await.unwrap();
            if shutdown_connection {
                assert!(result.unwrap().is_none());
            } else {
                assert!(result.is_err());
            }
            assert!(reply.is_cancelled());
        });
    }
}

#[test]
fn query_cancel_flood_yields_to_executor_peers_and_keeps_terminal_progress() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct CancelFlood {
        frame: Vec<u8>,
        consumed: Arc<AtomicUsize>,
        limit: usize,
    }

    impl AsyncRead for CancelFlood {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _context: &mut TaskContext<'_>,
            output: &mut [u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let this = self.get_mut();
            let consumed = this.consumed.load(Ordering::Relaxed);
            // Always ready, but fail finitely if a missing yield monopolizes
            // one executor tick. No timer or competing OS thread is needed.
            if consumed >= this.limit {
                return std::task::Poll::Ready(Err(std::io::Error::other(
                    "query cancellation flood exceeded its cooperative budget",
                )));
            }
            let offset = consumed % this.frame.len();
            let count = output
                .len()
                .min(this.frame.len() - offset)
                .min(this.limit - consumed);
            output[..count].copy_from_slice(&this.frame[offset..offset + count]);
            this.consumed.store(consumed + count, Ordering::Relaxed);
            std::task::Poll::Ready(Ok(count))
        }
    }

    for shutdown_connection in [false, true] {
        let executor = async_executor::Executor::new();
        let (handle, queries) = CoreHandle::test_query_port();
        let (stop, shutdown) = async_channel::bounded(1);
        let mut encoded = Vec::new();
        encode_request_frame_into(&WireRequest::CancelRead(40), &mut encoded).unwrap();
        let stale = encoded.repeat(WAIT_INPUT_BUDGET * 4);
        let mut reader = RequestReader::default();
        encode_request_frame_into(&WireRequest::CancelRead(41), &mut encoded).unwrap();
        let consumed = Arc::new(AtomicUsize::new(0));
        let flood = CancelFlood {
            limit: encoded.len() * WAIT_INPUT_BUDGET * 16,
            frame: encoded,
            consumed: consumed.clone(),
        };
        let mut input = futures::io::Cursor::new(stale).chain(flood);
        let waiting = executor.spawn(async move {
            wait_for_query(
                &mut input,
                &mut reader,
                &handle,
                Query::LibraryStats,
                41,
                &shutdown,
            )
            .await
        });

        assert!(executor.try_tick());
        assert!(!waiting.is_finished());
        assert_eq!(
            consumed.load(Ordering::Relaxed),
            0,
            "one tick must not drain the stale cancellation backlog"
        );
        let reply = queries
            .receive()
            .now_or_never()
            .expect("stale cancellations must not starve query admission");
        assert!(reply.ticket_is_current());
        for _ in 0..8 {
            assert!(executor.try_tick());
            if !reply.ticket_is_current() {
                break;
            }
        }
        assert!(consumed.load(Ordering::Relaxed) > 0);
        assert!(!reply.ticket_is_current());

        // The cancellation source remains ready throughout these ticks.
        // A distinct task on the same executor must still finish.
        let sibling = executor.spawn(async {});
        for _ in 0..4 {
            assert!(executor.try_tick());
        }
        assert!(sibling.now_or_never().is_some());
        assert!(!waiting.is_finished());
        assert!(
            !reply.is_cancelled(),
            "logical cancellation must keep the physical reply slot"
        );

        let reply = if shutdown_connection {
            stop.close();
            Some(reply)
        } else {
            reply.respond(QueryResponse {
                revisions: Default::default(),
                result: Err(rivu_protocol::response::QueryError::Cancelled),
            });
            None
        };
        for _ in 0..4 {
            let _ = executor.try_tick();
        }
        let result = waiting
            .now_or_never()
            .expect("query reply and shutdown must progress during cancellation flood")
            .unwrap();
        if let Some(reply) = reply {
            assert!(result.is_none());
            assert!(reply.is_cancelled());
        } else {
            assert!(matches!(
                result.unwrap().unwrap().result,
                Err(rivu_protocol::response::QueryError::Cancelled)
            ));
        }
    }
}

#[test]
fn identified_cancel_retires_only_its_owner_and_retains_the_physical_reply() {
    async_io::block_on(async {
        let (handle, queries) = CoreHandle::test_query_port();
        let (mut peer, mut stream) = socket_pair();
        let mut reader = RequestReader::default();
        let (_stop, shutdown) = async_channel::bounded(1);
        let mut encoded = Vec::new();
        for id in [41, 42] {
            // Include a delayed cancellation from the previous request before
            // admitting this one. A stale control must not poison its ticket.
            encode_request_frame_into(&WireRequest::CancelRead(id - 1), &mut encoded).unwrap();
            peer.write_all(&encoded).await.unwrap();
            let mut waiting = Box::pin(wait_for_query(
                &mut stream,
                &mut reader,
                &handle,
                Query::LibraryStats,
                id,
                &shutdown,
            ));
            assert!(waiting.as_mut().now_or_never().is_none());
            let reply = timeout(Duration::from_secs(2), queries.receive())
                .await
                .unwrap();
            assert!(reply.ticket_is_current());
            assert!(!reply.is_cancelled());

            encode_request_frame_into(&WireRequest::CancelRead(id), &mut encoded).unwrap();
            peer.write_all(&encoded).await.unwrap();
            timeout(
                Duration::from_secs(2),
                futures_lite::future::or(
                    async {
                        let _ = waiting.as_mut().await;
                        panic!("cancellation released the physical read before its reply");
                    },
                    reply.owner_cancelled(),
                ),
            )
            .await
            .unwrap();
            assert!(!reply.ticket_is_current());
            assert!(
                !reply.is_cancelled(),
                "cancellation must retain the Core reply receiver"
            );
            assert!(waiting.as_mut().now_or_never().is_none());
            reply.respond(QueryResponse {
                revisions: Default::default(),
                result: Err(rivu_protocol::response::QueryError::Cancelled),
            });
            let response = waiting.await.unwrap().unwrap().unwrap();
            assert!(matches!(
                response.result,
                Err(rivu_protocol::response::QueryError::Cancelled)
            ));
        }
    });
}

#[test]
fn query_wait_rejects_non_control_without_dispatching_it() {
    async_io::block_on(async {
        let (handle, queries) = CoreHandle::test_query_port();
        let (mut peer, mut stream) = socket_pair();
        let mut reader = RequestReader::default();
        let (_stop, shutdown) = async_channel::bounded(1);
        let mut waiting = Box::pin(wait_for_query(
            &mut stream,
            &mut reader,
            &handle,
            Query::LibraryStats,
            41,
            &shutdown,
        ));
        assert!(waiting.as_mut().now_or_never().is_none());
        let reply = timeout(Duration::from_secs(2), queries.receive())
            .await
            .unwrap();
        let mut encoded = Vec::new();
        encode_request_frame_into(&WireRequest::RegisterDesktop, &mut encoded).unwrap();
        peer.write_all(&encoded).await.unwrap();
        let error = waiting.await.unwrap().unwrap().unwrap_err();
        assert!(error.to_string().contains("Concurrent IPC requests"));
        assert!(reply.is_cancelled());
    });
}

#[test]
fn maximum_request_consumes_no_byte_of_the_next_prefix() {
    async_io::block_on(async {
        let mut bytes = vec![0; 4 + MAX_REQUEST + 1];
        bytes[..4].copy_from_slice(&(MAX_REQUEST as u32).to_le_bytes());
        let mut input = bytes.as_slice();
        let mut reader = RequestReader::default();
        // The body isn't a request, but its legal frame must be consumed
        // in full before reporting the decode error, and no further.
        assert!(reader.read(&mut input).await.unwrap().is_err());
        assert_eq!(input.len(), 1);
    });
}

#[test]
fn adjacent_requests_are_read_one_frame_at_a_time() {
    async_io::block_on(async {
        let mut first = Vec::new();
        encode_request_frame_into(
            &WireRequest::ReadState(StateSections::ALL.into()),
            &mut first,
        )
        .unwrap();
        let mut second = Vec::new();
        encode_request_frame_into(
            &WireRequest::WaitState(rivu_protocol::response::StateRevisions::default().into()),
            &mut second,
        )
        .unwrap();
        let mut pipeline = first.clone();
        pipeline.extend_from_slice(&second);
        let mut input = pipeline.as_slice();
        let mut reader = RequestReader::default();
        assert!(reader.read_step(&mut input).await.unwrap().is_none());
        assert_eq!(input, &pipeline[4..]);
        assert!(matches!(
            reader.read(&mut input).await.unwrap().unwrap(),
            WireRequest::ReadState(_)
        ));
        assert_eq!(input, second.as_slice());
        assert!(matches!(
            reader.read(&mut input).await.unwrap().unwrap(),
            WireRequest::WaitState(_)
        ));
        assert!(input.is_empty());
    });
}

#[test]
fn query_wait_fragmented_oversized_prefix_rejects_without_reading_its_body() {
    for split in 1..4 {
        async_io::block_on(async {
            let (handle, queries) = CoreHandle::test_query_port();
            let (mut peer, mut stream) = socket_pair();
            let mut reader = RequestReader::default();
            let (_stop, shutdown) = async_channel::bounded(1);
            let mut waiting = Box::pin(wait_for_query(
                &mut stream,
                &mut reader,
                &handle,
                Query::LibraryStats,
                41,
                &shutdown,
            ));
            assert!(waiting.as_mut().now_or_never().is_none());
            let reply = timeout(Duration::from_secs(2), queries.receive())
                .await
                .unwrap();
            let prefix = (MAX_REQUEST as u32 + 1).to_le_bytes();
            peer.write_all(&prefix[..split]).await.unwrap();
            assert!(waiting.as_mut().now_or_never().is_none());
            assert!(!reply.is_cancelled());
            let body = [0x5a; 16];
            let mut remaining = prefix[split..].to_vec();
            remaining.extend_from_slice(&body);
            peer.write_all(&remaining).await.unwrap();
            assert!(
                timeout(Duration::from_secs(2), waiting)
                    .await
                    .unwrap()
                    .is_err()
            );
            assert!(reply.is_cancelled());
            assert_eq!(reader.pending.as_ref(), prefix.as_slice());
            let mut unread = [0; 16];
            timeout(Duration::from_secs(2), stream.read_exact(&mut unread))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(unread, body);
        });
    }
}

#[test]
fn query_wait_silent_partial_expiry_releases_reply() {
    async_io::block_on(async {
        let (handle, queries) = CoreHandle::test_query_port();
        let (mut peer, mut stream) = socket_pair();
        let mut reader = short_deadline_reader();
        let (_stop, shutdown) = async_channel::bounded(1);
        let waiting = wait_for_query(
            &mut stream,
            &mut reader,
            &handle,
            Query::LibraryStats,
            41,
            &shutdown,
        );
        let send_partial = async {
            let reply = timeout(Duration::from_secs(2), queries.receive())
                .await
                .unwrap();
            // Start the frame deadline only after Core holds the reply slot.
            peer.write_all(&[1]).await.unwrap();
            reply
        };
        let (result, reply) = timeout(Duration::from_secs(2), async {
            futures::join!(waiting, send_partial)
        })
        .await
        .unwrap();
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("frame completion timed out")
        );
        assert!(reply.is_cancelled());
    });
}

#[test]
fn wait_interrupt_yields_without_losing_the_next_frame() {
    async_io::block_on(async {
        let mut frame = Vec::new();
        encode_request_frame_into(&WireRequest::CancelRead(42), &mut frame).unwrap();
        let mut bytes = frame.repeat(WAIT_INPUT_BUDGET * 2);
        encode_request_frame_into(&WireRequest::RegisterDesktop, &mut frame).unwrap();
        bytes.extend_from_slice(&frame);
        let mut input = bytes.as_slice();
        let mut count = 0;
        let mut reader = RequestReader::default();
        let mut waiting = Box::pin(reader.read_wait_interrupt(&mut input, |id| {
            assert_eq!(id, 42);
            count += 1;
        }));
        assert!(waiting.as_mut().now_or_never().is_none());
        waiting.await.unwrap();
        assert_eq!(count, WAIT_INPUT_BUDGET * 2);
        assert!(input.is_empty());
    });
}

#[test]
fn late_query_cancel_does_not_retire_a_task_wait() {
    use rivu_protocol::{
        model::{RelocationPhase, RelocationTaskStatus},
        transport::read_response_frame,
    };
    async_io::block_on(async {
        for concurrent_request in [false, true] {
            let (mut peer, mut stream) = socket_pair();
            let mut reader = RequestReader::default();
            let mut write_buffer = Vec::new();
            let (_stop, shutdown) = async_channel::bounded(1);
            let (complete, result) = futures::channel::oneshot::channel();
            let mut waiting = Box::pin(serve_task_wait(
                &mut stream,
                &mut reader,
                &mut write_buffer,
                async { result.await.unwrap() },
                &shutdown,
            ));
            let mut frame = Vec::new();
            encode_request_frame_into(&WireRequest::CancelRead(42), &mut frame).unwrap();
            peer.write_all(&frame).await.unwrap();
            assert!(waiting.as_mut().now_or_never().is_none());
            if concurrent_request {
                encode_request_frame_into(&WireRequest::RegisterDesktop, &mut frame).unwrap();
                peer.write_all(&frame).await.unwrap();
            } else {
                complete
                    .send(Ok(TaskOutcome::Relocation(RelocationTaskStatus {
                        id: 7,
                        source_id: 1,
                        target_id: 2,
                        phase: RelocationPhase::Completed,
                        error: None,
                    })))
                    .unwrap();
            }
            let keep_session = timeout(Duration::from_secs(2), waiting)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(keep_session, !concurrent_request);
            drop(stream);
            let response = read_response_frame(&mut peer, &mut BytesMut::new())
                .await
                .unwrap();
            if concurrent_request {
                assert!(
                    matches!(response, WireResponse::Error(message) if message.contains("Concurrent IPC requests"))
                );
            } else {
                assert!(
                    matches!(response, WireResponse::Task(Ok(TaskOutcome::Relocation(task))) if task.id == 7)
                );
            }
        }
    });
}

#[test]
fn state_wait_rechecks_after_registration_without_a_notification() {
    async_io::block_on(async {
        let (handle, _queries) = CoreHandle::test_query_port();
        let (_peer, mut stream) = socket_pair();
        let mut reader = RequestReader::default();
        let mut write_buffer = Vec::new();
        let (_stop, shutdown) = async_channel::bounded(1);
        let baseline = handle.state_revisions();
        let mut connection = ConnectionWatch::default();
        let waiting = wait_for_state(
            &mut stream,
            &mut reader,
            &mut write_buffer,
            &handle,
            &mut connection,
            baseline.into(),
            &shutdown,
        );
        assert_eq!(handle.test_revision_subscriptions().1, 1);
        // Simulate publication whose wakeup was missed at registration. The
        // state recheck must complete even though no channel item exists.
        let current = handle.test_advance_revision(false);
        assert!(matches!(
            timeout(Duration::from_secs(2), waiting).await.unwrap().unwrap(),
            Some(state) if state.revisions == current && state.sections().library
        ));
        assert_eq!(handle.test_revision_subscriptions(), (1, 1));
        let first = connection.subscription.as_ref().unwrap().1.clone();
        // An immediate delta consumes its coalesced notification and reuses the receiver.
        let current = handle.test_advance_revision(true);
        assert!(!first.is_empty());
        assert!(matches!(
            wait_for_state(
                &mut stream, &mut reader, &mut write_buffer, &handle, &mut connection, baseline.into(), &shutdown,
            ).await.unwrap(),
            Some(state) if state.revisions == current && state.sections().library
        ));
        assert!(first.is_empty());
        let waiting = wait_for_state(
            &mut stream,
            &mut reader,
            &mut write_buffer,
            &handle,
            &mut connection,
            current.into(),
            &shutdown,
        );
        handle.test_advance_revision(true);
        assert!(waiting.await.unwrap().unwrap().sections().library);
        assert!(first.same_channel(&connection.subscription.as_ref().unwrap().1));
        drop(first);
        // Changing selection retires the old registration even if the new
        // wait finds an immediate delta and needs no receiver of its own.
        let library = StateWatch {
            revisions: baseline,
            sections: StateSections {
                library: true,
                ..Default::default()
            },
        };
        assert!(
            wait_for_state(
                &mut stream,
                &mut reader,
                &mut write_buffer,
                &handle,
                &mut connection,
                library,
                &shutdown,
            )
            .await
            .unwrap()
            .unwrap()
            .sections()
            .library
        );
        assert!(connection.subscription.is_none());
        handle.test_advance_revision(true);
        assert_eq!(handle.test_revision_subscriptions(), (0, 0));
    });
}

#[test]
fn state_watch_coalesces_notifications_and_releases_on_connection_exit() {
    use rivu_protocol::transport::read_response_frame;

    if rivu_utils::test_support::run_in_subprocess(Duration::from_secs(20)) {
        return;
    }
    enum Exit {
        Revision,
        ConcurrentRead,
        Shutdown,
        Disconnect,
        MalformedCancel,
    }
    for exit in [
        Exit::Revision,
        Exit::ConcurrentRead,
        Exit::Shutdown,
        Exit::Disconnect,
        Exit::MalformedCancel,
    ] {
        async_io::block_on(async {
            let (handle, _queries) = CoreHandle::test_query_port();
            let (mut peer, mut stream) = socket_pair();
            let mut reader = RequestReader::default();
            let mut write_buffer = Vec::new();
            let (stop, shutdown) = async_channel::bounded(1);
            let baseline = handle.state_revisions();
            let mut connection = ConnectionWatch::default();
            let mut waiting = Box::pin(wait_for_state(
                &mut stream,
                &mut reader,
                &mut write_buffer,
                &handle,
                &mut connection,
                baseline.into(),
                &shutdown,
            ));
            assert!(waiting.as_mut().now_or_never().is_none());
            let mut cancel = Vec::new();
            encode_request_frame_into(&WireRequest::CancelRead(42), &mut cancel).unwrap();
            peer.write_all(&cancel).await.unwrap();
            assert!(waiting.as_mut().now_or_never().is_none());
            assert_eq!(handle.test_revision_subscriptions(), (1, 1));
            match exit {
                Exit::Revision => {
                    handle.test_advance_revision(true);
                    let current = handle.test_advance_revision(true);
                    assert!(matches!(
                        timeout(Duration::from_secs(2), waiting).await.unwrap().unwrap(),
                        Some(state) if state.revisions == current && state.sections().library
                    ));
                }
                Exit::ConcurrentRead | Exit::MalformedCancel => {
                    let mut encoded = Vec::new();
                    if matches!(exit, Exit::ConcurrentRead) {
                        encode_request_frame_into(
                            &WireRequest::ReadState(StateSections::ALL.into()),
                            &mut encoded,
                        )
                        .unwrap();
                    } else {
                        // A cancel tag without its ID is a decode error, not a control.
                        encoded.extend_from_slice(&[
                            2,
                            0,
                            0,
                            0,
                            rivu_protocol::wire::PROTOCOL_VERSION,
                            rivu_protocol::wire::RequestTag::CancelRead as u8,
                        ]);
                    }
                    peer.write_all(&encoded).await.unwrap();
                    assert!(
                        timeout(Duration::from_secs(2), waiting)
                            .await
                            .unwrap()
                            .unwrap()
                            .is_none()
                    );
                    assert!(matches!(
                        timeout(Duration::from_secs(2), read_response_frame(&mut peer, &mut BytesMut::new()))
                            .await.unwrap().unwrap(),
                        WireResponse::Error(message) if message.contains("Concurrent IPC requests")
                    ));
                }
                Exit::Shutdown => {
                    stop.close();
                    assert!(
                        timeout(Duration::from_secs(2), waiting)
                            .await
                            .unwrap()
                            .unwrap()
                            .is_none()
                    );
                }
                Exit::Disconnect => {
                    drop(peer);
                    assert!(
                        timeout(Duration::from_secs(2), waiting)
                            .await
                            .unwrap()
                            .is_err()
                    );
                }
            }
            drop(connection);
            let (slots, live) = handle.test_revision_subscriptions();
            assert_eq!(live, 0);
            assert!(slots <= 1);
            // Starting the next wait must not grow the registry.
            let baseline = handle.state_revisions();
            let (_peer, mut stream) = socket_pair();
            let (_stop, shutdown) = async_channel::bounded(1);
            let mut connection = ConnectionWatch::default();
            let waiting = wait_for_state(
                &mut stream,
                &mut reader,
                &mut write_buffer,
                &handle,
                &mut connection,
                baseline.into(),
                &shutdown,
            );
            assert_eq!(handle.test_revision_subscriptions(), (1, 1));
            let current = handle.test_advance_revision(true);
            assert!(matches!(
                timeout(Duration::from_secs(2), waiting).await.unwrap().unwrap(),
                Some(state) if state.revisions == current && state.sections().library
            ));
            drop(connection);
            let (slots, live) = handle.test_revision_subscriptions();
            assert_eq!(live, 0);
            assert!(slots <= 1);
        });
    }
}
