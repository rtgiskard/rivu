use super::*;
use rivu_protocol::response::TaskLookup;

fn drive_to_saving(core: &mut Core) {
    while !core.active_external_admission.as_ref().unwrap().is_saving() {
        let event = next_admission_event(core);
        core.external_admission_event(event);
    }
}

fn take_admission_event(
    core: &mut Core,
    wanted: impl Fn(&crate::core::admission::Event) -> bool,
) -> crate::core::admission::Event {
    loop {
        let event = next_admission_event(core);
        if wanted(&event) {
            return event;
        }
        core.external_admission_event(event);
    }
}

fn next_admission_event(core: &mut Core) -> crate::core::admission::Event {
    futures::executor::block_on(async {
        rivu_protocol::transport::timeout(
            Duration::from_secs(5),
            core.active_external_admission
                .as_mut()
                .unwrap()
                .next_event(),
        )
        .await
        .unwrap()
    })
}

fn finish_admission(core: &mut Core) {
    while core.active_external_admission.is_some() {
        let event = next_admission_event(core);
        core.external_admission_event(event);
    }
}

#[test]
fn external_admission_appends_valid_subset_without_roots_autoplay_or_playlist_changes() {
    let (directory, mut core) = fixture();
    let first = directory.path().join("external-first.wav");
    let second = directory.path().join("external-second.wav");
    write_pcm_frames(&first, 1);
    write_pcm_frames(&second, 1);
    edit_preferences(&mut core, |config| {
        config.library_roots.clear();
        config.scan_min_duration_seconds = 60;
        config.scan_max_depth = 1;
    });
    let config = Arc::clone(core.preferences.settings());
    let before_queue = core.store.queue_ids().unwrap();
    let before_playback = core.state.playback.clone();
    let before_playlists = core.state.library.playlist_total;
    let before_playlist_revision = core.state.library.playlist_revision;
    let before_total = core.state.library.track_total;
    let directory_input = directory.path().join("directory.wav");
    std::fs::create_dir(&directory_input).unwrap();
    let nested = directory_input.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let child = nested.join("child.wav");
    write_pcm_frames(&child, 1);
    let too_deep = nested.join("too-deep");
    std::fs::create_dir(&too_deep).unwrap();
    let deep_child = too_deep.join("deep.wav");
    write_pcm_frames(&deep_child, 1);
    core.command(Command::QueueExternalPaths {
        paths: vec![
            second.clone(),
            directory_input,
            first.clone(),
            second.clone(),
            directory.path().join("missing.wav"),
        ],
        index: None,
        expected_revision: None,
    })
    .unwrap();
    let id = core.active_external_admission.as_ref().unwrap().status.id;
    assert!(core.state.system.scanning);
    assert_eq!(core.state.system.scan_task_id, Some(id));
    core.publish();
    let snapshot = &core.shared.read().clone();
    assert!(snapshot.scan_visible(MediaTaskOwner::Queue));
    assert!(!snapshot.scan_visible(MediaTaskOwner::Library));
    assert_eq!(core.store.queue_ids().unwrap(), before_queue);
    let TaskLookup::Found(TaskOutcome::Scan(status)) = core.lookup_task(TaskTarget::Scan { id })
    else {
        panic!("expected media task")
    };
    assert_eq!(status.id, id);
    assert_eq!(status.progress.phase, ScanPhase::Discovering);
    finish_admission(&mut core);
    core.publish();
    let snapshot = &core.shared.read().clone();
    assert!(snapshot.scan_visible(MediaTaskOwner::Queue));
    assert!(!snapshot.scan_visible(MediaTaskOwner::Library));
    assert!(snapshot.system.last_error.is_some());
    let added = core
        .store
        .queue_page(None, before_queue.len(), 10)
        .unwrap()
        .rows;
    assert_eq!(added.len(), 5);
    let paths: Vec<_> = added
        .iter()
        .map(|row| core.store.track(row.track.id).unwrap().unwrap().path)
        .collect();
    assert_eq!(
        paths,
        vec![second.clone(), child, deep_child, first.clone(), second]
    );
    assert_eq!(added[0].track.id, added[4].track.id);
    assert_ne!(added[0].id, added[4].id);
    assert_eq!(
        &core.store.queue_ids().unwrap()[..before_queue.len()],
        &before_queue
    );
    assert_eq!(core.state.playback, before_playback);
    assert_eq!(core.state.library.playlist_total, before_playlists);
    assert_eq!(
        core.state.library.playlist_revision,
        before_playlist_revision
    );
    assert_eq!(core.state.library.track_total, before_total + 4);
    assert!(Arc::ptr_eq(core.preferences.settings(), &config));
    let TaskLookup::Found(TaskOutcome::Scan(status)) = core.lookup_task(TaskTarget::Scan { id })
    else {
        panic!("expected retained media task")
    };
    assert!(status.library_committed);
    assert_eq!(status.progress.errors, 1);
    assert!(!core.state.system.scanning);
    assert_eq!(core.state.system.scan_task_id, Some(id));
    let revisions = core.state.revisions;
    core.publish();
    assert_eq!(core.state.revisions, revisions);
    core.command(Command::DismissScanResult).unwrap();
    core.publish();
    let snapshot = &core.shared.read().clone();
    assert!(!snapshot.scan_visible(MediaTaskOwner::Queue));
    assert!(snapshot.system.scan_task_id.is_none());

    // Recovery completes after dismissal while the task is still queryable.
    core.projections.track_total = true;
    core.projections.in_flight = true;
    let demand = core.projection_demand();
    let prepared = projections::PreparedProjections::read(&core.store, demand);
    core.scan_event(ScanEvent::Projections { demand, prepared });
    let snapshot = core.shared.read();
    assert!(!core.projections.track_total);
    assert!(snapshot.system.scan_owner.is_none());
    assert!(snapshot.system.scan_task_id.is_none());
    assert!(snapshot.system.scan_progress.is_none());
    assert!(snapshot.system.scan_message.is_empty());
    assert!(matches!(
        core.lookup_task(TaskTarget::Scan { id }),
        TaskLookup::Found(TaskOutcome::Scan(status)) if status.library_committed
    ));
}

