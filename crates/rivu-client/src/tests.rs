use super::*;
use rivu_protocol::{
    model::Command,
    test_support::{
        complete_test_handshake, complete_test_handshake_for_instance, read_test_command,
        read_test_request, reply_test_command, write_test_response,
    },
    transport::encode_response_frame_into,
    wire::CommandReceipt,
    wire::{HelloResponse, wire_state},
};
use rivu_utils::test_support::socket_test_directory;
use std::sync::{Condvar, Mutex};

mod session;

#[derive(Default)]
struct ClockState {
    now: Duration,
    observed: Duration,
}

/// Command-response clock only: socket handshakes retain real deadlines.
#[derive(Default)]
pub(super) struct ResponseClock {
    state: Mutex<ClockState>,
    changed: event_listener::Event,
    observed: Condvar,
}

impl ResponseClock {
    pub(super) fn now(&self) -> Duration {
        self.state.lock().unwrap().now
    }

    fn advance_and_wait_for_poll(&self, now: Duration) {
        let mut state = self.state.lock().unwrap();
        assert!(now > state.now);
        state.now = now;
        self.changed.notify(usize::MAX);
        // This is a stuck-test watchdog, not the response deadline. The
        // server cannot reply until the client has checked the new time.
        let (_state, watchdog) = self
            .observed
            .wait_timeout_while(state, Duration::from_secs(5), |state| state.observed < now)
            .unwrap();
        assert!(!watchdog.timed_out(), "response deadline was not polled");
    }

    pub(super) async fn timeout_at<T>(
        &self,
        deadline: Duration,
        operation: impl Future<Output = T>,
    ) -> Result<T, rivu_protocol::transport::Elapsed> {
        future::or(async { Ok(operation.await) }, async {
            loop {
                let listener = self.changed.listen();
                let expired = {
                    let mut state = self.state.lock().unwrap();
                    state.observed = state.now;
                    self.observed.notify_all();
                    state.now >= deadline
                };
                if expired {
                    return Err(rivu_protocol::transport::Elapsed);
                }
                listener.await;
            }
        })
        .await
    }
}

fn isolate_socket_test() -> bool {
    // Includes accept before handshake and waits whose cancellation is
    // itself under test. Socket I/O deadlines alone cannot bound these.
    rivu_utils::test_support::run_in_subprocess(Duration::from_secs(15))
}

#[test]
fn optimize_database_accepts_long_running_operation_reply() {
    if isolate_socket_test() {
        return;
    }

    use std::os::unix::net::UnixListener;

    let directory = socket_test_directory();
    let listener =
        UnixListener::bind_addr(&rivu_protocol::wire::address(directory.path()).unwrap()).unwrap();
    let mut client = client_session(directory.path());
    let clock = Arc::new(ResponseClock::default());
    client.response_clock = Some(clock.clone());
    let server = std::thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        complete_test_handshake(&mut stream);
        assert!(matches!(
            read_test_command(&mut stream),
            Command::OptimizeDatabase
        ));
        // Advance the response clock, then wait until the client's timeout
        // branch has observed it before making the response readable.
        clock.advance_and_wait_for_poll(Duration::from_secs(121));
        reply_test_command(&mut stream, CommandReceipt::from_result(Ok(()), 17).into());
    });

    let ack = client.request_command(Command::OptimizeDatabase).unwrap();
    assert!(ack.is_success());
    assert_eq!(ack.receipt().unwrap().revision, 17);
    server.join().unwrap();
}

