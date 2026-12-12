use super::*;
use rivu_protocol::response::QueryError;

fn environment(visible: bool) -> ReadEnvironment {
    ReadEnvironment {
        visible,
        revisions: QueryRevisions::default(),
    }
}

fn response() -> QueryResponse {
    QueryResponse {
        revisions: QueryRevisions::default(),
        result: Ok(ViewResponse::Track(None)),
    }
}

fn finish(
    owner: &mut MetadataReadCoordinator,
    session: &mut MetadataSession,
    read: MetadataRead,
    visible: bool,
) -> ReadCompletion {
    owner.finish(read, session, environment(visible), response(), || {
        "wrong response".into()
    })
}

fn request(
    owner: &mut MetadataReadCoordinator,
    session: &mut MetadataSession,
    id: i64,
    now: Instant,
) {
    session.select(id);
    owner.request(id, QueryRevisions::default(), now);
}

#[test]
fn timeout_settles_loading_but_retry_and_replacement_wait_for_retirement() {
    use super::super::session::MetadataReadState;
    for replacement in [false, true] {
        let now = Instant::now();
        let mut owner = MetadataReadCoordinator::default();
        let mut session = MetadataSession::default();
        request(&mut owner, &mut session, 1, now);
        let first = owner.prepare(&mut session, true, now, now).unwrap();
        assert!(owner.submit(first.read, &session, environment(true)));
        assert!(owner.timeout(
            first.read,
            &mut session,
            environment(true),
            QueryResponse {
                revisions: QueryRevisions::default(),
                result: Err(QueryError::Message("timed out".into())),
            }
        ));
        assert_eq!(
            session.read_state(),
            &MetadataReadState::Failed("timed out".into())
        );
        assert!(owner.prepare(&mut session, true, now, now).is_none());
        request(
            &mut owner,
            &mut session,
            if replacement { 2 } else { 1 },
            now,
        );
        assert!(owner.prepare(&mut session, true, now, now).is_none());
        assert!(matches!(
            finish(&mut owner, &mut session, first.read, true),
            ReadCompletion::Retired
        ));
        // The deliberately successful late reply did not replace timeout state.
        assert_eq!(session.selected(), Some(if replacement { 2 } else { 1 }));
        let next = owner.prepare(&mut session, true, now, now).unwrap();
        assert_eq!(next.read.track_id, if replacement { 2 } else { 1 });
        assert!(owner.submit(next.read, &session, environment(true)));
        assert!(matches!(
            finish(&mut owner, &mut session, next.read, true),
            ReadCompletion::Loaded(_)
        ));
    }
}

#[test]
fn obsolete_timeout_cannot_fail_replacement_or_release_reader() {
    let now = Instant::now();
    let mut owner = MetadataReadCoordinator::default();
    let mut session = MetadataSession::default();
    request(&mut owner, &mut session, 1, now);
    let first = owner.prepare(&mut session, true, now, now).unwrap();
    assert!(owner.submit(first.read, &session, environment(true)));
    request(&mut owner, &mut session, 2, now);
    assert!(!owner.timeout(
        first.read,
        &mut session,
        environment(true),
        QueryResponse {
            revisions: QueryRevisions::default(),
            result: Err(QueryError::Message("obsolete".into())),
        }
    ));
    assert!(owner.prepare(&mut session, true, now, now).is_none());
    assert!(matches!(
        finish(&mut owner, &mut session, first.read, true),
        ReadCompletion::Retired
    ));
    assert_eq!(
        owner
            .prepare(&mut session, true, now, now)
            .unwrap()
            .read
            .track_id,
        2
    );
}

#[test]
fn latest_demand_waits_for_worker_and_only_remaining_quiet_interval() {
    let now = Instant::now();
    let mut owner = MetadataReadCoordinator::default();
    let mut session = MetadataSession::default();
    request(&mut owner, &mut session, 1, now);
    let first = owner.prepare(&mut session, true, now, now).unwrap();
    assert!(owner.submit(first.read, &session, environment(true)));
    request(&mut owner, &mut session, 2, now + Duration::from_millis(20));
    assert!(owner.prepare(&mut session, true, now, now).is_none());
    assert!(matches!(
        finish(&mut owner, &mut session, first.read, true),
        ReadCompletion::Retired
    ));
    let next = owner
        .prepare(
            &mut session,
            true,
            now + Duration::from_millis(50),
            now + Duration::from_millis(50),
        )
        .unwrap();
    assert_eq!(next.read.track_id, 2);
    assert_eq!(
        next.delay,
        first.delay.saturating_sub(Duration::from_millis(30))
    );
    assert!(owner.submit(next.read, &session, environment(true)));
}

