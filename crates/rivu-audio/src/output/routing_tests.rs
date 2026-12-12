use super::*;
use Channel::*;

#[test]
fn only_default_managed_streams_linger_without_relaxing_the_pin() {
    let target = Sink {
        id: 2,
        serial: "42".into(),
        name: "selected".into(),
        positions: "FL FR".into(),
    };
    for (follow_default, linger) in [(false, None), (true, Some("true"))] {
        let mut props = pw::properties::PropertiesBox::new();
        pin_to_target(&mut props, &target, follow_default);
        assert_eq!(props.get("target.object"), Some("42"));
        assert_eq!(props.get("node.dont-reconnect"), Some("true"));
        assert_eq!(props.get("node.dont-fallback"), Some("true"));
        assert_eq!(props.get("node.linger"), linger);
    }
}

#[test]
fn backend_errors_are_not_classified_as_recoverable_route_loss() {
    use pw::stream::StreamState;

    // Even a missing-object error from another operation is fatal. The
    // expected policy error is prevented at the source, never filtered.
    for message in ["no such object", "defined target not found", "broken pipe"] {
        let error =
            checked_stream_state(Some(message.into()), false, || StreamState::Paused).unwrap_err();
        assert_eq!(error.to_string(), format!("PipeWire output: {message}"));
    }
    let error = checked_stream_state(None, false, || {
        StreamState::Error("link activation failed".into())
    })
    .unwrap_err();
    assert_eq!(error.to_string(), "PipeWire output: link activation failed");
    let error = checked_stream_state(None, true, || StreamState::Paused).unwrap_err();
    assert_eq!(
        error.to_string(),
        "PipeWire changed the requested sample format, rate or speaker positions"
    );
}

#[test]
fn default_route_loss_waits_for_a_registered_replacement_without_resetting() {
    let target = Sink {
        id: 2,
        serial: "2".into(),
        name: "old".into(),
        positions: "FL FR".into(),
    };
    let replacement = Sink {
        id: 3,
        serial: "3".into(),
        name: "new".into(),
        positions: target.positions.clone(),
    };
    let now = Instant::now();
    for (opening_deadline, first_loss) in [
        (None, RouteLoss::Links),
        (Some(now + TIMEOUT), RouteLoss::TargetGone),
    ] {
        let mut graph = Inventory::default();
        graph.sinks.insert(target.id, target.clone());
        graph.default = Some(target.name.clone());
        graph.route_validation = Some(RouteValidation {
            source: 1,
            target: target.clone(),
            speakers: vec!["FL", "FR"],
            auto_mix: true,
            confirmed_once: false,
        });
        let mut wait = None;
        let decide = |wait: &mut Option<ReplacementWait>, graph: &Inventory, at| {
            ReplacementWait::on_route(
                wait,
                graph.route_loss(&target, false),
                true,
                graph.has_replacement_default(&target),
                opening_deadline,
                || at,
            )
        };
        assert_eq!(decide(&mut wait, &graph, now), Ok(RouteAction::Keep));
        let link = Route {
            output_node: 1,
            output_port: 10,
            input_node: target.id,
            input_port: 20,
        };
        graph.links.insert(4, link);
        graph.changed();
        assert!(graph.route_confirmed.get());
        let link = graph.links.remove(&4).unwrap();
        if first_loss == RouteLoss::TargetGone {
            graph.sinks.remove(&target.id);
        }
        graph.changed();
        assert!(!graph.route_confirmed.get());
        assert_eq!(graph.route_loss(&target, false), Some(first_loss));
        assert_eq!(
            decide(&mut wait, &graph, now),
            Ok(RouteAction::AwaitDefault)
        );
        graph.retire_route();

        let expiry = now + DEFAULT_REPLACEMENT_GRACE;
        let before_expiry = expiry - Duration::from_millis(1);
        graph.links.insert(4, link);
        graph.changed();
        assert!(!graph.route_confirmed.get());
        graph.sinks.remove(&target.id);
        assert_eq!(
            graph.route_loss(&target, false),
            Some(RouteLoss::TargetGone)
        );
        graph.default = Some(replacement.name.clone());
        assert_eq!(
            decide(&mut wait, &graph, before_expiry),
            Ok(RouteAction::AwaitDefault)
        );

        graph.sinks.insert(replacement.id, replacement.clone());
        // A registered replacement cannot be used until the default says so.
        graph.default = Some(target.name.clone());
        assert_eq!(
            decide(&mut wait, &graph, before_expiry),
            Ok(RouteAction::AwaitDefault)
        );
        graph.default = Some(replacement.name.clone());
        assert_eq!(
            decide(&mut wait, &graph, before_expiry),
            Ok(RouteAction::Retire)
        );
        assert_eq!(decide(&mut wait, &graph, expiry), Err(first_loss));
    }
}