#[test]
fn command_timeout_is_unknown_and_next_request_is_not_a_replay() {
    if isolate_socket_test() {
        return;
    }

    use rivu_protocol::model::Command;
    use std::{io::Read, os::unix::net::UnixListener};

    let directory = socket_test_directory();
    let listener =
        UnixListener::bind_addr(&rivu_protocol::wire::address(directory.path()).unwrap()).unwrap();
    let clock = Arc::new(ResponseClock::default());
    let command_clock = clock.clone();
    let server = std::thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        complete_test_handshake(&mut stream);
        assert!(
            matches!(read_test_command(&mut stream), Command::CreatePlaylist { name } if name == "first")
        );
        command_clock.advance_and_wait_for_poll(
            rivu_protocol::transport::response_timeout(query_wait_timeout())
                + Duration::from_secs(1),
        );
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        let mut stream = listener.accept().unwrap().0;
        complete_test_handshake(&mut stream);
        assert!(
            matches!(read_test_command(&mut stream), Command::CreatePlaylist { name } if name == "second")
        );
        reply_test_command(&mut stream, CommandReceipt::from_result(Ok(()), 2).into());
    });
    let mut client = client_session(directory.path());
    client.response_clock = Some(clock);
    let error = client
        .request_command(Command::CreatePlaylist {
            name: "first".into(),
        })
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<CommandFailure>().unwrap().status,
        AckStatus::Unknown
    );
    assert!(
        client
            .request_command(Command::CreatePlaylist {
                name: "second".into()
            })
            .unwrap()
            .is_success()
    );
    server.join().unwrap();
}

#[test]
fn handshake_and_encoding_failures_do_not_send_a_command() {
    if isolate_socket_test() {
        return;
    }

    use rivu_protocol::model::Command;
    use std::{io::Read, os::unix::net::UnixListener};

    let directory = socket_test_directory();
    let listener =
        UnixListener::bind_addr(&rivu_protocol::wire::address(directory.path()).unwrap()).unwrap();
    let server = std::thread::spawn(move || {
        // First connection closes before Hello completes, so nothing was sent.
        drop(listener.accept().unwrap().0);
        let mut stream = listener.accept().unwrap().0;
        complete_test_handshake(&mut stream);
        // An oversized command fails encoding and the session closes it.
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    });
    let mut client = client_session(directory.path());
    let error = client.request_command(Command::Pause).unwrap_err();
    assert_eq!(
        error.downcast_ref::<CommandFailure>().unwrap().status,
        AckStatus::NotAdmitted
    );
    let error = client
        .request_command(Command::Scan {
            paths: vec![PathBuf::from("x".repeat(rivu_protocol::wire::MAX_REQUEST))],
            force: false,
        })
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<CommandFailure>().unwrap().status,
        AckStatus::NotAdmitted
    );
    server.join().unwrap();
}

#[test]
fn session_cancellation_wakes_all_waiters_and_remains_cancelled() {
    use std::{
        future::Future,
        sync::atomic::AtomicUsize,
        task::{Context, Wake, Waker},
    };

    #[derive(Default)]
    struct WakeCount(AtomicUsize);
    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let stop = SessionCancellation::default();
    let clone = stop.clone();
    let mut first = Box::pin(stop.cancelled());
    let mut second = Box::pin(clone.cancelled());
    let first_wakes = Arc::new(WakeCount::default());
    let second_wakes = Arc::new(WakeCount::default());
    let first_waker = Waker::from(first_wakes.clone());
    let second_waker = Waker::from(second_wakes.clone());
    assert!(
        first
            .as_mut()
            .poll(&mut Context::from_waker(&first_waker))
            .is_pending()
    );
    assert!(
        second
            .as_mut()
            .poll(&mut Context::from_waker(&second_waker))
            .is_pending()
    );
    assert_eq!(first_wakes.0.load(Ordering::SeqCst), 0);
    assert_eq!(second_wakes.0.load(Ordering::SeqCst), 0);

    clone.cancel();
    clone.cancel();
    assert!(stop.is_cancelled());
    // Each registered observer is woken by cancel, not merely ready on a repoll.
    assert_ne!(first_wakes.0.load(Ordering::SeqCst), 0);
    assert_ne!(second_wakes.0.load(Ordering::SeqCst), 0);
    assert!(
        first
            .as_mut()
            .poll(&mut Context::from_waker(&first_waker))
            .is_ready()
    );
    assert!(
        second
            .as_mut()
            .poll(&mut Context::from_waker(&second_waker))
            .is_ready()
    );

    // A waiter first polled after cancellation must not need another notify.
    let mut late = Box::pin(stop.cancelled());
    let mut context = Context::from_waker(Waker::noop());
    assert!(late.as_mut().poll(&mut context).is_ready());
}