#[test]
fn hidden_timer_retires_and_reopening_without_snapshot_change_restores_demand() {
    let now = Instant::now();
    let mut owner = MetadataReadCoordinator::default();
    let mut session = MetadataSession::default();
    request(&mut owner, &mut session, 1, now);
    assert!(owner.prepare(&mut session, false, now, now).is_none());
    let first = owner
        .prepare(
            &mut session,
            true,
            now + Duration::from_millis(30),
            now + Duration::from_millis(30),
        )
        .unwrap();
    assert!(!owner.submit(first.read, &session, environment(false)));
    assert!(owner.prepare(&mut session, false, now, now).is_none());
    let reopened = owner
        .prepare(
            &mut session,
            true,
            now + Duration::from_millis(100),
            now + Duration::from_millis(100),
        )
        .unwrap();
    assert_eq!(reopened.delay, Duration::ZERO);
}

#[test]
fn logical_cancel_retains_physical_worker_until_hidden_completion() {
    let now = Instant::now();
    let mut owner = MetadataReadCoordinator::default();
    let mut session = MetadataSession::default();
    request(&mut owner, &mut session, 1, now);
    let first = owner.prepare(&mut session, true, now, now).unwrap();
    assert!(owner.submit(first.read, &session, environment(true)));
    owner.cancel();
    assert!(owner.prepare(&mut session, true, now, now).is_none());
    assert!(matches!(
        finish(&mut owner, &mut session, first.read, false),
        ReadCompletion::Retired
    ));
    assert!(owner.prepare(&mut session, false, now, now).is_none());
    let reopened = owner
        .prepare(
            &mut session,
            true,
            now + Duration::from_millis(100),
            now + Duration::from_millis(100),
        )
        .unwrap();
    assert_eq!(reopened.delay, Duration::ZERO);
    assert!(owner.submit(reopened.read, &session, environment(true)));
}

#[test]
fn tab_hidden_during_io_preserves_demand_without_explicit_cancel() {
    let now = Instant::now();
    let mut owner = MetadataReadCoordinator::default();
    let mut session = MetadataSession::default();
    request(&mut owner, &mut session, 1, now);
    let first = owner.prepare(&mut session, true, now, now).unwrap();
    assert!(owner.submit(first.read, &session, environment(true)));
    finish(&mut owner, &mut session, first.read, false);
    assert!(owner.prepare(&mut session, true, now, now).is_some());
}

#[test]
fn clearing_and_reselecting_same_track_rejects_old_session_and_keeps_worker() {
    let now = Instant::now();
    let mut owner = MetadataReadCoordinator::default();
    let mut session = MetadataSession::default();
    request(&mut owner, &mut session, 1, now);
    let first = owner.prepare(&mut session, true, now, now).unwrap();
    assert!(owner.submit(first.read, &session, environment(true)));
    session.clear_selection();
    owner.sync(None, QueryRevisions::default(), now);
    assert!(owner.prepare(&mut session, true, now, now).is_none());
    request(&mut owner, &mut session, 1, now);
    assert!(owner.prepare(&mut session, true, now, now).is_none());
    assert!(matches!(
        finish(&mut owner, &mut session, first.read, true),
        ReadCompletion::Retired
    ));
    let next = owner.prepare(&mut session, true, now, now).unwrap();
    assert!(owner.submit(next.read, &session, environment(true)));
    assert!(!session.accepts_load(first.read.token));
}

#[test]
fn invalidated_session_cannot_publish_even_with_current_projection() {
    let now = Instant::now();
    let mut owner = MetadataReadCoordinator::default();
    let mut session = MetadataSession::default();
    request(&mut owner, &mut session, 1, now);
    let first = owner.prepare(&mut session, true, now, now).unwrap();
    assert!(owner.submit(first.read, &session, environment(true)));
    session.clear_selection();
    session.select(1);
    assert!(matches!(
        finish(&mut owner, &mut session, first.read, true),
        ReadCompletion::Retired
    ));
    assert!(owner.prepare(&mut session, true, now, now).is_some());
}