#[test]
fn external_insertions_invalidate_queue_intents_even_for_unchanged_registered_sources() {
    for index in [None, Some(0)] {
        let (directory, mut core) = fixture();
        let path = directory.path().join("external.wav");
        write_pcm_frames(&path, 1);
        for _ in 0..2 {
            let before = core.state.query_revisions();
            core.start_external_admission(
                vec![path.clone()],
                index,
                index.map(|_| before.queue_structure),
            )
            .unwrap();
            finish_admission(&mut core);
            assert_ne!(core.state.queue.revision, before.queue);
            assert_ne!(core.state.queue.structure_revision, before.queue_structure);
            let stale = Query::QueueBatch {
                query: None,
                after: None,
                limit: 2,
                expected: Some(before),
            };
            assert!(matches!(
                core.view(&stale),
                Err(QueryError::RevisionChanged)
            ));
            assert!(
                core.start_external_admission(
                    vec![path.clone()],
                    Some(0),
                    Some(before.queue_structure)
                )
                .is_err()
            );
        }
    }
}

#[test]
fn revision_changed_during_probe_rejects_entire_batch_without_registration_or_append() {
    let (directory, mut core) = fixture();
    let path = directory.path().join("external.wav");
    write_pcm_frames(&path, 1);
    let before_total = core.state.library.track_total;
    let revision = core.state.queue.structure_revision;
    core.start_external_admission(vec![path.clone()], Some(1), Some(revision))
        .unwrap();
    let id = core.active_external_admission.as_ref().unwrap().status.id;
    core.command(Command::Enqueue { track_ids: vec![1] })
        .unwrap();
    let queue = core.store.queue_ids().unwrap();
    finish_admission(&mut core);
    assert_eq!(core.store.queue_ids().unwrap(), queue);
    assert_eq!(core.state.library.track_total, before_total);
    assert_eq!(core.store.track_count().unwrap(), before_total);
    assert!(
        core.store
            .track_id_for_identity(crate::store::TrackIdentity::File(&path))
            .unwrap()
            .is_none()
    );
    let TaskLookup::Found(TaskOutcome::Scan(status)) = core.lookup_task(TaskTarget::Scan { id })
    else {
        panic!("expected task")
    };
    assert!(!status.library_committed);
    assert_eq!(status.progress.phase, ScanPhase::Failed);
}