#[test]
fn cancelled_exchange_releases_partial_bulk_buffers() {
    let directory = socket_test_directory();
    let mut client = client_session(directory.path());
    client.read_buffer.resize(1024 * 1024, 0);
    client.write_buffer.resize(1024 * 1024, 0);
    client.cancel();
    assert!(client.get_state(StateSections::ALL).is_err());
    assert!(client.read_buffer.is_empty());
    assert!(client.read_buffer.capacity() <= rivu_protocol::transport::RETAINED_BUFFER_LIMIT);
    assert!(client.write_buffer.capacity() <= rivu_protocol::transport::RETAINED_BUFFER_LIMIT);
}

#[test]
fn bound_task_instance_mismatch_sends_neither_lookup_nor_cancel() {
    if isolate_socket_test() {
        return;
    }

    use std::{io::Read, os::unix::net::UnixListener};

    for cancel in [false, true] {
        let directory = socket_test_directory();
        let listener =
            UnixListener::bind_addr(&rivu_protocol::wire::address(directory.path()).unwrap())
                .unwrap();
        let server = std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            assert!(matches!(
                read_test_request(&mut stream),
                WireRequest::Hello(_)
            ));
            // The pinned identity takes precedence even over invalid state sections.
            write_test_response(
                &mut stream,
                WireResponse::Hello(HelloResponse {
                    instance_id: 22u32.to_le_bytes(),
                    state: wire_state(StateResponse {
                        current_track: Some(Default::default()),
                        ..Default::default()
                    }),
                }),
            );
            // A mismatched Hello must close the connection, not emit a task frame.
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        });
        let mut client = client_session(directory.path());
        client.bind_instance(21).unwrap();
        let error = if cancel {
            client
                .request_command(Command::CancelScan { id: 7 })
                .unwrap_err()
        } else {
            client.lookup_task(TaskTarget::Scan { id: 7 }).unwrap_err()
        };
        assert!(error.downcast_ref::<InstanceChanged>().is_some());
        assert_eq!(client.instance_id(), None);
        server.join().unwrap();
    }
}

#[test]
fn cancelling_a_pending_handshake_never_sends_the_command() {
    if isolate_socket_test() {
        return;
    }

    use std::{io::Read, os::unix::net::UnixListener};

    let directory = socket_test_directory();
    let listener =
        UnixListener::bind_addr(&rivu_protocol::wire::address(directory.path()).unwrap()).unwrap();
    let mut client = client_session(directory.path());
    let stop = client.cancellation();
    let server = std::thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert!(matches!(
            read_test_request(&mut stream),
            WireRequest::Hello(_)
        ));
        // Cancel after Hello was sent, before allowing the handshake to finish.
        stop.cancel();
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    });
    let error = client.request_command(Command::Pause).unwrap_err();
    assert_eq!(
        error.downcast_ref::<CommandFailure>().unwrap().status,
        AckStatus::NotAdmitted
    );
    assert_eq!(client.instance_id(), None);
    server.join().unwrap();
}