#[test]
fn replacement_grace_excludes_pinned_and_layout_failures_and_caps_opening_wait() {
    let now = Instant::now();
    let mut wait = None;
    let decide = |wait: &mut Option<ReplacementWait>, loss, default_managed, replacement| {
        ReplacementWait::on_route(wait, Some(loss), default_managed, replacement, None, || now)
    };
    for loss in [
        RouteLoss::TargetGone,
        RouteLoss::Links,
        RouteLoss::Disconnected,
    ] {
        assert_eq!(decide(&mut wait, loss, false, true), Err(loss));
    }
    assert_eq!(
        decide(&mut wait, RouteLoss::TargetChanged, true, true),
        Err(RouteLoss::TargetChanged)
    );
    assert!(wait.is_none());

    let opening_deadline = now + Duration::from_millis(10);
    assert_eq!(
        ReplacementWait::on_route(
            &mut wait,
            Some(RouteLoss::Disconnected),
            true,
            false,
            Some(opening_deadline),
            || now,
        ),
        Ok(RouteAction::AwaitDefault)
    );
    assert_eq!(wait.as_ref().unwrap().deadline, opening_deadline);
    assert_eq!(
        ReplacementWait::on_route(&mut wait, None, true, true, Some(opening_deadline), || {
            opening_deadline
        }),
        Err(RouteLoss::Disconnected)
    );
}

#[test]
fn native_stream_drop_wakes_and_joins_its_owner_loop() {
    if rivu_utils::test_support::run_in_subprocess(std::time::Duration::from_secs(10)) {
        return;
    }
    let control = Arc::new(NativeControl::default());
    let (wake, receiver) = pw::channel::channel();
    let (ready, started) = crossbeam_channel::bounded(1);
    let (finished, received) = crossbeam_channel::bounded(1);
    let thread = std::thread::spawn(move || {
        pw::init();
        let mainloop = pw::main_loop::MainLoopRc::new(None).unwrap();
        let woken = Rc::new(Cell::new(false));
        let notified = woken.clone();
        let _receiver = receiver.attach(mainloop.loop_(), move |_| notified.set(true));
        ready.send(()).unwrap();
        // Other loop sources may dispatch first. Bound the whole wait,
        // rather than assuming that one iteration receives our message.
        let deadline = Instant::now() + TIMEOUT;
        while !woken.get() && Instant::now() < deadline {
            mainloop.loop_().iterate(pw::loop_::Timeout::Finite(
                deadline.saturating_duration_since(Instant::now()),
            ));
        }
        finished.send(woken.get()).unwrap();
    });
    started.recv_timeout(TIMEOUT).unwrap();
    drop(NativeStream {
        control: control.clone(),
        thread: Some(thread),
        wake,
    });
    assert!(control.stop.load(Ordering::Acquire));
    assert_eq!(received.try_recv(), Ok(true));
}

#[test]
fn metadata_pause_and_drop_share_one_coalesced_owner_wake() {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).unwrap();
    let control = Arc::new(NativeControl::default());
    let (wake, receiver) = pw::channel::channel();
    let layout = [FrontLeft, FrontRight];
    let (mut output, _callback, _analyzer) =
        super::pcm_tests::test_output_layout(1000, false, &layout, &layout, 128);
    output.stream = Some(NativeStream {
        control: control.clone(),
        wake,
        thread: None,
    });
    let first = Arc::new(PlaybackMetadata::default());
    let replaced = Arc::downgrade(&first);
    output.set_metadata(first).unwrap();
    for index in 0..64 {
        output.pause(index % 2 == 0);
        output
            .set_metadata(Arc::new(PlaybackMetadata {
                title: index.to_string(),
                ..PlaybackMetadata::default()
            }))
            .unwrap();
    }
    assert!(replaced.upgrade().is_none());
    let latest = control.metadata.lock().take().unwrap();
    assert_eq!(latest.title, "63");
    drop(output);
    assert!(control.stop.load(Ordering::Acquire));

    let count = Rc::new(Cell::new(0));
    let received = count.clone();
    let received_control = control.clone();
    let _receiver = receiver.attach(mainloop.loop_(), move |_| {
        received_control
            .wake_pending
            .store(false, Ordering::Release);
        received.set(received.get() + 1);
    });
    let deadline = Instant::now() + TIMEOUT;
    while count.get() == 0 && Instant::now() < deadline {
        mainloop.loop_().iterate(pw::loop_::Timeout::Finite(
            deadline.saturating_duration_since(Instant::now()),
        ));
    }
    assert_eq!(count.get(), 1);
    assert!(!control.wake_pending.load(Ordering::Acquire));
}