#[test]
fn play_count_during_probe_keeps_positional_admission_valid() {
    let (directory, mut core) = fixture();
    let path = directory.path().join("external.wav");
    write_pcm_frames(&path, 1);
    let revision = core.state.queue.structure_revision;
    core.start_external_admission(vec![path.clone()], Some(1), Some(revision))
        .unwrap();
    let content = core.state.queue.revision;
    // A displayed queued-row value changes while files are still being prepared.
    core.command(Command::SetPlayCount {
        track_id: 1,
        play_count: 4,
    })
    .unwrap();
    assert_ne!(core.state.queue.revision, content);
    assert_eq!(core.state.queue.structure_revision, revision);
    let before = core.store.queue_ids().unwrap();
    finish_admission(&mut core);
    let status = core.scan_results.back().unwrap();
    assert!(status.library_committed);
    assert_eq!(status.progress.phase, ScanPhase::Completed);
    let after = core.store.queue_ids().unwrap();
    assert_eq!(after.len(), before.len() + 1);
    assert_eq!((after[0], &after[2..]), (before[0], &before[1..]));
    assert_ne!(core.state.queue.structure_revision, revision);
}

#[test]
fn cancel_scan_is_intent_until_preparation_joins_and_leaves_no_residue() {
    let (directory, mut core) = fixture();
    let path = directory.path().join("external.wav");
    write_pcm_frames(&path, 1);
    let queue = core.store.queue_ids().unwrap();
    let total = core.state.library.track_total;
    core.start_external_admission(vec![path.clone()], None, None)
        .unwrap();
    let id = core.active_external_admission.as_ref().unwrap().status.id;
    let held_lookup = loop {
        let event = next_admission_event(&mut core);
        if matches!(event, crate::core::admission::Event::KnownSources { .. }) {
            break event;
        }
        core.external_admission_event(event);
    };
    core.command(Command::CancelScan { id }).unwrap();
    assert!(core.active_external_admission.is_some());
    assert!(core.state.system.scanning);
    assert_eq!(core.state.system.scan_task_id, Some(id));
    finish_admission(&mut core);
    drop(held_lookup);
    assert_eq!(core.store.queue_ids().unwrap(), queue);
    assert_eq!(core.store.track_count().unwrap(), total);
    assert!(
        core.store
            .track_id_for_identity(crate::store::TrackIdentity::File(&path))
            .unwrap()
            .is_none()
    );
    let TaskLookup::Found(TaskOutcome::Scan(status)) = core.lookup_task(TaskTarget::Scan { id })
    else {
        panic!("expected task")
    };
    assert_eq!(status.progress.phase, ScanPhase::Cancelled);
    assert!(!status.library_committed);
    assert!(!core.state.system.scanning);
}