#[test]
fn cancelling_a_sent_command_is_unknown_and_never_replays_it() {
    if isolate_socket_test() {
        return;
    }

    use std::{io::Read, os::unix::net::UnixListener};

    let directory = socket_test_directory();
    let listener =
        UnixListener::bind_addr(&rivu_protocol::wire::address(directory.path()).unwrap()).unwrap();
    let mut client = client_session(directory.path());
    let stop = client.cancellation();
    let server = std::thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        complete_test_handshake(&mut stream);
        assert!(matches!(
            read_test_command(&mut stream),
            Command::CreatePlaylist { name } if name == "accepted-once"
        ));
        // Receipt is synchronized before cancellation; no timing assumption
        // can misclassify this exchange as a pre-write cancellation.
        stop.cancel();
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        listener.set_nonblocking(true).unwrap();
        listener
    });
    let error = client
        .request_command(Command::CreatePlaylist {
            name: "accepted-once".into(),
        })
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<CommandFailure>().unwrap().status,
        AckStatus::Unknown
    );
    assert_eq!(client.instance_id(), None);
    let listener = server.join().unwrap();
    // Stopping a session is sticky, even for a later explicit request.
    let error = client.request_command(Command::Pause).unwrap_err();
    assert_eq!(
        error.downcast_ref::<CommandFailure>().unwrap().status,
        AckStatus::NotAdmitted
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn cancelling_a_blocked_watch_wakes_the_session_and_closes_the_socket() {
    if isolate_socket_test() {
        return;
    }

    use std::{io::Read, os::unix::net::UnixListener, sync::mpsc};

    let directory = socket_test_directory();
    let listener =
        UnixListener::bind_addr(&rivu_protocol::wire::address(directory.path()).unwrap()).unwrap();
    let (watch_started, wait_for_watch) = mpsc::sync_channel(0);
    let server = std::thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        complete_test_handshake(&mut stream);
        assert!(matches!(
            read_test_request(&mut stream),
            WireRequest::WaitState(_)
        ));
        watch_started.send(()).unwrap();
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    });
    let mut client = client_session(directory.path());
    let stop = client.cancellation();
    let cancellation = std::thread::spawn(move || {
        wait_for_watch.recv().unwrap();
        stop.cancel();
    });
    assert!(
        client
            .wait_state_until(StateRevisions::default().into())
            .unwrap()
            .is_none()
    );
    assert!(client.stream.is_none());
    cancellation.join().unwrap();
    server.join().unwrap();
}
#[test]
fn cancelling_a_task_wait_closes_the_existing_session() {
    if isolate_socket_test() {
        return;
    }

    use std::{io::Read, os::unix::net::UnixListener, sync::mpsc};
    let directory = socket_test_directory();
    let listener =
        UnixListener::bind_addr(&rivu_protocol::wire::address(directory.path()).unwrap()).unwrap();
    let (started, waiting) = mpsc::sync_channel(0);
    let server = std::thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        complete_test_handshake(&mut stream);
        assert!(matches!(
            read_test_request(&mut stream),
            WireRequest::WaitTask(rivu_protocol::model::TaskTarget::Scan { id: 7 })
        ));
        started.send(()).unwrap();
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    });
    let mut client = client_session(directory.path());
    let stop = client.cancellation();
    let cancellation = std::thread::spawn(move || {
        waiting.recv().unwrap();
        stop.cancel();
    });
    assert!(
        client
            .wait_task(rivu_protocol::model::TaskTarget::Scan { id: 7 })
            .is_err()
    );
    assert!(client.stream.is_none());
    cancellation.join().unwrap();
    server.join().unwrap();
}