#[test]
fn rejected_multiplane_buffer_cannot_replay_stale_chunks() {
    let mut chunks = [spa::sys::spa_chunk {
        offset: 8,
        size: 16,
        stride: 4,
        flags: spa::sys::SPA_CHUNK_FLAG_EMPTY as i32,
    }; 2];
    let mut datas: [spa::sys::spa_data; 2] = unsafe { std::mem::zeroed() };
    for (data, chunk) in datas.iter_mut().zip(&mut chunks) {
        data.chunk = chunk;
    }
    let mut spa_buffer: spa::sys::spa_buffer = unsafe { std::mem::zeroed() };
    spa_buffer.n_datas = 2;
    spa_buffer.datas = datas.as_mut_ptr();
    let mut buffer: pw::sys::pw_buffer = unsafe { std::mem::zeroed() };
    buffer.buffer = &mut spa_buffer;
    buffer.size = 4;

    assert!(unsafe { buffer_data(&mut buffer) }.is_none());
    assert_eq!(buffer.size, 0);
    assert!(chunks.iter().all(|chunk| chunk.size == 0));

    // A valid reused buffer must not retain EMPTY/CORRUPTED flags either.
    spa_buffer.n_datas = 1;
    buffer.buffer = &mut spa_buffer;
    chunks[0].flags = (spa::sys::SPA_CHUNK_FLAG_EMPTY | spa::sys::SPA_CHUNK_FLAG_CORRUPTED) as i32;
    assert!(unsafe { buffer_data(&mut buffer) }.is_some());
    assert_eq!(chunks[0].flags, 0);
}

#[test]
fn explicit_sink_positions_preserve_rear_center_and_reject_unknowns() {
    assert_eq!(
        parse_positions("[ FL FR FC LFE RC SL SR ]").unwrap(),
        [
            FrontLeft,
            FrontRight,
            FrontCenter,
            Lfe,
            RearCenter,
            SideLeft,
            SideRight
        ]
    );
    assert_eq!(
        parse_positions("[\"FL\",\"FR\",\"RL\",\"RR\",\"FC\",\"LFE\"]").unwrap(),
        [FrontLeft, FrontRight, RearLeft, RearRight, FrontCenter, Lfe]
    );
    assert_eq!(parse_positions("[ MONO ]").unwrap(), [FrontCenter]);
    for invalid in ["[ FL FR UNKNOWN ]", "[ FL FR AUX0 ]"] {
        assert!(parse_positions(invalid).is_err(), "{invalid}");
    }
    for invalid in ["", "[]", "[ FL FR FL ]"] {
        let speakers = parse_positions(invalid).unwrap();
        assert!(channels::mapping(&[FrontLeft, FrontRight], &speakers).is_err());
    }
    for channel in Channel::ALL {
        assert_eq!(parse_positions(channel.short_name()).unwrap(), [channel]);
    }
}

fn port(channel: &str) -> Port {
    Port {
        channel: Some(channel.into()),
        input: None,
    }
}

#[test]
fn strict_fallback_uses_ordered_playback_ports_of_selected_sink() {
    let mut graph = Inventory::default();
    graph.ports.insert(
        80,
        Port {
            input: Some((2, Some(0))),
            ..port("FL")
        },
    );
    graph.ports.insert(
        70,
        Port {
            input: Some((2, Some(1))),
            ..port("FR")
        },
    );
    graph.ports.insert(90, port("FL"));
    graph.ports.insert(
        91,
        Port {
            input: Some((3, Some(0))),
            ..port("MONO")
        },
    );
    let mut sink = Sink {
        id: 2,
        serial: "2".into(),
        name: "selected".into(),
        positions: String::new(),
    };
    let surround = [Channel::FrontLeft, Channel::FrontRight, Channel::Lfe];
    for positions in ["", "  ", "[]", "[ ]"] {
        sink.positions = positions.into();
        let (speakers, mono) = graph.sink_layout(&sink).unwrap();
        assert_eq!(speakers, [Channel::FrontLeft, Channel::FrontRight]);
        assert!(!mono);
        assert!(channels::mapping(&surround, &speakers).is_err());
    }
    graph.ports.get_mut(&70).unwrap().channel = Some("FL".into());
    let (speakers, _) = graph.input_layout(2).unwrap();
    assert!(channels::mapping(&[Channel::FrontLeft, Channel::FrontRight], &speakers).is_err());
    graph.ports.get_mut(&70).unwrap().channel = None;
    assert!(graph.input_layout(2).is_err());
}