#[test]
fn admission_owns_media_slot_and_requires_versioned_positions() {
    let (directory, mut core) = fixture();
    let path = directory.path().join("external.wav");
    write_pcm_frames(&path, 1);
    assert!(
        core.start_external_admission(Vec::new(), None, None)
            .is_err()
    );
    assert!(
        core.start_external_admission(vec![path.clone()], Some(0), None)
            .is_err()
    );
    core.start_external_admission(vec![path.clone()], None, None)
        .unwrap();
    assert!(
        core.start_external_admission(vec![path.clone()], None, None)
            .is_err()
    );
    assert!(
        core.command(Command::Scan {
            paths: vec![path.clone()],
            force: false
        })
        .is_err()
    );
    assert!(
        core.command(Command::CheckOtherTracks { force: false })
            .is_err()
    );
    assert!(core.command(Command::OptimizeDatabase).is_err());
    core.shutdown_external_admission();
    assert!(
        core.store
            .track_id_for_identity(crate::store::TrackIdentity::File(&path))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        core.scan_results.back().unwrap().progress.phase,
        ScanPhase::Cancelled
    );
}

#[test]
fn immediate_ack_exposes_task_id_before_background_saving_finishes() {
    let (directory, core) = fixture();
    let path = directory.path().join("external.wav");
    write_pcm_frames(&path, 1);
    let lock = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (handle, control, worker, _) = navigation_runtime(core);
    let ack = futures::executor::block_on(handle.request_ack(Command::QueueExternalPaths {
        paths: vec![path.clone()],
        index: None,
        expected_revision: None,
    }));
    assert_eq!(ack.status(), AckStatus::Succeeded);
    let id = (match ack.output() {
        Some(CommandOutput::Scan(value)) => Some(*value),
        _ => None,
    })
    .expect("admitted external files expose a media task identity");
    let TaskLookup::Found(TaskOutcome::Scan(status)) =
        futures::executor::block_on(handle.lookup_task(TaskTarget::Scan { id })).unwrap()
    else {
        panic!("expected active task")
    };
    assert_eq!(status.id, id);
    assert!(!status.library_committed);
    lock.execute_batch("ROLLBACK").unwrap();
    control.request_shutdown().unwrap();
    let core = worker.join().unwrap();
    // Shutdown may cancel preparation or join Saving, but the same retained task
    // must truthfully distinguish those outcomes; the admission CommandReceipt is not a commit.
    let TaskLookup::Found(TaskOutcome::Scan(status)) = core.lookup_task(TaskTarget::Scan { id })
    else {
        panic!("expected retained task")
    };
    assert_eq!(
        core.store
            .track_id_for_identity(crate::store::TrackIdentity::File(&path))
            .unwrap()
            .is_some(),
        status.library_committed
    );
}

#[test]
fn saving_rejects_cancel_and_shutdown_joins_then_applies_committed_queue_facts() {
    let (directory, mut core) = fixture();
    let path = directory.path().join("external.wav");
    write_pcm_frames(&path, 1);
    let total = core.state.library.track_total;
    let queue_total = core.state.queue.total;
    let lock = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    core.start_external_admission(vec![path.clone(), path.clone()], None, None)
        .unwrap();
    let id = core.active_external_admission.as_ref().unwrap().status.id;
    drive_to_saving(&mut core);
    assert!(core.database_maintenance_active());
    assert!(core.command(Command::CancelScan { id }).is_err());
    core.command(Command::Volume { value: 0.42 }).unwrap();
    assert_eq!(core.preferences.live().volume, 0.42);
    assert!(
        core.store
            .track_id_for_identity(crate::store::TrackIdentity::File(&path))
            .unwrap()
            .is_none()
    );
    lock.execute_batch("ROLLBACK").unwrap();
    core.shutdown_external_admission();
    assert!(core.active_external_admission.is_none());
    assert!(!core.database_maintenance_active());
    assert_eq!(core.state.library.track_total, total + 1);
    assert_eq!(core.state.queue.total, queue_total + 2);
    assert_eq!(
        core.store.queue_ids().unwrap().len(),
        core.state.queue.total
    );
    let TaskLookup::Found(TaskOutcome::Scan(status)) = core.lookup_task(TaskTarget::Scan { id })
    else {
        panic!("expected retained task")
    };
    assert!(status.library_committed);
    assert_eq!(status.progress.phase, ScanPhase::Completed);
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
}