#[test]
fn current_transport_errors_park_until_successful_explicit_retry() {
    use super::super::session::MetadataReadState;

    let now = Instant::now();
    let scoped = QueryRevisions {
        library: 7,
        track: Some(rivu_protocol::response::TrackRevision {
            track_id: 1,
            revision: 7,
        }),
        ..Default::default()
    };
    let live = || ReadEnvironment {
        visible: true,
        revisions: scoped,
    };
    for revisions in [
        scoped,
        QueryRevisions {
            library: 9,
            ..Default::default()
        },
    ] {
        let mut owner = MetadataReadCoordinator::default();
        let mut session = MetadataSession::default();
        session.select(1);
        owner.request(1, scoped, now);
        let first = owner.prepare(&mut session, true, now, now).unwrap();
        assert!(owner.submit(first.read, &session, live()));
        let completion = owner.finish(
            first.read,
            &mut session,
            live(),
            QueryResponse {
                revisions,
                result: Err(QueryError::Message("Core unavailable".into())),
            },
            || "wrong response".into(),
        );
        assert!(matches!(completion, ReadCompletion::Failed));
        assert_eq!(
            session.read_state(),
            &MetadataReadState::Failed("Core unavailable".into())
        );
        assert!(owner.prepare(&mut session, true, now, now).is_none());
        owner.request(1, scoped, now);
        let retry = owner.prepare(&mut session, true, now, now).unwrap();
        assert!(owner.submit(retry.read, &session, live()));
        assert!(matches!(
            owner.finish(
                retry.read,
                &mut session,
                live(),
                QueryResponse {
                    revisions: scoped,
                    ..response()
                },
                || "wrong response".into()
            ),
            ReadCompletion::Loaded(_)
        ));
        assert!(owner.prepare(&mut session, true, now, now).is_none());
    }
}

#[test]
fn freshness_change_queues_latest_read_without_releasing_physical_worker() {
    let now = Instant::now();
    for revisions in [
        QueryRevisions {
            library: 1,
            ..Default::default()
        },
        QueryRevisions {
            bitrate: 1,
            ..Default::default()
        },
    ] {
        let mut owner = MetadataReadCoordinator::default();
        let mut session = MetadataSession::default();
        request(&mut owner, &mut session, 1, now);
        let first = owner.prepare(&mut session, true, now, now).unwrap();
        assert!(owner.submit(first.read, &session, environment(true)));
        let changed = now + Duration::from_millis(100);
        owner.sync(Some(1), revisions, changed);
        assert!(!first.ticket.is_current());
        assert!(
            owner
                .prepare(&mut session, true, changed, changed)
                .is_none()
        );
        assert!(matches!(
            owner.finish(
                first.read,
                &mut session,
                ReadEnvironment {
                    visible: true,
                    revisions
                },
                response(),
                || "wrong response".into()
            ),
            ReadCompletion::Retired
        ));
        assert!(session.display_track_at(changed).is_none());
        let next = owner.prepare(&mut session, true, changed, changed).unwrap();
        assert_eq!(next.delay, first.delay);
        assert!(owner.submit(
            next.read,
            &session,
            ReadEnvironment {
                visible: true,
                revisions,
            },
        ));
    }
}

#[test]
fn mismatched_response_revisions_park_unchanged_demand_until_freshness_changes() {
    let now = Instant::now();
    let mut owner = MetadataReadCoordinator::default();
    let mut session = MetadataSession::default();
    request(&mut owner, &mut session, 1, now);
    let first = owner.prepare(&mut session, true, now, now).unwrap();
    assert!(owner.submit(first.read, &session, environment(true)));
    let mut changed = response();
    changed.revisions.library = 1;
    assert!(matches!(
        owner.finish(first.read, &mut session, environment(true), changed, || {
            "wrong response".into()
        },),
        ReadCompletion::Retired
    ));
    assert!(!session.accepts_load(first.read.token));
    assert!(owner.prepare(&mut session, true, now, now).is_none());
    let revisions = QueryRevisions {
        library: 1,
        ..Default::default()
    };
    owner.sync(Some(1), revisions, now);
    assert!(owner.prepare(&mut session, true, now, now).is_some());
}

#[test]
fn clearing_selection_while_reading_drops_demand_only_after_worker_finishes() {
    let now = Instant::now();
    let mut owner = MetadataReadCoordinator::default();
    let mut session = MetadataSession::default();
    request(&mut owner, &mut session, 1, now);
    let first = owner.prepare(&mut session, true, now, now).unwrap();
    assert!(owner.submit(first.read, &session, environment(true)));
    session.clear_selection();
    owner.sync(None, QueryRevisions::default(), now);
    assert!(matches!(
        finish(&mut owner, &mut session, first.read, true),
        ReadCompletion::Retired
    ));
    assert!(owner.prepare(&mut session, true, now, now).is_none());
    request(&mut owner, &mut session, 2, now);
    assert!(owner.prepare(&mut session, true, now, now).is_some());
}