#[test]
fn actual_links_must_include_lfe_and_rear_center_without_cross_routing() {
    let speakers = ["FL", "FR", "FC", "LFE", "RC", "SL", "SR"];
    let mut graph = Inventory::default();
    for (index, speaker) in speakers.iter().enumerate() {
        let index = index as u32;
        graph.ports.insert(100 + index, port(speaker));
        graph.ports.insert(200 + index, port(speaker));
        graph.links.insert(
            index,
            Route {
                output_node: 1,
                output_port: 100 + index,
                input_node: 2,
                input_port: 200 + index,
            },
        );
    }
    assert!(route_matches(&graph, 1, 2, &speakers, false));
    let sink = Sink {
        id: 2,
        serial: "2".into(),
        name: "selected".into(),
        positions: String::new(),
    };
    graph.sinks.insert(sink.id, sink.clone());
    graph.route_validation = Some(RouteValidation {
        source: 1,
        target: sink.clone(),
        speakers: speakers.to_vec(),
        auto_mix: false,
        confirmed_once: false,
    });
    graph.validate_route();
    assert!(graph.route_confirmed.get());
    graph.sinks.get_mut(&2).unwrap().positions = format!("[ {} ]", speakers.join(", "));
    graph.changed();
    assert!(graph.route_confirmed.get());
    assert!(graph.route_loss(&sink, false).is_none());
    graph.sinks.get_mut(&2).unwrap().positions = "[ FL FR ]".into();
    graph.changed();
    assert!(!graph.route_confirmed.get());
    assert_eq!(
        graph.route_loss(&sink, false),
        Some(RouteLoss::TargetChanged)
    );
    graph.route_validation.as_mut().unwrap().auto_mix = true;
    graph.changed();
    assert!(graph.route_confirmed.get());
    assert!(graph.route_loss(&sink, false).is_none());
    graph.route_validation.as_mut().unwrap().auto_mix = false;
    graph.sinks.get_mut(&2).unwrap().positions.clear();
    graph.ports.get_mut(&203).unwrap().channel = Some("FL".into());
    graph.changed();
    assert!(!graph.route_confirmed.get());
    assert!(!route_matches(&graph, 1, 2, &speakers, false));
    graph.ports.get_mut(&203).unwrap().channel = Some("LFE".into());
    graph.changed();
    assert!(graph.route_confirmed.get());
    graph.links.get_mut(&4).unwrap().input_node = 3;
    assert!(!route_matches(&graph, 1, 2, &speakers, false));
    graph.links.get_mut(&4).unwrap().input_node = 2;
    graph.links.remove(&4);
    assert!(!route_matches(&graph, 1, 2, &speakers, false));
    graph.sinks.remove(&2);
    graph.changed();
    assert_eq!(graph.route_loss(&sink, false), Some(RouteLoss::TargetGone));
}

#[test]
fn auto_mix_accepts_remixed_speaker_labels_and_port_counts_only_for_selected_sink() {
    let mut graph = Inventory::default();
    // A mono stream may expose stereo ports after PipeWire remixing.
    for (index, speaker) in ["FL", "FR"].iter().enumerate() {
        let index = index as u32;
        graph.ports.insert(100 + index, port(speaker));
        graph.ports.insert(200 + index, port(speaker));
        graph.links.insert(
            index,
            Route {
                output_node: 1,
                output_port: 100 + index,
                input_node: 2,
                input_port: 200 + index,
            },
        );
    }
    assert!(route_matches(&graph, 1, 2, &["FC"], true));
    assert!(!route_matches(&graph, 1, 2, &["FC"], false));
    assert!(route_matches(&graph, 1, 2, &["FL", "FR"], false));

    // Remixing can also connect different speaker labels without changing
    // the target identity. Strict routing must still reject that graph.
    graph.ports.get_mut(&200).unwrap().channel = Some("MONO".into());
    assert!(route_matches(&graph, 1, 2, &["FL", "FR"], true));
    assert!(!route_matches(&graph, 1, 2, &["FL", "FR"], false));
}