#[test]
fn dispatched_mpris_seek_stays_local_during_external_saving() {
    let (directory, mut core) = fixture();
    let _audio = recording_audio(&mut core);
    playing(&mut core, 1);
    core.command(Command::Pause).unwrap();
    let path = directory.path().join("external.wav");
    write_pcm_frames(&path, 1);
    let lock = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    core.start_external_admission(vec![path], None, None)
        .unwrap();
    drive_to_saving(&mut core);
    core.transport.selection_pending = true;
    assert!(
        operation_ack(
            &mut core,
            Operation::MprisSeek {
                queue_id: 1,
                offset: 1_000_000,
            },
        )
        .is_success()
    );
    assert_eq!(core.state.playback.position, 1.0);
    assert_eq!(core.state.playback.status, PlaybackStatus::Paused);
    assert!(
        !operation_ack(
            &mut core,
            Operation::MprisSeek {
                queue_id: 1,
                offset: i64::MAX,
            },
        )
        .is_success()
    );
    assert!(core.transport.selection_pending);
    assert_eq!(core.state.queue.current_id, Some(1));
    assert_eq!(core.transport.pending_navigation, None);
    lock.execute_batch("ROLLBACK").unwrap();
    core.shutdown_external_admission();
    assert!(core.scan_results.back().unwrap().library_committed);
}

#[test]
fn committed_queue_and_task_facts_survive_current_track_projection_failure() {
    let (directory, mut core) = fixture();
    let path = directory.path().join("1.wav");
    write_pcm_frames(&path, 1);
    core.store
        .set_queue_current(Some(core.store.queue_id_at(0).unwrap().unwrap()))
        .unwrap();
    core.refresh_queue_tracks().unwrap();
    let before = core.state.queue.total;
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection.execute_batch("CREATE TRIGGER corrupt_admission_projection AFTER UPDATE OF title ON tracks WHEN NEW.id=1 BEGIN UPDATE tracks SET channels='unreadable' WHERE id=1; END;").unwrap();
    core.start_external_admission(vec![path], None, None)
        .unwrap();
    let id = core.active_external_admission.as_ref().unwrap().status.id;
    finish_admission(&mut core);
    assert_eq!(core.state.queue.total, before + 1);
    assert_eq!(
        core.store.queue_ids().unwrap().len(),
        core.state.queue.total
    );
    let TaskLookup::Found(TaskOutcome::Scan(status)) = core.lookup_task(TaskTarget::Scan { id })
    else {
        panic!("expected task")
    };
    assert!(status.library_committed);
    assert_eq!(status.progress.phase, ScanPhase::Failed);
    assert!(core.projections.current_track);
    assert!(!core.projections.track_total);
    assert!(!core.transport.projection_stale);
    let committed = core.state.query_revisions();
    connection
        .execute_batch(
            "DROP TRIGGER corrupt_admission_projection; UPDATE tracks SET channels=1 WHERE id=1;",
        )
        .unwrap();
    core.recover_projections_on_demand();
    assert!(!core.projections.current_track);
    assert_eq!(core.state.query_revisions(), committed);
    assert_eq!(core.store.queue_ids().unwrap().len(), before + 1);
}