#[test]
fn structured_retirement_settles_loading_and_parks_unchanged_demand() {
    use super::super::session::MetadataReadState;

    for error in [QueryError::RevisionChanged, QueryError::Cancelled] {
        let now = Instant::now();
        let mut owner = MetadataReadCoordinator::default();
        let mut session = MetadataSession::default();
        request(&mut owner, &mut session, 1, now);
        let first = owner.prepare(&mut session, true, now, now).unwrap();
        assert!(owner.submit(first.read, &session, environment(true)));
        assert!(matches!(
            owner.finish(
                first.read,
                &mut session,
                environment(true),
                QueryResponse {
                    revisions: QueryRevisions::default(),
                    result: Err(error),
                },
                || "wrong response".into(),
            ),
            ReadCompletion::Retired
        ));
        assert_eq!(session.read_state(), &MetadataReadState::Idle);
        assert!(!first.ticket.is_current());
        for _ in 0..3 {
            owner.sync(Some(1), QueryRevisions::default(), now);
            assert!(owner.prepare(&mut session, true, now, now).is_none());
        }
        // An existing explicit request can reopen unchanged demand.
        request(&mut owner, &mut session, 1, now);
        let retry = owner.prepare(&mut session, true, now, now).unwrap();
        assert!(!session.retire_load(first.read.token));
        assert!(owner.prepare(&mut session, true, now, now).is_none());
        assert!(session.accepts_load(retry.read.token));
        assert!(owner.submit(retry.read, &session, environment(true)));
    }
}

#[test]
fn unexpected_payload_fails_even_with_unusable_stamp_without_automatic_retry() {
    use super::super::session::MetadataReadState;

    let now = Instant::now();
    let mut owner = MetadataReadCoordinator::default();
    let mut session = MetadataSession::default();
    request(&mut owner, &mut session, 1, now);
    let first = owner.prepare(&mut session, true, now, now).unwrap();
    assert!(owner.submit(first.read, &session, environment(true)));
    assert!(matches!(
        owner.finish(
            first.read,
            &mut session,
            environment(true),
            QueryResponse {
                revisions: QueryRevisions {
                    library: 1,
                    ..Default::default()
                },
                result: Ok(ViewResponse::PlaylistSummary(None)),
            },
            || "wrong response".into(),
        ),
        ReadCompletion::Failed
    ));
    assert_eq!(
        session.read_state(),
        &MetadataReadState::Failed("wrong response".into())
    );
    assert!(owner.prepare(&mut session, true, now, now).is_none());
    request(&mut owner, &mut session, 1, now);
    assert!(owner.prepare(&mut session, true, now, now).is_some());
}
#[test]
fn refreshing_details_expire_while_the_original_reader_keeps_its_slot() {
    use super::super::tests::track;

    let start = Instant::now();
    let mut owner = MetadataReadCoordinator::default();
    let mut session = MetadataSession::default();
    session.select(1);
    let loaded = session.begin_load(1);
    assert!(session.accept_load(loaded, Some(track(1, "loaded"))));
    owner.request(1, QueryRevisions::default(), start);
    let first = owner.prepare(&mut session, true, start, start).unwrap();
    assert!(owner.submit(first.read, &session, environment(true)));
    let deadline = session.deadline();
    let revisions = QueryRevisions {
        bitrate: 1,
        ..Default::default()
    };
    owner.sync(Some(1), revisions, start + Duration::from_millis(150));
    assert!(
        owner
            .prepare(
                &mut session,
                true,
                start + Duration::from_millis(150),
                start + Duration::from_millis(150)
            )
            .is_none()
    );
    assert_eq!(session.deadline(), deadline);
    assert!(!session.editable());
    assert!(
        session
            .display_track_at(start + Duration::from_millis(199))
            .is_some()
    );
    assert!(session.expire(start + rivu_presentation::refresh::REFRESH_RETENTION));
    assert!(owner.worker == Some(ReadWorker::Reading(first.read)));
    assert!(
        owner
            .prepare(
                &mut session,
                true,
                start + rivu_presentation::refresh::REFRESH_RETENTION,
                start + rivu_presentation::refresh::REFRESH_RETENTION,
            )
            .is_none()
    );
    assert!(matches!(
        owner.finish(
            first.read,
            &mut session,
            ReadEnvironment {
                visible: true,
                revisions,
            },
            response(),
            || "unexpected".into()
        ),
        ReadCompletion::Retired
    ));
    assert!(
        session
            .display_track_at(start + rivu_presentation::refresh::REFRESH_RETENTION)
            .is_none()
    );
    assert!(
        owner
            .prepare(
                &mut session,
                true,
                start + rivu_presentation::refresh::REFRESH_RETENTION,
                start + rivu_presentation::refresh::REFRESH_RETENTION,
            )
            .is_some()
    );
}