#[test]
fn auto_mix_rejects_wrong_multiple_and_lost_targets() {
    let mut graph = Inventory::default();
    graph.links.insert(
        0,
        Route {
            output_node: 1,
            output_port: 100,
            input_node: 3,
            input_port: 200,
        },
    );
    assert!(!route_matches(&graph, 1, 2, &["FC"], true));
    graph.links.get_mut(&0).unwrap().input_node = 2;
    assert!(route_matches(&graph, 1, 2, &["FC"], true));
    let sink = Sink {
        id: 2,
        serial: "2".into(),
        name: "selected".into(),
        positions: "FL FR".into(),
    };
    graph.sinks.insert(sink.id, sink.clone());
    graph.route_validation = Some(RouteValidation {
        source: 1,
        target: sink,
        speakers: vec!["FC"],
        auto_mix: true,
        confirmed_once: false,
    });
    graph.validate_route();
    assert!(graph.route_confirmed.get());

    // An unrelated stream may use a different sink; our stream may not
    // gain even one additional outgoing link to that sink.
    graph.links.insert(
        1,
        Route {
            output_node: 4,
            output_port: 101,
            input_node: 3,
            input_port: 201,
        },
    );
    graph.changed();
    assert!(graph.route_confirmed.get());
    assert!(route_matches(&graph, 1, 2, &["FC"], true));
    graph.links.get_mut(&1).unwrap().output_node = 1;
    graph.changed();
    assert!(!graph.route_confirmed.get());
    assert!(!route_matches(&graph, 1, 2, &["FC"], true));

    graph.links.get_mut(&1).unwrap().output_node = 4;
    graph.changed();
    assert!(graph.route_confirmed.get());
    let sink = graph.sinks.remove(&2).unwrap();
    graph.changed();
    assert!(!graph.route_confirmed.get());
    graph.sinks.insert(2, sink);
    graph.changed();
    assert!(graph.route_confirmed.get());
    graph.links.remove(&0);
    graph.changed();
    assert!(!graph.route_confirmed.get());
    assert!(!route_matches(&graph, 1, 2, &["FC"], true));
    graph.links.clear();
    assert!(!route_matches(&graph, 1, 2, &["FC"], true));
}

#[test]
fn native_clock_uses_graph_ticks_and_stream_frames_not_channel_samples() {
    let mut time = unsafe { std::mem::zeroed::<pw::sys::pw_time>() };
    time.now = 2_000_000_000;
    time.rate.num = 1;
    time.rate.denom = 48_000;
    time.delay = 480;
    time.queued = 8;
    time.buffered = 16;
    let timestamp = output_timestamp(&time, 48_000, 2_000_000_000).unwrap();
    assert_eq!(
        timestamp.playback.duration_since(timestamp.callback),
        Duration::from_micros(10_500)
    );
    let later = output_timestamp(&time, 48_000, 2_004_000_000).unwrap();
    assert_eq!(later.playback, timestamp.playback);
    assert_eq!(
        later.callback.duration_since(timestamp.callback),
        Duration::from_millis(4)
    );
    assert_eq!(
        later.playback.duration_since(later.callback),
        Duration::from_micros(6_500)
    );
    let stale = output_timestamp(&time, 48_000, 2_020_000_000).unwrap();
    assert_eq!(
        stale.playback.duration_since(stale.callback),
        Duration::from_micros(500)
    );
    assert!(output_timestamp(&time, 48_000, 1_999_999_999).is_none());
    assert!(output_timestamp(&time, 48_000, u64::MAX).is_none());
    time.delay = -480;
    let timestamp = output_timestamp(&time, 48_000, 2_000_000_000).unwrap();
    assert_eq!(
        timestamp.playback.duration_since(timestamp.callback),
        Duration::from_micros(500)
    );
    time.rate.denom = 0;
    assert!(output_timestamp(&time, 48_000, 2_000_000_000).is_none());
    time.rate.denom = 48_000;
    time.now = -1;
    assert!(output_timestamp(&time, 48_000, 2_000_000_000).is_none());
}