#[test]
fn unrelated_external_admission_does_not_refresh_broken_current_projection() {
    let (directory, mut core) = fixture();
    core.store.set_queue_current(Some(1)).unwrap();
    core.refresh_queue_tracks().unwrap();
    let current = Arc::clone(core.state.current_track.as_ref().unwrap());
    let before = core.state.queue.total;
    let path = directory.path().join("unrelated.wav");
    write_pcm_frames(&path, 1);
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection
        .execute("UPDATE tracks SET channels='unreadable' WHERE id=1", [])
        .unwrap();
    core.start_external_admission(vec![path], None, None)
        .unwrap();
    finish_admission(&mut core);
    let status = core.scan_results.back().unwrap();
    assert!(status.library_committed);
    assert_eq!(status.progress.phase, ScanPhase::Completed);
    assert!(status.error.is_none());
    assert_eq!(core.state.queue.total, before + 1);
    assert_eq!(core.state.queue.current_id, Some(1));
    assert!(Arc::ptr_eq(
        core.state.current_track.as_ref().unwrap(),
        &current
    ));
    assert!(!core.projections.current_track);
    assert!(!core.transport.projection_stale);
}

#[test]
fn queue_structure_recovery_stays_complete_when_current_recovery_fails() {
    let (directory, mut core) = fixture();
    core.store.set_queue_current(Some(1)).unwrap();
    core.refresh_queue_tracks().unwrap();
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection
        .execute("UPDATE tracks SET channels='unreadable' WHERE id=1", [])
        .unwrap();
    core.store.invalidate_caches();
    core.store.enqueue_tracks(&[2]).unwrap();
    core.transport.projection_stale = true;
    assert!(core.ensure_queue_control_ready().is_err());
    assert_eq!(
        core.state.queue.total,
        core.store.queue_ids().unwrap().len()
    );
    assert_eq!(core.state.queue.current_id, Some(1));
    assert!(!core.transport.projection_stale);
    assert!(core.projections.current_track);
    // The queue scalar is now unavailable: current recovery must not reread it.
    connection.execute_batch("CREATE TABLE saved_queue_meta AS SELECT * FROM rivu_meta; DELETE FROM rivu_meta; UPDATE tracks SET channels=1 WHERE id=1;").unwrap();
    core.ensure_queue_control_ready().unwrap();
    assert!(!core.projections.current_track);
    assert!(!core.transport.projection_stale);
    assert_eq!(core.state.queue.current_id, Some(1));
    connection
        .execute_batch(
            "INSERT INTO rivu_meta SELECT * FROM saved_queue_meta; DROP TABLE saved_queue_meta;",
        )
        .unwrap();
}

#[test]
fn external_media_waits_share_scan_identity_and_report_all_terminal_paths() {
    for expected in [
        ScanPhase::Completed,
        ScanPhase::Failed,
        ScanPhase::Cancelled,
    ] {
        for shutdown in [false, true] {
            if shutdown && expected != ScanPhase::Cancelled {
                continue;
            }
            let (directory, mut core) = fixture();
            let path = directory.path().join("external.wav");
            if expected != ScanPhase::Failed {
                write_pcm(&path);
            }
            let before_queue = core.state.queue.total;
            core.start_external_admission(vec![path], None, None)
                .unwrap();
            let id = core.active_external_admission.as_ref().unwrap().status.id;
            let (handle, requests) = task_wait::wait_handle(&core);
            let mut wait = Box::pin(handle.wait_task(TaskTarget::Scan { id }));
            assert!(wait.as_mut().now_or_never().is_none());
            core.business_event(dispatch::BusinessEvent::Request(
                requests.try_recv().unwrap(),
            ));
            assert!(wait.as_mut().now_or_never().is_none());
            if shutdown {
                core.shutdown_external_admission();
            } else {
                if expected == ScanPhase::Cancelled {
                    core.cancel_external_admission(id).unwrap();
                    assert!(wait.as_mut().now_or_never().is_none());
                }
                finish_admission(&mut core);
            }
            let TaskOutcome::Scan(status) = futures::executor::block_on(wait).unwrap() else {
                panic!("Expected media task outcome");
            };
            assert_eq!(status.id, id);
            assert_eq!(status.progress.phase, expected);
            assert_eq!(
                core.shared
                    .read()
                    .system
                    .scan_progress
                    .as_ref()
                    .unwrap()
                    .phase,
                expected
            );
            assert_eq!(
                core.state.queue.total,
                before_queue + usize::from(expected == ScanPhase::Completed)
            );
        }
    }
}