#[test]
fn task_wait_preserves_typed_error_but_disconnects_wrong_response() {
    if isolate_socket_test() {
        return;
    }

    use std::{io::Read, os::unix::net::UnixListener};
    let directory = socket_test_directory();
    let listener =
        UnixListener::bind_addr(&rivu_protocol::wire::address(directory.path()).unwrap()).unwrap();
    let server = std::thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        complete_test_handshake(&mut stream);
        assert!(matches!(
            read_test_request(&mut stream),
            WireRequest::WaitTask(_)
        ));
        write_test_response(
            &mut stream,
            WireResponse::Task(Err(rivu_protocol::response::QueryError::Message(
                "expired".into(),
            ))),
        );
        assert!(matches!(
            read_test_request(&mut stream),
            WireRequest::WaitTask(_)
        ));
        write_test_response(
            &mut stream,
            WireResponse::State(wire_state(StateResponse::default())),
        );
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    });
    let mut client = client_session(directory.path());
    let target = rivu_protocol::model::TaskTarget::Scan { id: 7 };
    let error = client.wait_task(target).unwrap_err();
    assert!(
        error
            .downcast_ref::<rivu_protocol::response::QueryError>()
            .is_some()
    );
    assert_eq!(client.instance_id(), Some(1));
    assert!(client.wait_task(target).is_err());
    assert!(client.stream.is_none());
    server.join().unwrap();
}
#[test]
fn read_protocol_errors_reconnect_without_discarding_business_errors() {
    if isolate_socket_test() {
        return;
    }

    use rivu_protocol::response::{QueryError, QueryRevisions};
    use std::{io::Read, os::unix::net::UnixListener};

    for kind in 0..4 {
        let directory = socket_test_directory();
        let listener =
            UnixListener::bind_addr(&rivu_protocol::wire::address(directory.path()).unwrap())
                .unwrap();
        let server = std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            complete_test_handshake(&mut stream);
            if kind == 1 {
                assert!(matches!(
                    read_test_request(&mut stream),
                    WireRequest::Query(_)
                ));
                write_test_response(
                    &mut stream,
                    WireResponse::Query(QueryResponse {
                        revisions: QueryRevisions::default(),
                        result: Err(QueryError::RevisionChanged),
                    }),
                );
            }
            let request = read_test_request(&mut stream);
            let response = if kind == 3 {
                assert!(matches!(request, WireRequest::WaitState(_)));
                WireResponse::Error("Interrupted state wait".into())
            } else {
                WireResponse::Command(CommandReceipt::from_result(Ok(()), 1).into())
            };
            write_test_response(&mut stream, response);
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
            let mut stream = listener.accept().unwrap().0;
            complete_test_handshake(&mut stream);
        });
        let mut client = client_session(directory.path());
        client.get_state(StateSections::default()).unwrap();
        if kind == 1 {
            assert_eq!(
                client
                    .query(Query::LibraryStats)
                    .unwrap()
                    .result
                    .unwrap_err(),
                QueryError::RevisionChanged
            );
            assert_eq!(client.instance_id(), Some(1));
        }
        let failed = match kind {
            0 => client.get_state(StateSections::default()).is_err(),
            1 => client.query(Query::LibraryStats).is_err(),
            _ => client.wait_state(StateRevisions::default().into()).is_err(),
        };
        assert!(failed);
        assert!(client.stream.is_none());
        assert_eq!(client.instance_id(), None);
        client.get_state(StateSections::default()).unwrap();
        assert_eq!(client.instance_id(), Some(1));
        server.join().unwrap();
    }
}

#[test]
fn command_refusal_reuses_only_the_valid_session() {
    if isolate_socket_test() {
        return;
    }

    let directory = socket_test_directory();
    let listener = std::os::unix::net::UnixListener::bind_addr(
        &rivu_protocol::wire::address(directory.path()).unwrap(),
    )
    .unwrap();
    let server = std::thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        complete_test_handshake(&mut stream);
        for refusal in [
            CommandRefusal::InvalidCommand("invalid".into()),
            CommandRefusal::MalformedCommand("malformed".into()),
        ] {
            assert!(matches!(
                read_test_request(&mut stream),
                WireRequest::Command(_)
            ));
            write_test_response(
                &mut stream,
                WireResponse::Command(CommandReply::Refused(refusal)),
            );
        }
        drop(stream);
        let mut stream = listener.accept().unwrap().0;
        complete_test_handshake(&mut stream);
    });
    let mut client = client_session(directory.path());
    let invalid = client.request_command(Command::DismissError).unwrap();
    assert_eq!(invalid.status(), AckStatus::NotAdmitted);
    assert_eq!(client.instance_id(), Some(1));
    let malformed = client.request_command(Command::DismissError).unwrap();
    assert_eq!(malformed.status(), AckStatus::NotAdmitted);
    assert_eq!(malformed.error(), Some("malformed"));
    assert_eq!(client.instance_id(), None);
    client.get_state(StateSections::default()).unwrap();
    server.join().unwrap();
}