#[test]
fn stale_queue_external_paths_command_recovers_before_accepting_task() {
    let (directory, mut core) = fixture();
    let path = directory.path().join("external.wav");
    write_pcm_frames(&path, 1);
    let connection = committed_queue_scalar_refresh_failure(&mut core, directory.path());
    repair_queue_scalar(&connection);
    core.command(Command::QueueExternalPaths {
        paths: vec![path],
        index: None,
        expected_revision: None,
    })
    .unwrap();
    assert!(!core.transport.projection_stale);
    finish_admission(&mut core);
    assert_eq!(core.state.queue.total, 4);
    assert_eq!(
        core.store.queue_ids().unwrap().len(),
        core.state.queue.total
    );
}

#[test]
fn stale_queue_external_saving_rechecks_recovery_before_capturing_queue_snapshot() {
    for repaired in [false, true] {
        let (directory, mut core) = fixture();
        let path = directory.path().join("external.wav");
        write_pcm_frames(&path, 1);
        core.store.set_queue_current(Some(1)).unwrap();
        core.refresh_queue_tracks().unwrap();
        core.start_external_admission(vec![path.clone()], None, None)
            .unwrap();
        let prepared = take_admission_event(&mut core, |event| {
            matches!(event, crate::core::admission::Event::Prepared(_))
        });
        let id = core.active_external_admission.as_ref().unwrap().status.id;
        let connection = committed_queue_scalar_refresh_failure(&mut core, directory.path());
        if repaired {
            repair_queue_scalar(&connection);
        }
        core.external_admission_event(prepared);
        finish_admission(&mut core);
        let TaskLookup::Found(TaskOutcome::Scan(status)) =
            core.lookup_task(TaskTarget::Scan { id })
        else {
            panic!("expected retained admission result");
        };
        assert_eq!(status.library_committed, repaired);
        assert_eq!(
            status.progress.phase,
            if repaired {
                ScanPhase::Completed
            } else {
                ScanPhase::Failed
            }
        );
        assert_eq!(core.transport.projection_stale, !repaired);
        assert_eq!(
            core.store.track_count().unwrap(),
            if repaired { 4 } else { 3 }
        );
        assert_eq!(core.state.queue.current_id, Some(1));
        if repaired {
            assert_eq!(core.state.queue.total, 4);
            assert_eq!(
                core.store.queue_ids().unwrap().len(),
                core.state.queue.total
            );
            assert_eq!(&core.store.queue_ids().unwrap()[..3], &[1, 4, 5]);
        } else {
            assert!(
                core.store
                    .track_id_for_identity(crate::store::TrackIdentity::File(&path))
                    .unwrap()
                    .is_none()
            );
        }
    }
}

#[test]
fn saving_queue_bundle_remains_usable_when_later_scalar_reads_fail() {
    for (revision, index) in [(7, None), (u64::MAX, Some(0))] {
        let (directory, mut core) = fixture();
        core.state.queue.current_id = Some(5);
        core.save_queue().unwrap();
        core.refresh_queue_tracks().unwrap();
        core.state.queue.revision = revision;
        core.state.queue.structure_revision = revision;
        let before = core.state.queue.total;
        let path = directory.path().join("external.wav");
        write_pcm_frames(&path, 1);
        core.start_external_admission(vec![path], index, index.map(|_| revision))
            .unwrap();
        let completion = take_admission_event(&mut core, |event| {
            matches!(event, crate::core::admission::Event::SavingRetired(_))
        });
        let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE saved_queue_meta AS SELECT * FROM rivu_meta; DELETE FROM rivu_meta;",
            )
            .unwrap();
        core.external_admission_event(completion);
        let status = core.scan_results.back().unwrap();
        assert!(status.library_committed);
        assert_eq!(status.progress.phase, ScanPhase::Completed);
        assert!(status.error.is_none());
        assert!(!core.transport.projection_stale);
        assert_eq!(core.state.queue.total, before + 1);
        assert_eq!(core.state.queue.revision, revision.wrapping_add(1));
        assert_eq!(core.state.queue.current_id, Some(5));
        assert_eq!(
            core.state.queue.current_position,
            Some(before - 1 + usize::from(index.is_some()))
        );
        connection
            .execute_batch(
                "INSERT INTO rivu_meta SELECT * FROM saved_queue_meta; DROP TABLE saved_queue_meta;",
            )
            .unwrap();
        assert_queue_saved(&core);
    }
}

#[test]
fn saving_queue_bundle_preserves_newer_structure_and_already_saved_selection() {
    for changed_structure in [false, true] {
        let (directory, mut core) = fixture();
        core.state.queue.current_id = Some(1);
        core.save_queue().unwrap();
        core.refresh_queue_tracks().unwrap();
        let before = core.state.queue.total;
        let revision = core.state.queue.revision;
        let path = directory.path().join("external.wav");
        write_pcm_frames(&path, 1);
        core.start_external_admission(
            vec![path],
            Some(0),
            Some(core.state.queue.structure_revision),
        )
        .unwrap();
        let completion = take_admission_event(&mut core, |event| {
            matches!(event, crate::core::admission::Event::SavingRetired(_))
        });
        if changed_structure {
            core.store.enqueue_tracks(&[2]).unwrap();
            core.advance_queue_structure();
        }
        core.start_with_status(3, QueueHistory::Record, PlaybackStatus::Stopped)
            .unwrap();
        assert!(!core.transport.selection_pending);
        core.external_admission_event(completion);
        let status = core.scan_results.back().unwrap();
        assert!(status.library_committed);
        assert_eq!(status.progress.phase, ScanPhase::Completed);
        assert_eq!(
            core.state.queue.total,
            before + 1 + usize::from(changed_structure)
        );
        assert_eq!(
            core.state.queue.revision,
            revision.wrapping_add(1 + u64::from(changed_structure))
        );
        assert_eq!(core.state.queue.current_id, Some(3));
        assert_eq!(core.state.queue.current_position, Some(3));
        assert_eq!(core.state.current_track().unwrap().id, 2);
        assert!(!core.transport.projection_stale);
        assert_queue_saved(&core);
    }
}

#[test]
fn committed_external_queue_projection_failure_recovers_before_navigation() {
    for index in [None, Some(0)] {
        let (directory, mut core) = fixture();
        core.state.queue.current_id = Some(5);
        core.save_queue().unwrap();
        core.refresh_queue_tracks().unwrap();
        let path = directory.path().join("external.wav");
        write_pcm_frames(&path, 1);
        let connection = fail_queue_projection_after(directory.path(), "INSERT");
        let expected_revision = index.map(|_| core.state.queue.structure_revision);
        core.start_external_admission(vec![path], index, expected_revision)
            .unwrap();
        let id = core.active_external_admission.as_ref().unwrap().status.id;
        finish_admission(&mut core);
        let TaskLookup::Found(TaskOutcome::Scan(status)) =
            core.lookup_task(TaskTarget::Scan { id })
        else {
            panic!("expected retained admission result");
        };
        assert!(status.library_committed);
        assert_eq!(status.progress.phase, ScanPhase::Failed);
        let commands = recording_audio(&mut core);
        assert!(core.command(Command::Previous).is_err());
        assert!(recorded_audio(&audio_port(&mut core), &commands).is_empty());
        repair_queue_projection(&connection);
        core.command(Command::Previous).unwrap();
        assert_eq!(core.state.queue.current_id, Some(4));
        assert_eq!(core.state.queue.total, 6);
        assert_queue_saved(&core);
    }
}