#[test]
fn conditional_reads_preserve_omitted_state_and_rebind_through_full_hello() {
    if isolate_socket_test() {
        return;
    }

    use rivu_protocol::model::{ConfigurationState, SystemState};
    use std::os::unix::net::UnixListener;

    fn response(
        revisions: StateRevisions,
        query_batch_size: Option<u32>,
        runtime: bool,
    ) -> StateResponse {
        StateResponse {
            revisions,
            configuration: query_batch_size.map(|query_batch_size| {
                let mut state = ConfigurationState::default();
                Arc::make_mut(&mut state.config).query_batch_size = query_batch_size;
                state.config_path = "/server/config.toml".into();
                state
            }),
            system: runtime.then(|| SystemState {
                last_error: Some(format!("runtime {}", revisions.system)),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    let directory = socket_test_directory();
    let listener =
        UnixListener::bind_addr(&rivu_protocol::wire::address(directory.path()).unwrap()).unwrap();
    let initial = StateRevisions {
        system: 1,
        configuration: 1,
        ..Default::default()
    };
    let current = StateRevisions {
        configuration: 2,
        ..initial
    };
    let latest = StateRevisions {
        system: 3,
        ..current
    };
    let runtime = StateSections {
        system: true,
        ..Default::default()
    };
    let configuration = StateSections {
        configuration: true,
        ..Default::default()
    };
    let initial_sections = StateSections {
        system: true,
        ..configuration
    };
    let server = std::thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert!(
            matches!(read_test_request(&mut stream), WireRequest::Hello(sections) if sections == initial_sections)
        );
        write_test_response(
            &mut stream,
            WireResponse::Hello(HelloResponse {
                instance_id: 1u32.to_le_bytes(),
                state: wire_state(response(initial, Some(37), true)),
            }),
        );
        assert!(
            matches!(read_test_request(&mut stream), WireRequest::ReadState(request)
            if request == (StateRequest { sections: runtime, since: Some(initial) }))
        );
        write_test_response(
            &mut stream,
            WireResponse::State(wire_state(response(current, None, false))),
        );
        assert!(
            matches!(read_test_request(&mut stream), WireRequest::WaitState(revisions)
            if revisions == initial.into())
        );
        write_test_response(
            &mut stream,
            WireResponse::State(wire_state(response(current, Some(58), false))),
        );
        assert!(
            matches!(read_test_request(&mut stream), WireRequest::ReadState(request)
            if request == (StateRequest {
                sections: configuration,
                since: Some(initial),
            }))
        );
        // The failed selective read is not replayed. The caller explicitly retries later.
        drop(stream);

        for instance_id in [1u32, 2] {
            let mut stream = listener.accept().unwrap().0;
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            assert!(
                matches!(read_test_request(&mut stream), WireRequest::Hello(sections) if sections == configuration)
            );
            write_test_response(
                &mut stream,
                WireResponse::Hello(HelloResponse {
                    instance_id: instance_id.to_le_bytes(),
                    state: wire_state(response(
                        latest,
                        Some(if instance_id == 1 { 91 } else { 99 }),
                        false,
                    )),
                }),
            );
            let mut byte = [0];
            assert_eq!(std::io::Read::read(&mut stream, &mut byte).unwrap(), 0);
        }
    });
    let mut client = client_session(directory.path());
    // Even an equal-looking baseline cannot suppress the first snapshot.
    let first = client.get_state_since(initial_sections, initial).unwrap();
    assert!(first.system.is_some());
    assert!(first.configuration.is_some());
    client.bind_instance(1).unwrap();
    let mut observed = rivu_protocol::response::ObservedState::new(1);
    assert!(observed.apply(1, first));
    let retained = Arc::clone(&observed.snapshot().configuration.config);
    let unchanged = client.get_state_since(runtime, observed.applied()).unwrap();
    assert_eq!(unchanged.revisions, current);
    assert!(unchanged.sections().is_empty());
    assert!(observed.apply(1, unchanged));
    assert_eq!(observed.applied(), initial);
    assert!(Arc::ptr_eq(
        &retained,
        &observed.snapshot().configuration.config
    ));
    let delta = client.wait_state(observed.applied().into()).unwrap();
    assert_eq!(delta.revisions, current);
    assert_eq!(delta.sections(), configuration);
    assert_eq!(delta.configuration.unwrap().config.query_batch_size, 58);
    assert!(
        client
            .get_state_since(configuration, observed.applied())
            .is_err()
    );
    assert_eq!(client.instance_id(), None);
    assert_eq!(
        observed.snapshot().configuration.config.query_batch_size,
        37
    );
    assert_eq!(observed.applied(), initial);

    // A disconnected session must not compare even matching tokens before Hello.
    let update = client.get_state_since(configuration, latest).unwrap();
    assert_eq!(client.instance_id(), Some(1));
    assert_eq!(update.sections(), configuration);
    assert!(observed.apply(1, update));
    assert_eq!(
        observed.snapshot().configuration.config.query_batch_size,
        91
    );
    assert_eq!(
        observed.snapshot().system.last_error.as_deref(),
        Some("runtime 1")
    );
    assert_eq!(latest.changed_since(observed.applied()), runtime);
    client.disconnect();
    let error = client
        .get_state_since(configuration, observed.applied())
        .unwrap_err();
    assert!(error.downcast_ref::<InstanceChanged>().is_some());
    assert_eq!(
        observed.snapshot().configuration.config.query_batch_size,
        91
    );
    assert_eq!(observed.applied().configuration, 2);
    assert_eq!(client.instance_id(), None);
    server.join().unwrap();
}

#[test]
fn task_lookup_and_wait_validate_identity_and_completion() {
    if isolate_socket_test() {
        return;
    }

    use rivu_protocol::{
        model::{ScanPhase, ScanProgress, ScanTaskStatus, TaskTarget},
        response::TaskOutcome,
    };
    use std::{io::Read, os::unix::net::UnixListener};
    for (lookup, id, phase) in [
        (false, 8, ScanPhase::Completed),
        (false, 7, ScanPhase::Saving),
        (true, 8, ScanPhase::Completed),
        (true, 7, ScanPhase::Saving),
    ] {
        let directory = socket_test_directory();
        let listener =
            UnixListener::bind_addr(&rivu_protocol::wire::address(directory.path()).unwrap())
                .unwrap();
        let server = std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            complete_test_handshake(&mut stream);
            let target = TaskTarget::Scan { id: 7 };
            match read_test_request(&mut stream) {
                WireRequest::LookupTask(actual) if lookup => assert_eq!(actual, target),
                WireRequest::WaitTask(actual) if !lookup => assert_eq!(actual, target),
                _ => panic!("unexpected task request"),
            }
            let status = TaskOutcome::Scan(ScanTaskStatus {
                id,
                progress: ScanProgress {
                    phase,
                    processed: 0,
                    total: None,
                    errors: 0,
                    path: None,
                },
                message: String::new(),
                library_committed: false,
                playlist_id: None,
                error: None,
            });
            write_test_response(
                &mut stream,
                if lookup {
                    WireResponse::TaskLookup(TaskLookup::Found(status))
                } else {
                    WireResponse::Task(Ok(status))
                },
            );
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        });
        let mut client = client_session(directory.path());
        let target = TaskTarget::Scan { id: 7 };
        if lookup && id == 7 {
            assert!(matches!(
                client.lookup_task(target).unwrap(),
                TaskLookup::Found(_)
            ));
            assert!(client.instance_id().is_some());
            drop(client);
        } else {
            if lookup {
                assert!(client.lookup_task(target).is_err());
            } else {
                assert!(client.wait_task(target).is_err());
            }
            assert!(client.stream.is_none());
            assert_eq!(client.instance_id(), None);
        }
        server.join().unwrap();
    }
}
