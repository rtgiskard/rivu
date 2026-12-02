use super::*;
use crate::core::dispatch::BusinessEvent;

fn output_diagnostics(generation: u64) -> rivu_protocol::model::AudioOutputState {
    use rivu_protocol::model::{
        AudioOutputState, AudioSourceFormat, AudioStreamFormat, OutputMetrics, ReplayGainStatus,
    };
    AudioOutputState {
        source_generation: generation,
        segment: 2,
        active: true,
        source: Arc::new(AudioSourceFormat {
            codec: "PCM".into(),
            sample_rate: 48000,
            bits_per_sample: Some(24),
            channels: vec!["FrontCenter".into()],
            processed: false,
        }),
        graph_processing: false,
        monitor_eq: false,
        master_gain_db: Some(0.0),
        source_loudness_lufs: None,
        replaygain: ReplayGainStatus {
            enabled: false,
            peak_policy: rivu_format::config::ReplayGainPeakPolicy::Off,
            requested_gain_db: None,
            applied_gain_db: 0.0,
            source_peak: None,
            processed_source: false,
        },
        stream: Arc::new(AudioStreamFormat {
            sample_rate: 48000,
            sample_format: "F32LE".into(),
            channels: vec!["FrontCenter".into()],
        }),
        sink: Some("test".into()),
        remix_allowed: false,
        stream_resample_quality: None,
        graph_rate: None,
        quantum_frames: None,
        device_rate: None,
        device_format: None,
        metrics: OutputMetrics::default(),
        session_underruns: 1,
        session_missing_seconds: 0.01,
    }
}

#[test]
fn output_diagnostics_reject_old_sources_segments_and_reactivation() {
    let (_directory, mut core) = fixture();
    playing(&mut core, 1);
    let mut state = output_diagnostics(core.transport.generation);
    core.transport.output_prior_underruns = 3;
    core.transport.output_prior_missing_seconds = 0.02;
    core.audio_event(AudioEvent::OutputDiagnostics(Arc::new(state.clone())))
        .unwrap();
    assert_eq!(
        core.state
            .playback
            .audio_output
            .as_ref()
            .unwrap()
            .session_underruns,
        4
    );
    assert_eq!(
        core.state
            .playback
            .audio_output
            .as_ref()
            .unwrap()
            .session_missing_seconds,
        0.03
    );
    let accepted = core.state.playback.audio_output.clone();
    state.segment = 1;
    state.session_underruns = 90;
    core.audio_event(AudioEvent::OutputDiagnostics(Arc::new(state.clone())))
        .unwrap();
    assert_eq!(core.state.playback.audio_output, accepted);
    state.segment = 3;
    state.source_generation = state.source_generation.wrapping_sub(1);
    core.audio_event(AudioEvent::OutputDiagnostics(Arc::new(state.clone())))
        .unwrap();
    assert_eq!(core.state.playback.audio_output, accepted);
    state.source_generation = core.transport.generation;
    state.active = false;
    core.audio_event(AudioEvent::OutputDiagnostics(Arc::new(state.clone())))
        .unwrap();
    let retired = core.state.playback.audio_output.clone();
    assert!(matches!(retired.as_deref(), Some(output) if output.segment == 3 && !output.active));
    state.active = true;
    core.audio_event(AudioEvent::OutputDiagnostics(Arc::new(state)))
        .unwrap();
    assert_eq!(core.state.playback.audio_output, retired);
}

#[test]
fn playback_snapshots_include_current_diagnostics_even_on_progress_updates() {
    use rivu_protocol::{
        transport::{decode_response_frame, encode_response_frame_into, validate_state},
        wire::{WireResponse, state_response, wire_state},
    };
    let (_directory, mut core) = fixture();
    let (handle, _requests) = request_handle(&core, 1);
    let sections = StateSections {
        playback: true,
        ..Default::default()
    };
    let read = |since| {
        let request = StateRequest { sections, since };
        let mut bytes = Vec::new();
        encode_response_frame_into(
            &WireResponse::State(wire_state(handle.read_state(request))),
            &mut bytes,
        )
        .unwrap();
        let WireResponse::State(wire) = decode_response_frame(&bytes[4..]).unwrap() else {
            panic!("expected state")
        };
        let response = validate_state(state_response(wire), request).unwrap();
        (response.revisions, response.playback.unwrap().playback)
    };
    let output = Arc::new(output_diagnostics(1));
    core.state.playback.audio_output = Some(output.clone());
    core.publish();
    let (initial_revision, initial) = read(None);
    assert_eq!(initial.audio_output.as_ref(), Some(&output));
    core.state.playback.position = 3.0;
    core.publish();
    let (progress_revision, progress) = read(Some(initial_revision));
    assert_eq!(progress.position, 3.0);
    assert_eq!(progress.audio_output.as_ref(), Some(&output));

    Arc::make_mut(core.state.playback.audio_output.as_mut().unwrap()).segment += 1;
    core.publish();
    let (updated_revision, updated) = read(Some(progress_revision));
    assert_eq!(updated.audio_output.unwrap().segment, output.segment + 1);

    core.state.playback.audio_output = None;
    core.publish();
    let (_, cleared) = read(Some(updated_revision));
    assert!(cleared.audio_output.is_none());
}

#[test]
fn published_source_generation_tracks_audio_owner_not_pause_state() {
    let (_directory, mut core) = fixture();
    playing(&mut core, 1);
    core.publish();
    let generation = core.shared.read().source_generation;
    assert_eq!(generation, core.transport.generation);
    core.command(Command::Pause).unwrap();
    core.publish();
    assert_eq!(core.shared.read().source_generation, generation);
    core.command(Command::Stop).unwrap();
    core.publish();
    assert_eq!(
        core.shared.read().source_generation,
        core.transport.generation
    );
    assert_ne!(core.shared.read().source_generation, generation);
}

#[test]
fn accepted_seek_keeps_position_when_older_progress_arrives_and_counts_heard_time() {
    let (_directory, mut core) = fixture();
    let commands = recording_audio(&mut core);
    playing(&mut core, 1);
    let old_progress = AudioEvent::Progress {
        generation: core.transport.generation,
        seek_revision: 0,
        position_seconds: 1.0,
        listened_seconds: 3.0,
    };
    core.command(Command::Seek { seconds: 8.0 }).unwrap();
    assert!(matches!(
        commands.recv_timeout(Duration::from_secs(2)).unwrap(),
        AudioCommand::Seek { seconds: 8.0, .. }
    ));
    core.audio_event(old_progress).unwrap();
    assert_eq!(core.state.playback.position, 8.0);
    assert_eq!(core.transport.session.as_ref().unwrap().heard, 3.0);
    assert_eq!(play_count(&core, 1), 1);
    let forward_revision = core.state.playback.seek_revision;
    progress(&mut core, 8.125, 3.125);
    assert_eq!(core.state.playback.position, 8.125);
    core.command(Command::Seek { seconds: 2.0 }).unwrap();
    let backward_revision = core.state.playback.seek_revision;
    assert!(matches!(
        commands.recv_timeout(Duration::from_secs(2)).unwrap(),
        AudioCommand::Seek { seconds: 2.0, revision } if revision == backward_revision
    ));
    core.audio_event(AudioEvent::Progress {
        generation: core.transport.generation,
        seek_revision: forward_revision,
        position_seconds: 8.25,
        listened_seconds: 3.25,
    })
    .unwrap();
    assert_eq!(core.state.playback.position, 2.0);
    assert_eq!(core.transport.session.as_ref().unwrap().heard, 3.25);
    progress(&mut core, 2.125, 3.375);
    assert_eq!(core.state.playback.position, 2.125);
    assert_eq!(core.transport.session.as_ref().unwrap().heard, 3.375);
    assert_eq!(play_count(&core, 1), 1);
}

#[test]
fn new_source_resets_progress_seek_identity_and_fences_old_source_accounting() {
    let (_directory, mut core) = fixture();
    let _commands = recording_audio(&mut core);
    playing(&mut core, 1);
    core.command(Command::Seek { seconds: 8.0 }).unwrap();
    let old_generation = core.transport.generation;
    core.command(Command::Stop).unwrap();
    playing(&mut core, 2);
    assert_ne!(core.transport.generation, old_generation);
    assert_ne!(core.state.playback.seek_revision, 0);
    core.audio_event(AudioEvent::Progress {
        generation: old_generation,
        seek_revision: 0,
        position_seconds: 9.0,
        listened_seconds: 9.0,
    })
    .unwrap();
    assert_eq!(core.state.playback.position, 0.0);
    assert_eq!(core.transport.session.as_ref().unwrap().heard, 0.0);
    assert_eq!(play_count(&core, 2), 0);
    progress(&mut core, 0.5, 0.5);
    assert_eq!(core.state.playback.position, 0.5);
    assert_eq!(core.transport.session.as_ref().unwrap().heard, 0.5);
}

fn add_test_album(core: &mut Core) {
    core.command(Command::EditTrack {
        track_id: 1,
        title: None,
        artist: None,
        album: Some("Playback album".into()),
        decoder_hint: None,
        release_date: None,
    })
    .unwrap();
}

#[test]
fn playback_statistics_keep_album_cards_stable_and_member_rows_fresh() {
    use rivu_protocol::model::{AlbumKey, AlbumSort, CollectionDestination, CollectionSource};

    let (_directory, mut core) = fixture_with_database(Some(10.0));
    add_test_album(&mut core);
    let albums = Query::Albums {
        query: None,
        sort: AlbumSort::Title,
        offset: 0,
        limit: 24,
    };
    let members = Query::AlbumTracks {
        key: AlbumKey {
            directory: core.track(1).unwrap().path.parent().unwrap().into(),
            title: "Playback album".into(),
        },
        query: None,
        offset: 0,
        limit: 24,
    };
    let baseline = core.query_response(&albums);
    let card_stamp = albums.stamp(baseline.revisions);
    let ViewResponse::Albums(cards) = baseline.result.unwrap() else {
        panic!("expected album cards")
    };
    let album_revision = core.state.library.album_revision;
    let count_revision = core.state.library.count_revision;
    let mut member_stamp = members.stamp(core.query_response(&members).revisions);

    for step in 0..4 {
        match step {
            0 => playing(&mut core, 1),
            1 => progress(&mut core, 3.0, 3.0),
            2 => {
                core.command(Command::SetPlayCount {
                    track_id: 1,
                    play_count: 7,
                })
                .unwrap();
            }
            3 => {
                core.command(Command::RemoveHistory { track_ids: vec![1] })
                    .unwrap();
            }
            _ => unreachable!(),
        }
        let response = core.query_response(&albums);
        assert_eq!(albums.stamp(response.revisions), card_stamp);
        let ViewResponse::Albums(page) = response.result.unwrap() else {
            panic!("expected album cards")
        };
        assert_eq!(page.rows, cards.rows);
        assert_eq!(page.total, cards.total);
        assert_eq!(core.state.library.album_revision, album_revision);
        assert_eq!(core.state.library.count_revision, count_revision);
        let response = core.query_response(&members);
        let stamp = members.stamp(response.revisions);
        assert_ne!(stamp, member_stamp);
        member_stamp = stamp;
        let ViewResponse::AlbumTracks(page) = response.result.unwrap() else {
            panic!("expected album members")
        };
        assert_eq!(page.total, 1);
        assert_eq!(page.rows[0].id, 1);
        assert_eq!(page.rows[0].play_count, [0, 1, 7, 7][step]);
        assert_eq!(core.track(1).unwrap().last_played.is_some(), step != 3);
    }
    let Query::AlbumTracks { key, .. } = members else {
        unreachable!()
    };
    let queue_total = core.state.queue.total;
    core.command(Command::TransferCollection {
        source: CollectionSource::Album {
            key,
            revision: album_revision,
        },
        destination: CollectionDestination::Queue { insertion: None },
    })
    .unwrap();
    assert_eq!(core.state.queue.total, queue_total + 1);
}

#[test]
fn audio_progress_preserves_album_token_when_statistics_change() {
    let (_directory, mut core) = fixture();
    add_test_album(&mut core);
    playing(&mut core, 1);
    core.publish();
    let before = core.shared.read().clone();
    let generation = core.transport.generation;
    for (heard, count) in [(2.0, 0), (3.0, 1), (4.0, 1)] {
        let previous = core.shared.read().clone();
        assert!(
            core.business_event(BusinessEvent::Audio(AudioEvent::Progress {
                generation,
                seek_revision: 0,
                position_seconds: heard,
                listened_seconds: heard,
            }))
        );
        let state = core.shared.read();
        assert_eq!(state.playback.status, PlaybackStatus::Playing);
        assert_eq!(state.playback.position, heard);
        assert_eq!(state.current_track().unwrap().play_count, count);
        assert_eq!(state.library.history[0].track_id, 1);
        assert_eq!(
            state.library.history[0].played_at,
            before.library.history[0].played_at
        );
        assert_eq!(state.library.history[0].play_count, count);
        assert_eq!(
            state.system.revision,
            previous.system.revision.wrapping_add(1)
        );
        assert_eq!(state.library.album_revision, before.library.album_revision);
    }
    assert_eq!(before.library.history[0].play_count, 0);
    assert!(
        core.business_event(BusinessEvent::Audio(AudioEvent::Progress {
            generation: generation.wrapping_sub(1),
            seek_revision: 0,
            position_seconds: 9.0,
            listened_seconds: 9.0,
        }))
    );
    assert_eq!(core.shared.read().playback.position, 4.0);
    assert_eq!(play_count(&core, 1), 1);
}

#[test]
fn audio_progress_publishes_committed_statistics_without_rereading_queue_projection() {
    let (directory, mut core) = fixture_with_database(Some(10.0));
    add_test_album(&mut core);
    playing(&mut core, 1);
    core.publish();
    let before = core.shared.read().clone();
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection.execute_batch("DELETE FROM rivu_meta").unwrap();
    let generation = core.transport.generation;
    for heard in [3.0, 4.0] {
        assert!(
            core.business_event(BusinessEvent::Audio(AudioEvent::Progress {
                generation,
                seek_revision: 0,
                position_seconds: heard,
                listened_seconds: heard,
            }))
        );
        let state = core.shared.read();
        assert_eq!(state.playback.status, PlaybackStatus::Playing);
        assert_eq!(state.current_track().unwrap().play_count, 1);
        assert_eq!(state.library.history[0].play_count, 1);
        assert_eq!(
            state.library.revision,
            before.library.revision.wrapping_add(1)
        );
        assert_eq!(state.library.album_revision, before.library.album_revision);
        assert!(state.queue.revision > before.queue.revision);
        assert!(state.system.last_error.is_none());
        assert_eq!(play_count(&core, 1), 1);
    }
}

#[test]
fn audio_start_publishes_bitrate_revision_without_extra_shape_invalidation() {
    let (directory, mut core) = fixture_with_database(Some(10.0));
    add_test_album(&mut core);
    precision_pending(&mut core);
    core.publish();
    let before = core.shared.read().clone();
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    // Removing an unrelated query target proves that publishing known metadata
    // facts needs no structural queue read.
    connection.execute_batch("DELETE FROM rivu_meta").unwrap();
    let mut event = started_event(&core, Some(10.0));
    if let AudioEvent::Started { info, .. } = &mut event {
        info.bitrate_bps = Some(192_000);
        info.bitrate_exact = true;
    }
    assert!(core.business_event(BusinessEvent::Audio(event)));
    let stored = core.store.track(1).unwrap().unwrap();
    let state = core.shared.read();
    assert_eq!(stored.bitrate_bps, Some(192_000));
    assert!(stored.bitrate_exact);
    assert_eq!(
        state.current_track().unwrap().bitrate_bps,
        stored.bitrate_bps
    );
    assert!(state.current_track().unwrap().bitrate_exact);
    // The start independently changes last-played statistics exactly once;
    // bitrate precision contributes only its payload freshness revision.
    assert_eq!(
        state.library.revision,
        before.library.revision.wrapping_add(1)
    );
    assert_eq!(state.library.album_revision, before.library.album_revision);
    assert_eq!(state.queue.revision, before.queue.revision);
    assert_eq!(
        state.library.bitrate_revision,
        before.library.bitrate_revision.wrapping_add(1)
    );
    assert!(state.system.last_error.is_none());
}

#[test]
fn terminal_audio_events_publish_metadata_committed_by_retiring_started() {
    for failed in [false, true] {
        let (_directory, mut core) = fixture();
        add_test_album(&mut core);
        precision_pending(&mut core);
        core.publish();
        let before = core.shared.read().library.album_revision;
        let generation = core.transport.generation;
        let mut event = started_event(&core, Some(10.0));
        if let AudioEvent::Started { info, .. } = &mut event {
            info.bitrate_bps = Some(192_000);
            info.bitrate_exact = true;
        }
        let (sender, events) = async_channel::bounded(1);
        core.engine.events = Some(events);
        sender.try_send(event).unwrap();
        let terminal = if failed {
            AudioEvent::Failed {
                generation,
                kind: audio::AudioFailureKind::Source,
                message: "Decoder failed".into(),
            }
        } else {
            AudioEvent::DecoderStopped {
                snapshot: audio::AudioSnapshot {
                    generation,
                    ..Default::default()
                },
            }
        };
        assert!(core.business_event(BusinessEvent::Audio(terminal)));
        let state = core.shared.read();
        assert_ne!(core.transport.generation, generation);
        assert_eq!(state.playback.status, PlaybackStatus::Stopped);
        assert!(state.current_track().unwrap().bitrate_exact);
        assert_eq!(state.library.album_revision, before);
        if failed {
            assert_eq!(state.system.last_error.as_deref(), Some("Decoder failed"));
        }
    }
}

#[test]
fn deferred_bitrate_flush_refreshes_payload_without_shape_invalidation() {
    let (_directory, mut core) = fixture();
    add_test_album(&mut core);
    precision_pending(&mut core);
    started(&mut core, Some(10.0)).unwrap();
    core.publish();
    let before = core.shared.read().clone();
    core.transport.session.as_mut().unwrap().pending_bitrate = Some((192_000, true));
    core.transport.write_deferred = true;
    core.flush_deferred_playback().unwrap();
    core.publish();
    let state = core.shared.read();
    assert!(state.current_track().unwrap().bitrate_exact);
    assert_eq!(state.current_track().unwrap().bitrate_bps, Some(192_000));
    assert_eq!(state.library.revision, before.library.revision);
    assert_eq!(
        state.library.structure_revision,
        before.library.structure_revision
    );
    assert_eq!(state.library.album_revision, before.library.album_revision);
    assert_eq!(
        state.library.playlist_revision,
        before.library.playlist_revision
    );
    assert_eq!(state.queue, before.queue);
    assert!(Arc::ptr_eq(
        &state.library.metadata_revisions,
        &before.library.metadata_revisions
    ));
    assert!(Arc::ptr_eq(
        &state.library.playlist_entry_revisions,
        &before.library.playlist_entry_revisions
    ));
    assert_eq!(
        state.revisions.changed_since(before.revisions),
        StateSections {
            current_track: true,
            library: true,
            ..StateSections::default()
        }
    );
    assert_eq!(state.library.track_total, before.library.track_total);
    assert_eq!(state.library.playlist_total, before.library.playlist_total);
    assert_eq!(
        state.library.duplicate_groups_revision,
        before.library.duplicate_groups_revision
    );
    assert_eq!(
        state.library.duplicate_members_revision,
        before.library.duplicate_members_revision
    );
    assert_eq!(
        state.library.bitrate_revision,
        before.library.bitrate_revision.wrapping_add(1)
    );
    assert!(!core.transport.write_deferred);
}

#[test]
fn bitrate_commit_rejects_payload_batch_baselines_and_occurrence_continuations() {
    let (_directory, mut core) = fixture();
    precision_pending(&mut core);
    core.enqueue(&[2]).unwrap();
    started(&mut core, Some(10.0)).unwrap();
    let playlist_id = core.store.create_playlist("Bitrate continuation").unwrap();
    core.advance_playlist_entry_revision(playlist_id);
    core.command(Command::AddPlaylist {
        playlist_id,
        track_ids: vec![1, 2],
    })
    .unwrap();
    let queue_query = Query::QueueBatch {
        query: None,
        after: None,
        limit: 1,
        expected: None,
    };
    let playlist_query = Query::PlaylistEntryBatch {
        playlist_id,
        query: None,
        after: None,
        limit: 1,
        expected: None,
    };
    let tracks_query = Query::TrackBatch {
        query: None,
        favorite: None,
        missing: None,
        after: None,
        limit: 1,
        expected: None,
    };
    let queue_before = core.query_response(&queue_query);
    let playlist_before = core.query_response(&playlist_query);
    let tracks_before = core.query_response(&tracks_query);
    let Ok(ViewResponse::QueueBatch(queue_batch)) = queue_before.result else {
        panic!("queue batch failed")
    };
    let Ok(ViewResponse::PlaylistEntryBatch(playlist_batch)) = playlist_before.result else {
        panic!("playlist batch failed")
    };
    assert!(queue_batch.next.is_some());
    assert!(playlist_batch.next.is_some());
    core.transport.session.as_mut().unwrap().pending_bitrate = Some((192_000, true));
    core.transport.write_deferred = true;
    core.flush_deferred_playback().unwrap();
    for query in [
        Query::QueueBatch {
            query: None,
            after: queue_batch.next,
            limit: 1,
            expected: None,
        },
        Query::PlaylistEntryBatch {
            playlist_id,
            query: None,
            after: playlist_batch.next,
            limit: 1,
            expected: None,
        },
        Query::QueueBatch {
            query: None,
            after: None,
            limit: 1,
            expected: Some(queue_before.revisions),
        },
        Query::PlaylistEntryBatch {
            playlist_id,
            query: None,
            after: None,
            limit: 1,
            expected: Some(playlist_before.revisions),
        },
        Query::TrackBatch {
            query: None,
            favorite: None,
            missing: None,
            after: None,
            limit: 1,
            expected: Some(tracks_before.revisions),
        },
    ] {
        assert!(
            matches!(core.view(&query), Err(QueryError::RevisionChanged)),
            "{query:?}"
        );
    }
}

#[test]
fn audio_eof_resolved_duration_publishes_final_count_without_album_invalidation() {
    let (_directory, mut core) = fixture_with_database(None);
    add_test_album(&mut core);
    pending(&mut core, 1);
    started(&mut core, None).unwrap();
    progress(&mut core, 3.0, 3.0);
    core.publish();
    let before = core.shared.read().library.album_revision;
    assert_eq!(play_count(&core, 1), 0);
    let event = AudioEvent::Ended {
        generation: core.transport.generation,
        completed_duration: Some(3.0),
        bitrate_bps: None,
    };
    assert!(core.business_event(BusinessEvent::Audio(event)));
    let state = core.shared.read();
    assert_eq!(state.playback.duration, None);
    assert_eq!(state.current_track().unwrap().id, 2);
    assert_eq!(state.playback.status, PlaybackStatus::Stopped);
    assert_eq!(state.current_track().unwrap().play_count, 0);
    assert_eq!(play_count(&core, 1), 1);
    assert_eq!(state.library.album_revision, before);
}

#[test]
fn rejected_audio_progress_count_preserves_statistics_and_album_token() {
    let (directory, mut core) = fixture_with_database(Some(10.0));
    playing(&mut core, 1);
    core.publish();
    let before = core.shared.read().clone();
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_count BEFORE UPDATE OF play_count ON tracks
             BEGIN SELECT RAISE(ABORT,'count rejected'); END;",
        )
        .unwrap();
    let event = AudioEvent::Progress {
        generation: core.transport.generation,
        seek_revision: 0,
        position_seconds: 3.0,
        listened_seconds: 3.0,
    };
    assert!(core.business_event(BusinessEvent::Audio(event)));
    let state = core.shared.read();
    assert_eq!(state.playback.position, 3.0);
    assert_eq!(state.playback.status, PlaybackStatus::Playing);
    assert_eq!(state.current_track().unwrap().play_count, 0);
    assert_eq!(play_count(&core, 1), 0);
    assert!(!core.transport.session.as_ref().unwrap().counted);
    assert_eq!(state.library.revision, before.library.revision);
    assert_eq!(state.library.album_revision, before.library.album_revision);
    assert!(
        state
            .system
            .last_error
            .as_ref()
            .unwrap()
            .contains("count rejected")
    );
}

#[test]
fn manual_play_count_updates_projections_without_consuming_playback_count() {
    let (_directory, mut core) = fixture_with_database(Some(10.0));
    playing(&mut core, 1);
    let last_played = core.track(1).unwrap().last_played;
    let before = core.state.query_revisions();
    core.command(Command::SetPlayCount {
        track_id: 1,
        play_count: 7,
    })
    .unwrap();
    assert!(!core.transport.session.as_ref().unwrap().counted);
    assert_eq!(core.track(1).unwrap().last_played, last_played);
    assert_eq!(core.state.current_track().unwrap().play_count, 7);
    assert_eq!(core.state.library.history[0].play_count, 7);
    assert_eq!(core.state.library.revision, before.library + 1);
    assert_eq!(core.state.queue.revision, before.queue + 1);
    // Play counts are row values: commands pinned to queue positions stay valid.
    assert_eq!(core.state.queue.structure_revision, before.queue_structure);
    core.command(Command::InsertQueue {
        track_ids: vec![2],
        index: 0,
        expected_revision: before.queue_structure,
    })
    .unwrap();
    assert_ne!(core.state.queue.structure_revision, before.queue_structure);
    assert!(
        core.command(Command::MoveQueue {
            queue_id: 1,
            index: 0,
            expected_revision: before.queue_structure,
        })
        .is_err()
    );
    let unchanged = core.state.query_revisions();
    core.command(Command::SetPlayCount {
        track_id: 1,
        play_count: 7,
    })
    .unwrap();
    assert_eq!(core.state.query_revisions(), unchanged);
    assert!(
        core.command(Command::SetPlayCount {
            track_id: 1,
            play_count: u64::MAX
        })
        .is_err()
    );
    assert!(
        core.command(Command::SetPlayCount {
            track_id: 999,
            play_count: 0
        })
        .is_err()
    );
    progress(&mut core, 8.0, 8.0);
    assert_eq!(play_count(&core, 1), 8);
    assert!(core.transport.session.as_ref().unwrap().counted);
    core.command(Command::SetPlayCount {
        track_id: 1,
        play_count: 0,
    })
    .unwrap();
    progress(&mut core, 9.0, 9.0);
    assert_eq!(play_count(&core, 1), 0);
    assert!(core.transport.session.as_ref().unwrap().counted);
}

#[test]
fn manual_play_count_recovers_deferred_count_before_overwriting() {
    let (_directory, mut core) = fixture_with_database(Some(10.0));
    playing(&mut core, 1);
    core.transport.session.as_mut().unwrap().heard = 8.0;
    core.transport.write_deferred = true;
    core.command(Command::SetPlayCount {
        track_id: 1,
        play_count: 4,
    })
    .unwrap();
    assert_eq!(play_count(&core, 1), 4);
    assert!(core.transport.session.as_ref().unwrap().counted);
    assert!(!core.transport.write_deferred);
    progress(&mut core, 9.0, 9.0);
    assert_eq!(play_count(&core, 1), 4);
}

#[test]
fn manual_play_count_does_not_overwrite_failed_deferred_statistics() {
    let (directory, mut core) = fixture_with_database(Some(10.0));
    playing(&mut core, 1);
    core.transport.session.as_mut().unwrap().heard = 8.0;
    core.transport.write_deferred = true;
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection.execute_batch("CREATE TRIGGER reject_count BEFORE UPDATE OF play_count ON tracks BEGIN SELECT RAISE(ABORT,'count rejected'); END").unwrap();
    assert!(
        core.command(Command::SetPlayCount {
            track_id: 1,
            play_count: 4
        })
        .is_err()
    );
    assert_eq!(play_count(&core, 1), 0);
    assert!(!core.transport.session.as_ref().unwrap().counted);
}

#[test]
fn saturated_audio_admission_preserves_state_requests_events_and_command_order() {
    let (_directory, mut core) = fixture();
    let (commands, receive) = async_channel::bounded(64);
    core.engine.replace_commands(commands.clone());
    core.command(Command::Device {
        name: Some("accepted-output".into()),
    })
    .unwrap();
    core.flush_config().unwrap();
    for index in 1..64 {
        commands
            .try_send(audio::QueuedAudioCommand::test_unfenced(
                AudioCommand::Volume(index as f32),
            ))
            .unwrap();
    }
    let (events, event_receive) = async_channel::bounded(128);
    for index in 0..128 {
        events
            .try_send(AudioEvent::OutputSettingsFailed {
                request: core.output_settings_request,
                device: core.preferences.live().output_device.clone(),
                auto_mix: core.preferences.settings().pipewire_auto_mix,
                message: format!("accepted failure {index}"),
            })
            .unwrap();
    }
    core.engine.events = Some(event_receive);
    let saved = std::fs::read(&core.state.configuration.config_path).unwrap();
    let generation = core.transport.generation;
    let (finished, completion) = bounded(1);
    let worker = thread::spawn(move || {
        let result = core.command(Command::Device {
            name: Some("rejected-output".into()),
        });
        finished
            .send((core, result))
            .unwrap_or_else(|_| panic!("Core result receiver stopped"));
    });
    let (mut core, result) = match completion.recv_timeout(Duration::from_secs(2)) {
        Ok(result) => result,
        Err(error) => {
            // Unblock the old blocking-send implementation before failing, so
            // this deterministic regression never leaves a parked Core thread.
            drop(receive);
            worker.join().unwrap();
            panic!("saturated Core command did not return: {error}");
        }
    };
    worker.join().unwrap();
    result.unwrap_err();
    assert_eq!(core.output_settings_request, 1);
    assert_eq!(core.transport.generation, generation);
    assert_eq!(
        core.preferences.live().output_device.as_deref(),
        Some("accepted-output")
    );
    assert_eq!(
        std::fs::read(&core.state.configuration.config_path).unwrap(),
        saved
    );

    core.state.playback.position = 2.0;
    let volume = core.preferences.live().volume;
    let seek_revision = core.state.playback.seek_revision;
    for (command, status) in [
        (Command::Volume { value: 0.2 }, PlaybackStatus::Playing),
        (Command::Pause, PlaybackStatus::Playing),
        (Command::Resume, PlaybackStatus::Paused),
        (Command::Seek { seconds: 5.0 }, PlaybackStatus::Playing),
    ] {
        core.state.playback.status = status;
        core.command(command).unwrap_err();
        assert_eq!(core.state.playback.status, status);
        assert_eq!(core.state.playback.position, 2.0);
        assert_eq!(core.state.playback.seek_revision, seek_revision);
        assert_eq!(core.preferences.live().volume, volume);
    }
    assert_eq!(receive.len(), 64);
    assert_eq!(core.engine.events.as_ref().unwrap().len(), 128);
    assert!(matches!(
        receive.try_recv().unwrap().command,
        AudioCommand::OutputSettings { request: 1, device: Some(device), .. }
            if device == "accepted-output"
    ));
    for index in 1..64 {
        assert!(matches!(
            receive.try_recv().unwrap().command,
            AudioCommand::Volume(value) if value == index as f32
        ));
    }
    assert!(receive.try_recv().is_err());
    for index in 0..128 {
        let event = core.engine.events.as_mut().unwrap().try_recv().unwrap();
        core.audio_event(event).unwrap();
        assert_eq!(
            core.state.system.last_error,
            Some(format!("accepted failure {index}"))
        );
    }
    core.command(Command::Device {
        name: Some("next-accepted-output".into()),
    })
    .unwrap();
    assert!(matches!(
        receive.try_recv().unwrap().command,
        AudioCommand::OutputSettings { request: 2, .. }
    ));
    assert!(
        receive.try_recv().is_err(),
        "rejected commands must not be replayed"
    );
    drop(receive);
    assert!(core.command(Command::Volume { value: 0.3 }).is_err());
    assert_eq!(core.preferences.live().volume, volume);
}

#[test]
fn activity_updates_playback_but_only_display_statistics_invalidate_queue_pages() {
    let (_directory, mut core) = fixture();
    pending(&mut core, 1);
    let revision = core.state.queue.revision;
    started(&mut core, Some(10.0)).unwrap();
    assert!(core.state.current_track().unwrap().last_played.is_some());
    assert_eq!(core.state.queue.revision, revision);
    progress(&mut core, 3.0, 3.0);
    assert_ne!(core.state.queue.revision, revision);
    assert_eq!(
        core.store.queue_page(None, 0, 1).unwrap().rows[0]
            .track
            .play_count,
        1
    );
}

#[test]
fn playback_publication_does_not_invalidate_unchanged_sections() {
    let (_directory, mut core) = fixture();
    core.publish();
    let before = core.state.revisions;
    let wakeup_revision = core.shared.read().system.revision;
    core.state.playback.position = 2.0;
    core.publish();
    assert_eq!(
        core.state.revisions.changed_since(before),
        StateSections {
            playback: true,
            ..StateSections::default()
        }
    );
    {
        let published = core.shared.read();
        assert_eq!(published.revisions.system, before.system);
        assert_ne!(published.system.revision, wakeup_revision);
    }
    let before = core.state.revisions;
    core.state.system.last_error = Some("failed scan".into());
    core.publish();
    assert_eq!(
        core.state.revisions.changed_since(before),
        StateSections {
            system: true,
            ..StateSections::default()
        }
    );
}

pub(super) fn scan_written_source(
    core: &mut Core,
    path: PathBuf,
    edit: impl FnOnce(&mut MediaInfo),
) {
    let metadata = std::fs::metadata(&path).unwrap();
    let mut media = core
        .store
        .known_source(&path)
        .unwrap()
        .unwrap()
        .media
        .unwrap();
    edit(&mut media);
    let impacts = core
        .store
        .apply_scan(&ScanResult {
            records: vec![Arc::new(ScanRecord {
                path,
                size: metadata.len(),
                modified_ns: metadata
                    .modified()
                    .unwrap()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos() as i64,
                fingerprint: None,
                probe_provenance: Default::default(),
                media,
            })],
            ..ScanResult::default()
        })
        .unwrap();
    core.apply_catalog_changes(impacts).unwrap();
}

fn precision_pending(core: &mut Core) {
    let path = core.store.track(1).unwrap().unwrap().path;
    std::fs::write(&path, b"encoded source").unwrap();
    scan_written_source(core, path, |media| {
        media.bitrate_bps = Some(128_000);
        media.bitrate_exact = false;
    });
    core.command(Command::ClearQueue).unwrap();
    core.enqueue(&[1]).unwrap();
    let queue_id = core.store.queue_id_at(0).unwrap().unwrap();
    pending(core, queue_id);
    assert!(core.transport.session.as_ref().unwrap().source.is_some());
}

#[test]
fn playback_started_upgrades_estimate_and_duplicate_cannot_downgrade() {
    let (_directory, mut core) = fixture();
    precision_pending(&mut core);
    let playlist_id = core.store.create_playlist("Bitrate scope").unwrap();
    core.advance_playlist_entry_revision(playlist_id);
    core.command(Command::AddPlaylist {
        playlist_id,
        track_ids: vec![1, 2],
    })
    .unwrap();
    let query = Query::PlaylistEntries {
        playlist_id,
        query: None,
        offset: 0,
        limit: 2,
    };
    let playlist_stamp = query.stamp(core.query_response(&query).revisions);
    let mut event = started_event(&core, Some(10.0));
    if let AudioEvent::Started { info, .. } = &mut event {
        info.bitrate_bps = Some(128_000);
        info.bitrate_exact = true;
    }
    core.audio_event(event).unwrap();
    assert!(core.store.track(1).unwrap().unwrap().bitrate_exact);
    assert!(core.state.current_track().unwrap().bitrate_exact);
    assert!(
        core.store.queue_page(None, 0, 10).unwrap().rows[0]
            .track
            .bitrate_exact
    );
    assert_ne!(
        query.stamp(core.query_response(&query).revisions),
        playlist_stamp
    );
    let revision = core.state.library.revision;
    let bitrate_revision = core.state.library.bitrate_revision;
    let mut duplicate = started_event(&core, Some(10.0));
    if let AudioEvent::Started { info, .. } = &mut duplicate {
        info.bitrate_bps = Some(64_000);
    }
    core.audio_event(duplicate).unwrap();
    assert_eq!(core.state.library.revision, revision);
    assert_eq!(core.state.library.bitrate_revision, bitrate_revision);
    assert_eq!(
        core.store.track(1).unwrap().unwrap().bitrate_bps,
        Some(128_000)
    );
}

#[test]
fn stale_playback_start_cannot_upgrade_precision() {
    let (_directory, mut core) = fixture();
    precision_pending(&mut core);
    let revision = core.state.library.revision;
    let bitrate_revision = core.state.library.bitrate_revision;
    let mut event = started_event(&core, Some(10.0));
    if let AudioEvent::Started { generation, info } = &mut event {
        *generation = generation.wrapping_sub(1);
        info.bitrate_bps = Some(192_000);
        info.bitrate_exact = true;
    }
    core.audio_event(event).unwrap();
    assert_eq!(core.state.library.revision, revision);
    assert_eq!(core.state.library.bitrate_revision, bitrate_revision);
    assert!(!core.transport.session.as_ref().unwrap().started);
    assert!(!core.store.track(1).unwrap().unwrap().bitrate_exact);
    assert_eq!(
        core.store.track(1).unwrap().unwrap().bitrate_bps,
        Some(128_000)
    );
}

#[test]
fn full_eof_upgrades_estimate_but_stale_and_stopped_events_do_not() {
    for drain in [false, true] {
        let (_directory, mut core) = fixture();
        precision_pending(&mut core);
        started(&mut core, Some(10.0)).unwrap();
        let generation = core.transport.generation;
        core.audio_event(AudioEvent::Ended {
            generation: generation.wrapping_sub(1),
            completed_duration: None,
            bitrate_bps: Some(192_000),
        })
        .unwrap();
        assert!(!core.store.track(1).unwrap().unwrap().bitrate_exact);
        if drain {
            let (send, receive) = async_channel::bounded(1);
            core.engine.events = Some(receive);
            send.try_send(AudioEvent::Ended {
                generation,
                completed_duration: None,
                bitrate_bps: Some(192_000),
            })
            .unwrap();
            core.finish_playback(Ok(None), Ok(())).unwrap();
        } else {
            core.audio_event(AudioEvent::Ended {
                generation,
                completed_duration: None,
                bitrate_bps: Some(192_000),
            })
            .unwrap();
        }
        let exact = core.store.track(1).unwrap().unwrap();
        assert_eq!(exact.bitrate_bps, Some(192_000));
        assert!(exact.bitrate_exact);
        let revision = core.state.library.revision;
        core.audio_event(AudioEvent::Ended {
            generation,
            completed_duration: None,
            bitrate_bps: Some(256_000),
        })
        .unwrap();
        assert_eq!(core.state.library.revision, revision);
        assert_eq!(core.store.track(1).unwrap().unwrap(), exact);
    }
    let (_directory, mut core) = fixture();
    precision_pending(&mut core);
    started(&mut core, Some(10.0)).unwrap();
    let generation = core.transport.generation;
    core.finish_playback(Ok(None), Ok(())).unwrap();
    core.audio_event(AudioEvent::Ended {
        generation,
        completed_duration: None,
        bitrate_bps: Some(192_000),
    })
    .unwrap();
    assert!(!core.store.track(1).unwrap().unwrap().bitrate_exact);
}

#[test]
fn retiring_eof_bitrate_remains_fresh_after_final_statistics() {
    let (_directory, mut core) = fixture();
    precision_pending(&mut core);
    started(&mut core, Some(10.0)).unwrap();
    let generation = core.transport.generation;
    let baseline = core.state.library.bitrate_revision;
    let (send, receive) = async_channel::bounded(1);
    core.engine.events = Some(receive);
    send.try_send(AudioEvent::Ended {
        generation,
        completed_duration: None,
        bitrate_bps: Some(192_000),
    })
    .unwrap();
    core.finish_playback(
        Ok(Some(audio::AudioSnapshot {
            generation,
            position_seconds: 10.0,
            listened_seconds: 3.0,
        })),
        Ok(()),
    )
    .unwrap();
    assert_eq!(play_count(&core, 1), 1);
    let library = &core.state.library;
    assert_eq!(library.bitrate_revision, baseline.wrapping_add(1));
    let track = core.store.track(1).unwrap().unwrap();
    assert_eq!(
        (track.bitrate_bps, track.bitrate_exact),
        (Some(192_000), true)
    );
}

#[test]
fn same_track_restart_retains_queued_started_and_eof_bitrate_upgrades() {
    for eof in [false, true] {
        let (_directory, mut core) = fixture();
        precision_pending(&mut core);
        let queue_id = core.store.queue_id_at(0).unwrap().unwrap();
        let generation = core.transport.generation;
        let event = if eof {
            started(&mut core, Some(10.0)).unwrap();
            AudioEvent::Ended {
                generation,
                completed_duration: None,
                bitrate_bps: Some(192_000),
            }
        } else {
            let mut event = started_event(&core, Some(10.0));
            if let AudioEvent::Started { info, .. } = &mut event {
                info.bitrate_bps = Some(192_000);
                info.bitrate_exact = true;
            }
            event
        };
        let _commands = recording_audio(&mut core);
        let (sender, events) = async_channel::bounded(1);
        core.engine.events = Some(events);
        sender.try_send(event).unwrap();

        core.start(queue_id, QueueHistory::Preserve).unwrap();
        assert_eq!(core.transport.generation, generation.wrapping_add(1));
        assert!(!core.transport.session.as_ref().unwrap().started);
        assert!(core.transport.session.as_ref().unwrap().source.is_none());

        // A new decoder estimate must not replace the retiring worker's upgrade.
        let mut event = started_event(&core, Some(10.0));
        if let AudioEvent::Started { info, .. } = &mut event {
            info.bitrate_bps = Some(64_000);
        }
        for event in [None, Some(event)] {
            if let Some(event) = event {
                core.audio_event(event).unwrap();
            }
            core.publish();
            let stored = core.store.track(1).unwrap().unwrap();
            assert_eq!(stored.bitrate_bps, Some(192_000));
            assert!(stored.bitrate_exact);
            let state = core.shared.read();
            assert_eq!(state.playback.status, PlaybackStatus::Playing);
            assert_eq!(state.queue.current_id, Some(queue_id));
            assert_eq!(state.current_track().unwrap(), &stored);
            let page = core.store.queue_page(None, 0, 1).unwrap();
            assert_eq!(page.rows[0].track.bitrate_bps, stored.bitrate_bps);
            assert_eq!(page.rows[0].track.bitrate_exact, stored.bitrate_exact);
        }
    }
}

#[test]
fn playback_bitrate_runtime_replacement_and_optional_failure_do_not_interrupt_start() {
    for replace in [false, true] {
        let (_directory, mut core) = fixture();
        precision_pending(&mut core);
        let bitrate_revision = core.state.library.bitrate_revision;
        if replace {
            let path = core.state.current_track().unwrap().path.clone();
            std::fs::write(path, b"different encoded source with different size").unwrap();
        }
        let mut event = started_event(&core, Some(10.0));
        if let AudioEvent::Started { info, .. } = &mut event {
            info.bitrate_bps = Some(if replace { 192_000 } else { u64::MAX });
            info.bitrate_exact = true;
        }
        core.audio_event(event).unwrap();
        assert_eq!(core.state.library.bitrate_revision, bitrate_revision);
        assert!(core.transport.session.as_ref().unwrap().started);
        assert_eq!(core.state.playback.status, PlaybackStatus::Playing);
        let track = core.store.track(1).unwrap().unwrap();
        assert_eq!(track.bitrate_bps, Some(128_000));
        assert!(!track.bitrate_exact);
    }
}

#[test]
fn failed_bitrate_transaction_does_not_publish_an_update() {
    let (directory, mut core) = fixture();
    precision_pending(&mut core);
    let before = core.state.library.bitrate_revision;
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_bitrate BEFORE UPDATE OF bitrate_bps,bitrate_exact ON tracks
         BEGIN SELECT RAISE(ABORT,'reject bitrate enrichment'); END;",
        )
        .unwrap();
    let mut event = started_event(&core, Some(10.0));
    if let AudioEvent::Started { info, .. } = &mut event {
        info.bitrate_bps = Some(192_000);
        info.bitrate_exact = true;
    }
    core.audio_event(event).unwrap();
    assert_eq!(core.state.library.bitrate_revision, before);
    assert!(core.transport.session.as_ref().unwrap().started);
    let stored = core.store.track(1).unwrap().unwrap();
    assert_eq!(
        (stored.bitrate_bps, stored.bitrate_exact),
        (Some(128_000), false)
    );
    let current = core.state.current_track().unwrap();
    assert_eq!(
        (current.bitrate_bps, current.bitrate_exact),
        (Some(128_000), false)
    );
}

#[test]
fn unchanged_bitrate_enrichment_does_not_publish_an_update() {
    let (_directory, mut core) = fixture();
    precision_pending(&mut core);
    started(&mut core, Some(10.0)).unwrap();
    let before = core.state.library.bitrate_revision;
    core.transport.session.as_mut().unwrap().pending_bitrate = Some((128_000, false));
    core.transport.write_deferred = true;
    core.flush_deferred_playback().unwrap();
    assert_eq!(core.state.library.bitrate_revision, before);
    let stored = core.store.track(1).unwrap().unwrap();
    assert_eq!(
        (stored.bitrate_bps, stored.bitrate_exact),
        (Some(128_000), false)
    );
}

#[test]
fn successful_start_records_recent_once_and_twenty_percent_is_strict() {
    let (_directory, mut core) = fixture();
    edit_preferences(&mut core, |config| {
        config.play_count_threshold_percent = 20.0
    });
    pending(&mut core, 1);
    assert!(core.store.history(200).unwrap().is_empty());
    started(&mut core, Some(10.0)).unwrap();
    assert_eq!(core.store.history(200).unwrap()[0].track_id, 1);
    assert_eq!(play_count(&core, 1), 0);

    // A duplicate Started must not refresh last-played a second time.
    let played_at = core.store.history(200).unwrap()[0].played_at;
    core.transport.session.as_mut().unwrap().paused_at = Some(7);
    started(&mut core, Some(10.0)).unwrap();
    assert_eq!(core.store.history(200).unwrap()[0].played_at, played_at);
    progress(&mut core, 9.0, 2.0);
    progress(&mut core, 9.0, f64::NAN);
    progress(&mut core, 9.0, f64::INFINITY);
    assert_eq!(play_count(&core, 1), 0);
    progress(&mut core, 9.0, 2.000_001);
    assert_eq!(play_count(&core, 1), 1);
    assert_eq!(core.state.current_track().unwrap().play_count, 1);
    assert_eq!(
        core.store.queue_page(None, 0, 1).unwrap().rows[0]
            .track
            .play_count,
        1
    );
    progress(&mut core, 9.5, 3.0);
    assert_eq!(play_count(&core, 1), 1);
    assert_eq!(core.state.current_track().unwrap().play_count, 1);
    assert_eq!(
        core.store.queue_page(None, 0, 1).unwrap().rows[0]
            .track
            .play_count,
        1
    );
}

#[test]
fn configured_threshold_controls_counting_including_zero_percent() {
    for percent in [0.0, 50.0, 99.0] {
        let (_directory, mut core) = fixture();
        edit_preferences(&mut core, |config| {
            config.play_count_threshold_percent = percent
        });
        playing(&mut core, 1);
        let boundary = 10.0 * percent / 100.0;
        progress(&mut core, 10.0, boundary);
        assert_eq!(play_count(&core, 1), 0);
        progress(&mut core, 10.0, boundary + 0.000_001);
        assert_eq!(play_count(&core, 1), 1);
    }
}

#[test]
fn repeated_progress_pause_seek_and_resume_count_only_once() {
    let (_directory, mut core) = fixture();
    playing(&mut core, 1);
    progress(&mut core, 1.0, 1.0);
    core.command(Command::Pause).unwrap();
    progress(&mut core, 1.0, 1.0);
    core.command(Command::Seek { seconds: 9.0 }).unwrap();
    assert_eq!(play_count(&core, 1), 0);
    core.command(Command::Resume).unwrap();
    progress(&mut core, 9.5, 1.5);
    core.command(Command::Seek { seconds: 0.0 }).unwrap();
    progress(&mut core, 0.5, 2.0);
    assert_eq!(play_count(&core, 1), 0);
    progress(&mut core, 1.0, 2.5);
    for _ in 0..3 {
        core.command(Command::Pause).unwrap();
        core.command(Command::Resume).unwrap();
        core.command(Command::Seek { seconds: 5.0 }).unwrap();
        progress(&mut core, 5.0, 2.0);
        progress(&mut core, 8.0, 8.0);
    }
    let final_activity = core.state.playback.last_heard_at.unwrap();
    core.stop().unwrap();
    assert_eq!(play_count(&core, 1), 1);
    assert_eq!(
        core.store.history(200).unwrap()[0].played_at,
        final_activity
    );
}

#[test]
fn paused_confirmations_do_not_advance_activity_at_stop() {
    let (_directory, mut core) = fixture();
    pending(&mut core, 1);
    core.transport.session.as_mut().unwrap().paused_at = Some(16);
    started(&mut core, Some(10.0)).unwrap();
    core.transport.session.as_mut().unwrap().paused_at = None;
    core.command(Command::Pause).unwrap();
    assert!(core.transport.session.as_ref().unwrap().paused_at.is_some());
    // Fix the pause boundary well before wall-clock time and after startup.
    core.transport.session.as_mut().unwrap().paused_at = Some(17);
    progress(&mut core, 1.0, 1.0);
    assert_eq!(core.state.playback.last_heard_at, Some(17));
    assert_eq!(core.transport.session.as_ref().unwrap().heard, 1.0);
    assert_eq!(play_count(&core, 1), 0);
    let generation = core.transport.generation;
    core.finish_playback(
        Ok(Some(rivu_audio::AudioSnapshot {
            generation,
            position_seconds: 3.0,
            listened_seconds: 3.0,
        })),
        Ok(()),
    )
    .unwrap();
    assert_eq!(core.store.history(200).unwrap()[0].played_at, 17);
    assert_eq!(play_count(&core, 1), 1);
}

#[test]
fn failed_load_and_stale_events_neither_count_nor_record_recent() {
    let (_directory, mut core) = fixture();
    pending(&mut core, 1);
    let generation = core.transport.generation;
    let mut stale = started_event(&core, Some(10.0));
    if let AudioEvent::Started { generation, .. } = &mut stale {
        *generation = generation.wrapping_sub(1);
    }
    core.audio_event(stale).unwrap();
    progress(&mut core, 10.0, 10.0);
    core.audio_event(AudioEvent::Failed {
        generation,
        kind: audio::AudioFailureKind::Source,
        message: "Decoder failed".into(),
    })
    .unwrap();
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    assert_eq!(
        core.state.system.last_error.as_deref(),
        Some("Decoder failed")
    );
    assert_ne!(core.transport.generation, generation);
    core.audio_event(AudioEvent::Progress {
        generation,
        seek_revision: 0,
        position_seconds: 10.0,
        listened_seconds: 10.0,
    })
    .unwrap();
    assert_eq!(core.state.playback.position, 0.0);
    assert_eq!(play_count(&core, 1), 0);
    assert!(core.store.history(200).unwrap().is_empty());
}

#[test]
fn final_stop_snapshot_counts_only_matching_generation_above_boundary() {
    for (heard, stale, expected) in [(2.0, false, 0), (2.01, false, 1), (10.0, true, 0)] {
        let (_directory, mut core) = fixture();
        playing(&mut core, 1);
        progress(&mut core, 2.0, 2.0);
        let generation = core.transport.generation;
        let snapshot_generation = if stale { generation - 1 } else { generation };
        core.finish_playback(
            Ok(Some(audio::AudioSnapshot {
                generation: snapshot_generation,
                position_seconds: 2.0,
                listened_seconds: heard,
            })),
            Ok(()),
        )
        .unwrap();
        assert_eq!(play_count(&core, 1), expected);
        assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
        assert_ne!(core.transport.generation, generation);
        assert!(core.transport.session.is_none());
        assert_eq!(
            core.state.playback.stopped_source_generation,
            (!stale).then_some(generation)
        );
        core.audio_event(AudioEvent::Progress {
            generation,
            seek_revision: 0,
            position_seconds: 10.0,
            listened_seconds: 10.0,
        })
        .unwrap();
        assert_eq!(play_count(&core, 1), expected);
    }
}

#[test]
fn switching_selection_counts_final_snapshot_without_invalidating_its_position() {
    let (_directory, mut core) = fixture();
    playing(&mut core, 1);
    progress(&mut core, 2.0, 2.0);
    let generation = core.transport.generation;
    let (commands, receive) = async_channel::bounded(4);
    let idle_commands = core.engine.replace_commands(commands);
    let responder = thread::spawn(move || {
        let AudioCommand::StopAndSnapshot(reply) = receive.recv_blocking().unwrap().command else {
            panic!("selection must retire the previous playback");
        };
        reply
            .send(audio::AudioSnapshot {
                generation,
                position_seconds: 2.01,
                listened_seconds: 2.01,
            })
            .unwrap();
    });

    core.start_with_status(2, QueueHistory::Record, PlaybackStatus::Stopped)
        .unwrap();
    core.engine.replace_commands(idle_commands);
    responder.join().unwrap();
    assert_eq!(play_count(&core, 1), 1);
    assert_eq!(core.state.queue.current_id, Some(2));
    assert_eq!(core.state.queue.current_position, Some(1));
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    assert_queue_saved(&core);
    core.audio_event(AudioEvent::Progress {
        generation,
        seek_revision: 0,
        position_seconds: 10.0,
        listened_seconds: 10.0,
    })
    .unwrap();
    assert_eq!(play_count(&core, 1), 1);
}

#[test]
fn retiring_settings_failures_publish_only_current_targets_across_stop_and_replacement() {
    for (path, case) in [
        ("stop-wait", "output"),
        ("stop-drain", "eq"),
        ("replacement", "idle-eq"),
        ("stop-wait", "old-request"),
        ("stop-drain", "old-device"),
        ("replacement", "old-mix"),
        ("stop-wait", "old-generation"),
        ("replacement", "old-config"),
    ] {
        let (_directory, mut core) = fixture();
        playing(&mut core, 1);
        edit_preferences(&mut core, |config| {
            config.output_device = Some("desired-output".into());
        });
        let generation = core.transport.generation;
        let request = core.output_settings_request;
        let auto_mix = core.preferences.settings().pipewire_auto_mix;
        let mut config = core.preferences.settings().equalizer.clone();
        if case == "old-config" {
            config.enabled = !config.enabled;
        }
        let event = if matches!(case, "eq" | "idle-eq" | "old-generation" | "old-config") {
            AudioEvent::EqualizerSettingsFailed {
                generation: if case == "idle-eq" {
                    None
                } else if case == "old-generation" {
                    Some(generation.wrapping_sub(1))
                } else {
                    Some(generation)
                },
                config: Arc::new(config),
                message: "current settings failed".into(),
            }
        } else {
            AudioEvent::OutputSettingsFailed {
                request: if case == "old-request" {
                    request.wrapping_sub(1)
                } else {
                    request
                },
                device: Some(
                    if case == "old-device" {
                        "obsolete-output"
                    } else {
                        "desired-output"
                    }
                    .into(),
                ),
                auto_mix: if case == "old-mix" {
                    !auto_mix
                } else {
                    auto_mix
                },
                message: "current settings failed".into(),
            }
        };
        core.state.system.last_error = Some("previous error".into());
        let (sender, events) = async_channel::bounded(4);
        core.engine.events = Some(events);
        sender.try_send(event).unwrap();
        // Retirement must never give these terminal events ordinary dispatch:
        // that would recursively stop or navigate to the next queue entry.
        sender
            .try_send(AudioEvent::Ended {
                generation,
                completed_duration: None,
                bitrate_bps: None,
            })
            .unwrap();
        sender
            .try_send(AudioEvent::Failed {
                generation,
                kind: audio::AudioFailureKind::Source,
                message: "retired playback failure".into(),
            })
            .unwrap();
        let snapshot = audio::AudioSnapshot {
            generation,
            position_seconds: 0.0,
            listened_seconds: 0.0,
        };
        if path == "stop-drain" {
            // The acknowledgement is already received; queued events belong
            // to finish_playback's post-reply drain, before generation fencing.
            core.finish_playback(Ok(Some(snapshot)), Ok(())).unwrap();
        } else {
            let (commands, receive) = async_channel::bounded(1);
            let idle_commands = core.engine.replace_commands(commands);
            let worker = thread::spawn(move || {
                let command = receive.recv_blocking().unwrap().command;
                match command {
                    AudioCommand::StopAndSnapshot(reply) => {
                        let _ = reply.send(snapshot);
                    }
                    _ => panic!("expected one stop request"),
                }
                idle_commands
            });
            if path == "stop-wait" {
                core.command(Command::Stop).unwrap();
            } else {
                let replacement = core.prepare_source_replacement().unwrap();
                assert_eq!(replacement.generation, generation.wrapping_add(1));
            }
            core.engine.replace_commands(worker.join().unwrap());
        }
        core.publish();
        let state = core.shared.read();
        assert_eq!(
            state.system.last_error.as_deref(),
            Some(if matches!(case, "output" | "eq" | "idle-eq") {
                "current settings failed"
            } else {
                "previous error"
            }),
            "{path}: {case}",
        );
        assert_eq!(state.queue.current_id, Some(1), "{path}: {case}");
        assert_eq!(
            state.playback.status,
            if path == "replacement" {
                PlaybackStatus::Playing
            } else {
                PlaybackStatus::Stopped
            }
        );
        assert_eq!(
            core.transport.generation,
            if path == "replacement" {
                generation
            } else {
                generation.wrapping_add(1)
            }
        );
    }
}

#[test]
fn stop_ack_records_queued_start_and_snapshot_without_terminal_navigation() {
    for (heard, expected) in [(2.0, 0), (2.01, 1)] {
        let (_directory, mut core) = fixture();
        pending(&mut core, 1);
        let generation = core.transport.generation;
        let (sender, events) = async_channel::bounded(8);
        core.engine.events = Some(events);
        sender.try_send(started_event(&core, Some(10.0))).unwrap();
        sender.try_send(started_event(&core, Some(10.0))).unwrap();
        sender
            .try_send(AudioEvent::Progress {
                generation,
                seek_revision: 0,
                position_seconds: 9.0,
                listened_seconds: 2.0,
            })
            .unwrap();
        sender
            .try_send(AudioEvent::Progress {
                generation: generation - 1,
                seek_revision: 0,
                position_seconds: 10.0,
                listened_seconds: 10.0,
            })
            .unwrap();
        sender
            .try_send(AudioEvent::Ended {
                generation,
                completed_duration: None,
                bitrate_bps: None,
            })
            .unwrap();
        sender
            .try_send(AudioEvent::Failed {
                generation,
                kind: audio::AudioFailureKind::Source,
                message: "Retired failure".into(),
            })
            .unwrap();
        sender
            .try_send(AudioEvent::DecoderStopped {
                snapshot: audio::AudioSnapshot {
                    generation,
                    ..Default::default()
                },
            })
            .unwrap();
        core.finish_playback(
            Ok(Some(rivu_audio::AudioSnapshot {
                generation,
                position_seconds: heard,
                listened_seconds: heard,
            })),
            Ok(()),
        )
        .unwrap();
        assert_eq!(play_count(&core, 1), expected);
        assert_eq!(core.store.history(200).unwrap().len(), 1);
        assert_eq!(core.store.history(200).unwrap()[0].track_id, 1);
        assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
        assert_eq!(core.state.queue.current_id, Some(1));
        assert_eq!(core.state.playback.position, 0.0);
        assert!(core.state.system.last_error.is_none());
        assert_eq!(core.transport.generation, generation.wrapping_add(1));
        assert!(core.transport.session.is_none());
    }
}

#[test]
fn queued_start_with_failed_history_still_counts_confirmed_audio() {
    let (directory, mut core) = fixture_with_database(Some(10.0));
    pending(&mut core, 1);
    let generation = core.transport.generation;
    let (sender, events) = async_channel::bounded(4);
    core.engine.events = Some(events);
    sender.try_send(started_event(&core, Some(10.0))).unwrap();
    sender
        .try_send(AudioEvent::Progress {
            generation,
            seek_revision: 0,
            position_seconds: 10.0,
            listened_seconds: 10.0,
        })
        .unwrap();
    sender
        .try_send(AudioEvent::Ended {
            generation,
            completed_duration: None,
            bitrate_bps: None,
        })
        .unwrap();
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection.execute_batch("CREATE TRIGGER reject_start_activity BEFORE UPDATE OF last_played ON tracks BEGIN SELECT RAISE(ABORT,'activity rejected'); END;").unwrap();
    assert!(
        core.finish_playback(
            Ok(Some(rivu_audio::AudioSnapshot {
                generation,
                position_seconds: 10.0,
                listened_seconds: 10.0
            })),
            Ok(())
        )
        .is_ok()
    );
    assert_eq!(core.transport.generation, generation.wrapping_add(1));
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    assert_eq!(
        core.state.playback.stopped_source_generation,
        Some(generation)
    );
    assert!(core.transport.session.is_none());
    while let Ok(event) = core.engine.events.as_mut().unwrap().try_recv() {
        core.audio_event(event).unwrap();
    }
    assert!(core.store.history(200).unwrap().is_empty());
    assert_eq!(play_count(&core, 1), 1);
}

#[test]
fn stale_events_cannot_count_or_stop_new_playback() {
    let (_directory, mut core) = fixture();
    playing(&mut core, 1);
    let generation = core.transport.generation;
    core.stop().unwrap();
    playing(&mut core, 2);
    core.audio_event(AudioEvent::Progress {
        generation,
        seek_revision: 0,
        position_seconds: 10.0,
        listened_seconds: 10.0,
    })
    .unwrap();
    core.audio_event(AudioEvent::Ended {
        generation,
        completed_duration: None,
        bitrate_bps: None,
    })
    .unwrap();
    core.audio_event(AudioEvent::Failed {
        generation,
        kind: audio::AudioFailureKind::Source,
        message: "Old failure".into(),
    })
    .unwrap();
    assert_eq!(core.state.playback.status, PlaybackStatus::Playing);
    assert_eq!(core.state.playback.position, 0.0);
    assert!(core.state.system.last_error.is_none());
    assert_eq!(play_count(&core, 1), 0);
    assert_eq!(play_count(&core, 2), 0);
    progress(&mut core, 3.0, 3.0);
    assert_eq!(play_count(&core, 2), 1);
}

#[test]
fn started_uses_valid_decoder_duration_or_keeps_known_metadata_duration() {
    for duration in [
        None,
        Some(f64::NAN),
        Some(0.0),
        Some(f64::INFINITY),
        Some(5.0),
    ] {
        let (_directory, mut core) = fixture();
        pending(&mut core, 1);
        started(&mut core, duration).unwrap();
        let expected_duration = if duration == Some(5.0) { 5.0 } else { 10.0 };
        assert_eq!(core.state.playback.duration, Some(expected_duration));
        let boundary = expected_duration * 20.0 / 100.0;
        progress(&mut core, expected_duration, boundary);
        assert_eq!(play_count(&core, 1), 0);
        progress(&mut core, expected_duration, boundary + 0.000_001);
        assert_eq!(play_count(&core, 1), 1);
    }
}

#[test]
fn rejected_recent_update_preserves_playback_and_can_be_deleted() {
    let (directory, mut core) = fixture_with_database(Some(10.0));
    pending(&mut core, 1);
    let stale = core.state.current_track.clone();
    core.edit_track(1, Some("Before start".into()), None, None, None, None)
        .unwrap();
    core.set_favorite(&[1], true).unwrap();
    core.set_play_count(1, 4).unwrap();
    core.state.current_track = stale;
    core.projections.current_track = true;
    let generation = core.transport.generation;
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection.execute_batch("CREATE TRIGGER reject_start_activity BEFORE UPDATE OF last_played ON tracks BEGIN SELECT RAISE(ABORT,'activity rejected'); END;").unwrap();
    started(&mut core, Some(10.0)).unwrap();
    assert_eq!(core.state.playback.status, PlaybackStatus::Playing);
    assert_eq!(core.transport.generation, generation);
    assert_eq!(core.state.library.history[0].track_id, 1);
    let entry = &core.state.library.history[0];
    assert_eq!(
        (entry.title.as_str(), entry.favorite, entry.play_count),
        ("Before start", true, 4)
    );
    assert!(core.state.system.last_error.is_some());
    assert!(core.store.history(200).unwrap().is_empty());
    assert_eq!(play_count(&core, 1), 4);
    core.edit_track(1, Some("New title".into()), None, None, None, None)
        .unwrap();
    assert_eq!(core.state.library.history[0].title, "New title");
    connection
        .execute("UPDATE tracks SET title=x'ff' WHERE id=1", [])
        .unwrap();
    core.store.invalidate_caches();
    assert!(
        core.replace_history(core.store.history(MAX_QUERY_ROWS).unwrap())
            .is_err()
    );
    assert_eq!(core.state.library.history[0].title, "New title");
    assert!(core.transport.history_pending);
    connection
        .execute("UPDATE tracks SET title='Recovered title' WHERE id=1", [])
        .unwrap();
    core.flush_deferred_playback().unwrap();
    assert_eq!(core.state.library.history[0].title, "Recovered title");
    assert!(!core.transport.history_pending);
    core.remove_history(vec![1]).unwrap();
    assert!(core.state.system.last_error.is_none());
    connection
        .execute_batch("DROP TRIGGER reject_start_activity")
        .unwrap();
    core.flush_deferred_playback().unwrap();
    assert!(core.state.library.history.is_empty());
    assert!(core.store.history(200).unwrap().is_empty());
}

#[test]
fn stale_completed_duration_cannot_resolve_new_generation() {
    let (_directory, mut core) = fixture_with_database(None);
    pending(&mut core, 1);
    started(&mut core, None).unwrap();
    progress(&mut core, 10.0, 8.0);
    let generation = core.transport.generation.wrapping_sub(1);
    core.audio_event(AudioEvent::Ended {
        generation,
        completed_duration: Some(10.0),
        bitrate_bps: None,
    })
    .unwrap();
    assert_eq!(core.state.playback.duration, None);
    assert_eq!(play_count(&core, 1), 0);
}

#[test]
fn unknown_duration_waits_for_complete_traversal_eof() {
    for (heard, expected) in [(2.0, 0), (2.01, 1), (8.0, 1)] {
        let (_directory, mut core) = fixture_with_database(None);
        pending(&mut core, 1);
        started(&mut core, None).unwrap();
        progress(&mut core, 10.0, heard);
        assert_eq!(play_count(&core, 1), 0);
        let generation = core.transport.generation;
        assert!(
            core.audio_event(AudioEvent::Ended {
                generation,
                completed_duration: Some(10.0),
                bitrate_bps: None
            })
            .is_err()
        );
        assert_eq!(play_count(&core, 1), expected);
        assert_eq!(core.state.playback.duration, None);
        assert_eq!(core.state.current_track().unwrap().id, 2);
        assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    }
}

#[test]
fn natural_eof_never_infers_duration_from_final_snapshot() {
    let (_directory, mut core) = fixture_with_database(None);
    pending(&mut core, 1);
    started(&mut core, None).unwrap();
    progress(&mut core, 1.0, 1.0);
    let generation = core.transport.generation;
    core.finish_playback(
        Ok(Some(audio::AudioSnapshot {
            generation,
            position_seconds: 10.0,
            listened_seconds: 1.5,
        })),
        Ok(()),
    )
    .unwrap();
    assert_eq!(core.state.playback.duration, None);
    assert_eq!(play_count(&core, 1), 0);
    assert_eq!(core.state.playback.position, 0.0);
    assert!(core.transport.session.is_none());
}

#[test]
fn invalid_completed_duration_cannot_resolve_unknown_duration() {
    for duration in [
        None,
        Some(0.0),
        Some(-1.0),
        Some(f64::NAN),
        Some(f64::INFINITY),
    ] {
        let (_directory, mut core) = fixture_with_database(None);
        pending(&mut core, 1);
        started(&mut core, None).unwrap();
        progress(&mut core, 100.0, 3.0);
        let generation = core.transport.generation;
        core.retiring_audio_event(
            generation,
            AudioEvent::Ended {
                generation,
                completed_duration: duration,
                bitrate_bps: None,
            },
        )
        .unwrap();
        core.stop().unwrap();
        assert_eq!(core.state.playback.duration, None);
        assert_eq!(play_count(&core, 1), 0);
    }
}

#[test]
fn completed_duration_preserves_known_duration() {
    let (_directory, mut core) = fixture();
    playing(&mut core, 1);
    progress(&mut core, 100.0, 1.0);
    let generation = core.transport.generation;
    core.retiring_audio_event(
        generation,
        AudioEvent::Ended {
            generation,
            completed_duration: Some(2.0),
            bitrate_bps: None,
        },
    )
    .unwrap();
    core.stop().unwrap();
    assert_eq!(core.state.playback.duration, Some(10.0));
    assert_eq!(play_count(&core, 1), 0);
}

#[test]
fn unknown_duration_never_uses_seek_targets_heard_time_or_manual_stop() {
    let (_directory, mut core) = fixture_with_database(None);
    pending(&mut core, 1);
    started(&mut core, None).unwrap();
    core.command(Command::Seek { seconds: 10.0 }).unwrap();
    progress(&mut core, f64::NAN, 8.0);
    let generation = core.transport.generation;
    assert!(
        core.audio_event(AudioEvent::Ended {
            generation,
            completed_duration: None,
            bitrate_bps: None
        })
        .is_err()
    );
    assert_eq!(play_count(&core, 1), 0);
    assert_eq!(core.state.playback.duration, None);

    pending(&mut core, 1);
    started(&mut core, None).unwrap();
    progress(&mut core, 10.0, 8.0);
    core.stop().unwrap();
    assert_eq!(play_count(&core, 1), 0);
}

#[test]
fn stopped_decoder_snapshot_counts_once_and_fences_late_events() {
    let (_directory, mut core) = fixture();
    playing(&mut core, 1);
    progress(&mut core, 2.0, 2.0);
    let generation = core.transport.generation;
    let snapshot = audio::AudioSnapshot {
        generation,
        position_seconds: 2.01,
        listened_seconds: 2.01,
    };
    core.audio_event(AudioEvent::DecoderStopped { snapshot })
        .unwrap();
    core.audio_event(AudioEvent::Progress {
        generation,
        seek_revision: 0,
        position_seconds: 10.0,
        listened_seconds: 10.0,
    })
    .unwrap();
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    assert_eq!(core.state.playback.position, 0.0);
    assert!(core.transport.session.is_none());
    assert_eq!(play_count(&core, 1), 1);
    assert_eq!(
        core.state.playback.stopped_source_generation,
        Some(generation)
    );
    core.audio_event(AudioEvent::DecoderStopped { snapshot })
        .unwrap();
    assert_eq!(play_count(&core, 1), 1);
    playing(&mut core, 2);
    progress(&mut core, 1.0, 1.0);
    let current_generation = core.transport.generation;
    let revision = core.state.playback.seek_revision;
    core.audio_event(AudioEvent::DecoderStopped { snapshot })
        .unwrap();
    assert_eq!(core.transport.generation, current_generation);
    assert_eq!(core.transport.session.as_ref().unwrap().loaded_track.id, 2);
    assert_eq!(core.state.playback.seek_revision, revision);
    assert_eq!(core.state.playback.status, PlaybackStatus::Playing);
    assert_eq!(core.state.playback.position, 1.0);
    assert_eq!(play_count(&core, 1), 1);
    assert_eq!(play_count(&core, 2), 0);
}

#[test]
fn completed_duration_count_failure_still_retires_and_retries_once() {
    let (directory, mut core) = fixture_with_database(None);
    pending(&mut core, 1);
    started(&mut core, None).unwrap();
    progress(&mut core, 100.0, 3.0);
    let generation = core.transport.generation;
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection.execute_batch("CREATE TRIGGER reject_eof_count BEFORE UPDATE OF play_count ON tracks WHEN NEW.play_count != OLD.play_count BEGIN SELECT RAISE(ABORT,'count rejected'); END;").unwrap();
    assert!(
        core.audio_event(AudioEvent::Ended {
            generation,
            completed_duration: Some(10.0),
            bitrate_bps: None,
        })
        .is_err()
    );
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    assert!(core.transport.session.is_none());
    assert!(core.transport.retired.is_some());
    assert_ne!(core.transport.generation, generation);
    assert_eq!(core.state.playback.duration, Some(10.0));
    assert_eq!(play_count(&core, 1), 0);
    connection
        .execute_batch("DROP TRIGGER reject_eof_count;")
        .unwrap();
    core.flush_deferred_playback().unwrap();
    core.flush_deferred_playback().unwrap();
    assert_eq!(play_count(&core, 1), 1);
    assert!(core.transport.retired.is_none());
}

#[test]
fn count_save_failure_still_stops_and_preserves_audio_error() {
    let (_directory, mut core) = fixture();
    playing(&mut core, 1);
    let playback = core.transport.session.as_mut().unwrap();
    Arc::make_mut(&mut playback.loaded_track).id = i64::MAX;
    playback.heard = 3.0;
    let generation = core.transport.generation;
    let error = core
        .audio_event(AudioEvent::Failed {
            generation,
            kind: audio::AudioFailureKind::Source,
            message: "Decoder failed".into(),
        })
        .unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("Decoder failed"));
    assert!(message.contains("does not exist"));
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    assert_ne!(core.transport.generation, generation);
}

#[test]
fn duplicate_queue_entries_count_as_separate_plays_but_share_recent_history() {
    let (_directory, mut core) = fixture();
    playing(&mut core, 2);
    progress(&mut core, 3.0, 3.0);
    assert_eq!(play_count(&core, 2), 1);
    core.stop().unwrap();
    playing(&mut core, 3);
    progress(&mut core, 3.0, 3.0);
    progress(&mut core, 8.0, 8.0);
    assert_eq!(play_count(&core, 2), 2);
    let history = core.store.history(200).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].track_id, 2);
    assert_eq!(
        core.store.queue_track_id(2).unwrap(),
        core.store.queue_track_id(3).unwrap()
    );
    assert_ne!(
        core.store.queue_id_at(1).unwrap().unwrap(),
        core.store.queue_id_at(2).unwrap().unwrap()
    );
}

#[test]
fn started_history_failure_keeps_admitted_playback_and_recovers_without_activity_replay() {
    let (directory, mut core) = fixture_with_database(Some(10.0));
    pending(&mut core, 1);
    core.transport.session.as_mut().unwrap().paused_at = Some(17);
    core.transport.history_pending = true;
    let generation = core.transport.generation;
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection.execute_batch("CREATE TRIGGER reject_start_projection AFTER UPDATE OF last_played ON tracks WHEN NEW.id=1 BEGIN UPDATE tracks SET last_played='unreadable' WHERE id=4; END;").unwrap();
    started(&mut core, Some(10.0)).unwrap();
    assert_eq!(core.transport.generation, generation);
    assert_eq!(core.state.playback.status, PlaybackStatus::Playing);
    assert!(core.transport.session.as_ref().unwrap().started);
    assert!(core.transport.retired.is_none());
    assert!(core.transport.history_pending);
    assert!(core.state.system.last_error.is_some());
    assert_eq!(core.state.library.history[0].played_at, 17);
    assert_eq!(core.store.track(1).unwrap().unwrap().last_played, Some(17));
    progress(&mut core, 3.0, 3.0);
    assert_eq!(play_count(&core, 1), 1);
    connection
        .execute_batch(
            "DROP TRIGGER reject_start_projection;
         UPDATE tracks SET last_played=NULL WHERE id=4;
         UPDATE tracks SET last_played=19 WHERE id=1;
         CREATE TRIGGER reject_replayed_activity BEFORE UPDATE OF last_played ON tracks
         WHEN NEW.id=1 BEGIN SELECT RAISE(ABORT,'activity replayed'); END;",
        )
        .unwrap();
    core.flush_deferred_playback().unwrap();
    assert!(!core.transport.history_pending);
    assert_eq!(core.state.library.history[0].played_at, 19);
    assert_eq!(core.state.library.history[0].play_count, 1);
    let stored_activity: i64 = connection
        .query_row("SELECT last_played FROM tracks WHERE id=1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(stored_activity, 19);
    assert_eq!(core.state.playback.status, PlaybackStatus::Playing);
}

#[test]
fn started_activity_keeps_the_already_published_history_page() {
    let (_directory, mut core) = fixture_with_database(Some(10.0));
    pending(&mut core, 1);
    core.transport.session.as_mut().unwrap().paused_at = Some(17);
    started(&mut core, Some(10.0)).unwrap();
    assert_eq!(core.store.track(1).unwrap().unwrap().last_played, Some(17));
    assert_eq!(core.state.library.history[0].played_at, 17);
    assert!(Arc::ptr_eq(
        &core.state.library.history,
        &core.shared.read().library.history,
    ));
}

#[test]
fn recent_track_moving_back_only_backfills_when_it_leaves_the_page() {
    check_history_cutoff(29, true);
    check_history_cutoff(20, false);
    check_history_cutoff(17, false);
}

fn check_history_cutoff(played_at: i64, remains_visible: bool) {
    let (directory, mut core) = fixture_with_database(Some(10.0));
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?1)
         INSERT INTO tracks(path,last_played) SELECT '/history-test/'||i,20 FROM n",
            [MAX_QUERY_ROWS as i64],
        )
        .unwrap();
    core.store.mark_played(1, 30).unwrap();
    core.replace_history(core.store.history(MAX_QUERY_ROWS).unwrap())
        .unwrap();
    assert_eq!(core.state.library.history[0].track_id, 1);
    pending(&mut core, 1);
    core.transport.session.as_mut().unwrap().paused_at = Some(played_at);
    started(&mut core, Some(10.0)).unwrap();
    assert_eq!(core.state.library.history.len(), MAX_QUERY_ROWS);
    assert_eq!(
        core.state
            .library
            .history
            .iter()
            .any(|entry| entry.track_id == 1),
        remains_visible,
    );
    assert_eq!(
        Arc::ptr_eq(
            &core.state.library.history,
            &core.shared.read().library.history
        ),
        remains_visible,
    );
    assert!(
        core.state
            .library
            .history
            .iter()
            .all(|entry| entry.played_at == if entry.track_id == 1 { played_at } else { 20 })
    );
}

#[test]
fn unchanged_activity_skips_history_but_failed_real_refresh_retries() {
    let (directory, mut core) = fixture_with_database(Some(10.0));
    pending(&mut core, 1);
    core.transport.session.as_mut().unwrap().paused_at = Some(10);
    core.store.mark_played(1, 10).unwrap();
    core.replace_history(core.store.history(MAX_QUERY_ROWS).unwrap())
        .unwrap();
    let history = Arc::clone(&core.state.library.history);
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    // An unrelated unreadable history row proves no history SELECT occurs on
    // either the immediate or deferred no-op activity path.
    connection
        .execute("UPDATE tracks SET last_played='unreadable' WHERE id=4", [])
        .unwrap();
    started(&mut core, Some(10.0)).unwrap();
    assert!(Arc::ptr_eq(&history, &core.state.library.history));
    core.transport.write_deferred = true;
    core.flush_deferred_playback().unwrap();
    assert!(Arc::ptr_eq(&history, &core.state.library.history));
    assert!(!core.transport.history_pending);

    core.queue_history_time(1, 11);
    core.transport.write_deferred = true;
    core.flush_deferred_playback().unwrap();
    assert_eq!(core.store.track(1).unwrap().unwrap().last_played, Some(11));
    assert!(core.transport.history_pending);
    assert!(Arc::ptr_eq(&history, &core.state.library.history));
    connection
        .execute_batch(
            "UPDATE tracks SET last_played=NULL WHERE id=4;
             UPDATE tracks SET last_played=19 WHERE id=1;
             CREATE TRIGGER reject_replayed_activity BEFORE UPDATE OF last_played ON tracks
             WHEN NEW.id=1 BEGIN SELECT RAISE(ABORT,'activity replayed'); END;",
        )
        .unwrap();
    // Recovery reads the later authoritative activity; it must not replay the
    // already committed timestamp from this session, even as a no-op write.
    core.flush_deferred_playback().unwrap();
    assert!(!core.transport.history_pending);
    assert!(!Arc::ptr_eq(&history, &core.state.library.history));
    let stored_activity: i64 = connection
        .query_row("SELECT last_played FROM tracks WHERE id=1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(stored_activity, 19);
    assert_eq!(core.state.library.history[0].played_at, 19);
}

#[test]
fn ordinary_stop_retains_failed_statistics_without_recounting_committed_plays() {
    for failure in ["activity", "count"] {
        let (directory, mut core) = fixture_with_database(Some(10.0));
        pending(&mut core, 1);
        core.transport.session.as_mut().unwrap().paused_at = Some(16);
        started(&mut core, Some(10.0)).unwrap();
        core.transport.session.as_mut().unwrap().paused_at = Some(17);
        let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
        connection.execute_batch(match failure {
            "activity" => "CREATE TRIGGER reject_stop_activity BEFORE UPDATE OF last_played ON tracks BEGIN SELECT RAISE(FAIL,'activity unavailable'); END;",
            "count" => "CREATE TRIGGER reject_stop_count BEFORE UPDATE OF play_count ON tracks BEGIN SELECT RAISE(FAIL,'count unavailable'); END;",
            _ => unreachable!(),
        }).unwrap();
        let generation = core.transport.generation;
        assert!(
            core.finish_playback(
                Ok(Some(audio::AudioSnapshot {
                    generation,
                    position_seconds: 3.0,
                    listened_seconds: 3.0
                })),
                Ok(()),
            )
            .is_err()
                == (failure == "count")
        );
        assert_eq!(core.transport.generation, generation.wrapping_add(1));
        assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
        assert_eq!(core.state.library.history[0].played_at, 17);
        assert_eq!(
            core.state.playback.stopped_source_generation,
            Some(generation)
        );
        assert!(core.transport.session.is_none());
        assert_eq!(core.transport.retired.is_some(), failure == "count");
        assert_eq!(play_count(&core, 1), u64::from(failure != "count"));
        if failure == "count" {
            // An independent activity commit is not skipped by the count failure.
            assert_eq!(core.store.track(1).unwrap().unwrap().last_played, Some(17));
        }
        assert!(
            core.start_with_status(2, QueueHistory::Preserve, PlaybackStatus::Stopped)
                .is_err()
                == (failure == "count")
        );
        assert!(core.transport.session.is_none());
        assert_eq!(core.transport.retired.is_some(), failure == "count");
        core.command(Command::Volume { value: 0.37 }).unwrap();
        connection
            .execute_batch(match failure {
                "activity" => "DROP TRIGGER reject_stop_activity;",
                "count" => "DROP TRIGGER reject_stop_count;",
                _ => unreachable!(),
            })
            .unwrap();
        core.flush_deferred_playback().unwrap();
        assert!(core.transport.retired.is_none());
        assert!(core.transport.session.is_none());
        assert_eq!(play_count(&core, 1), 1);
        let history = core.store.history(MAX_QUERY_ROWS).unwrap();
        assert_eq!(history[0].played_at, 17);
        assert_eq!(history[0].play_count, 1);
        assert_eq!(core.state.library.history[0].played_at, 17);
        core.flush_deferred_playback().unwrap();
        assert_eq!(play_count(&core, 1), 1);
        core.start_with_status(2, QueueHistory::Preserve, PlaybackStatus::Stopped)
            .unwrap();
        assert_eq!(core.state.current_track().unwrap().id, 2);
        assert_eq!(play_count(&core, 1), 1);
    }
}

#[test]
fn history_projection_failure_releases_closed_source_and_allows_next_track() {
    for eof in [false, true] {
        let (directory, mut core) = fixture_with_database(Some(10.0));
        let _audio = recording_audio(&mut core);
        write_pcm(&directory.path().join("2.wav"));
        pending(&mut core, 1);
        core.transport.session.as_mut().unwrap().paused_at = Some(16);
        started(&mut core, Some(10.0)).unwrap();
        let history = Arc::clone(&core.state.library.history);
        let session = core.transport.session.as_mut().unwrap();
        session.paused_at = Some(17);
        session.last_heard_at = Some(17);
        session.heard = 3.0;
        core.queue_history_time(1, 17);
        let generation = core.transport.generation;
        let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
        connection.execute_batch("CREATE TRIGGER reject_stop_projection AFTER UPDATE OF last_played ON tracks WHEN NEW.id=1 BEGIN UPDATE tracks SET last_played='unreadable' WHERE id=4; END;").unwrap();
        if eof {
            core.audio_event(AudioEvent::Ended {
                generation,
                completed_duration: None,
                bitrate_bps: None,
            })
            .unwrap();
        } else {
            core.finish_playback(
                Ok(Some(audio::AudioSnapshot {
                    generation,
                    position_seconds: 3.0,
                    listened_seconds: 3.0,
                })),
                Ok(()),
            )
            .unwrap();
            assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
            assert!(core.state.system.last_error.is_some());
            core.command(Command::PlayQueue { queue_id: 2 }).unwrap();
        }
        assert!(core.transport.retired.is_none());
        assert!(core.transport.history_pending);
        if eof {
            assert!(core.state.system.last_error.is_some());
        }
        assert_eq!(core.state.library.history.len(), history.len());
        assert_eq!(core.state.library.history[0].played_at, 17);
        assert_eq!(core.state.library.history[0].play_count, 1);
        assert_eq!(core.state.playback.status, PlaybackStatus::Playing);
        assert_eq!(core.state.queue.current_id, Some(2));
        assert_eq!(core.transport.session.as_ref().unwrap().loaded_track.id, 2);
        assert_eq!(play_count(&core, 1), 1);
        assert_eq!(core.store.track(1).unwrap().unwrap().last_played, Some(17));
        connection
            .execute_batch(
                "DROP TRIGGER reject_stop_projection;
             UPDATE tracks SET last_played=NULL WHERE id=4;
             UPDATE tracks SET last_played=19 WHERE id=1;
             CREATE TRIGGER reject_replayed_activity BEFORE UPDATE OF last_played ON tracks
             WHEN NEW.id=1 BEGIN SELECT RAISE(ABORT,'activity replayed'); END;",
            )
            .unwrap();
        core.flush_deferred_playback().unwrap();
        assert!(!core.transport.history_pending);
        assert_eq!(core.state.library.history[0].track_id, 1);
        assert_eq!(core.state.library.history[0].played_at, 19);
        assert_eq!(core.state.library.history[0].play_count, 1);
        assert_eq!(play_count(&core, 1), 1);
        assert_eq!(core.state.queue.current_id, Some(2));
    }
}

#[test]
fn stop_bookkeeping_error_does_not_skip_final_confirmed_statistics() {
    let (_directory, mut core) = fixture();
    playing(&mut core, 1);
    let generation = core.transport.generation;
    let error = core
        .finish_playback(
            Ok(Some(audio::AudioSnapshot {
                generation,
                position_seconds: 3.0,
                listened_seconds: 3.0,
            })),
            Err(anyhow::anyhow!("Earlier event projection failed")),
        )
        .unwrap_err();
    assert_eq!(error.to_string(), "Earlier event projection failed");
    assert_eq!(play_count(&core, 1), 1);
    assert!(core.transport.retired.is_none());
    assert!(core.transport.session.is_none());
    assert_eq!(core.store.history(MAX_QUERY_ROWS).unwrap()[0].play_count, 1);
}

#[test]
fn stop_retains_later_progress_after_queued_start_projection_failure() {
    let (directory, mut core) = fixture_with_database(Some(10.0));
    pending(&mut core, 1);
    core.transport.history_pending = true;
    let generation = core.transport.generation;
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection
        .execute_batch("CREATE TRIGGER reject_stop_projection AFTER UPDATE OF last_played ON tracks WHEN NEW.id=1 BEGIN UPDATE tracks SET last_played='unreadable' WHERE id=4; END;")
        .unwrap();
    let (sender, events) = async_channel::bounded(4);
    core.engine.events = Some(events);
    sender.try_send(started_event(&core, Some(30.0))).unwrap();
    for heard in [3.0, 8.0] {
        sender
            .try_send(AudioEvent::Progress {
                generation,
                seek_revision: 0,
                position_seconds: heard,
                listened_seconds: heard,
            })
            .unwrap();
    }
    core.finish_playback(Ok(None), Ok(())).unwrap();
    assert!(core.transport.retired.is_none());
    assert!(core.transport.history_pending);
    assert!(core.state.system.last_error.is_some());
    assert_eq!(play_count(&core, 1), 1);
    connection
        .execute_batch(
            "DROP TRIGGER reject_stop_projection; UPDATE tracks SET last_played=NULL WHERE id=4;",
        )
        .unwrap();
    core.flush_deferred_playback().unwrap();
    assert_eq!(play_count(&core, 1), 1);
    assert_eq!(core.state.library.history[0].play_count, 1);
    assert!(core.transport.retired.is_none());
}

#[test]
fn stop_snapshot_failure_still_saves_previously_confirmed_activity() {
    let (_directory, mut core) = fixture();
    pending(&mut core, 1);
    core.transport.session.as_mut().unwrap().paused_at = Some(16);
    started(&mut core, Some(10.0)).unwrap();
    core.transport.session.as_mut().unwrap().paused_at = Some(17);
    progress(&mut core, 3.0, 3.0);
    let error = core
        .finish_playback(Err(anyhow::anyhow!("Output stop unavailable")), Ok(()))
        .unwrap_err();
    assert_eq!(error.to_string(), "Output stop unavailable");
    assert_eq!(core.store.history(MAX_QUERY_ROWS).unwrap()[0].played_at, 17);
    assert_eq!(play_count(&core, 1), 1);
    let retired = core.transport.retired.as_ref().unwrap();
    assert!(retired.stats.counted);
    assert_eq!(retired.stats.last_heard_at, Some(17));
    assert!(core.transport.session.is_none());
    assert_eq!(core.state.playback.stopped_source_generation, None);
}

#[test]
fn late_stop_snapshot_finishes_accounting_once_without_refencing_or_navigation() {
    for deferred in [false, true] {
        let (_directory, mut core) = fixture();
        pending(&mut core, 1);
        core.transport.session.as_mut().unwrap().paused_at = Some(16);
        started(&mut core, Some(10.0)).unwrap();
        progress(&mut core, 2.0, 2.0);
        let source = core.transport.generation;
        let session = core.transport.session.as_mut().unwrap();
        session.paused_at = Some(17);
        session.last_heard_at = Some(17);
        core.queue_history_time(1, 17);
        assert!(
            core.finish_playback(Err(anyhow::anyhow!("stop deadline")), Ok(()))
                .is_err()
        );
        let generation = core.transport.generation;
        let revision = core.state.playback.seek_revision;
        assert_eq!(play_count(&core, 1), 0);
        assert_eq!(
            core.transport.retired.as_ref().unwrap().pending_close,
            Some(source)
        );
        // An unrelated successful idle response cannot settle the old source.
        core.finish_playback(
            Ok(Some(audio::AudioSnapshot {
                generation,
                position_seconds: 90.0,
                listened_seconds: 90.0,
            })),
            Ok(()),
        )
        .unwrap();
        assert!(core.transport.retired.is_some());
        if deferred {
            core.database_unavailable = true;
        }
        let snapshot = audio::AudioSnapshot {
            generation: source,
            position_seconds: 2.01,
            listened_seconds: 2.01,
        };
        for _ in 0..2 {
            core.audio_event(AudioEvent::DecoderStopped { snapshot })
                .unwrap();
        }
        if deferred {
            assert_eq!(play_count(&core, 1), 0);
            core.database_unavailable = false;
            core.flush_deferred_playback().unwrap();
        }
        assert_eq!(play_count(&core, 1), 1);
        assert_eq!(core.store.history(MAX_QUERY_ROWS).unwrap()[0].played_at, 17);
        assert!(core.transport.retired.is_none());
        assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
        assert_eq!(core.state.playback.position, 0.0);
        assert_eq!(core.transport.generation, generation);
        assert_eq!(core.state.playback.seek_revision, revision);
        assert_eq!(core.state.playback.stopped_source_generation, Some(source));
        assert_eq!(core.state.queue.current_id, Some(1));
        playing(&mut core, 2);
        let newer = core.transport.generation;
        core.audio_event(AudioEvent::DecoderStopped { snapshot })
            .unwrap();
        assert_eq!(core.transport.generation, newer);
        assert_eq!(core.state.playback.status, PlaybackStatus::Playing);
        assert_eq!(play_count(&core, 1), 1);
        assert_eq!(play_count(&core, 2), 0);
    }
}

#[test]
fn late_started_and_progress_belong_to_the_unsettled_retired_source_only() {
    let (_directory, mut core) = fixture();
    pending(&mut core, 1);
    core.transport.session.as_mut().unwrap().paused_at = Some(16);
    let source = core.transport.generation;
    let started = started_event(&core, Some(10.0));
    let duplicate_started = started_event(&core, Some(10.0));
    assert!(
        core.finish_playback(Err(anyhow::anyhow!("stop deadline")), Ok(()))
            .is_err()
    );
    core.audio_event(started).unwrap();
    core.transport.retired.as_mut().unwrap().stats.paused_at = Some(17);
    core.audio_event(AudioEvent::Progress {
        generation: source,
        seek_revision: 0,
        position_seconds: 2.01,
        listened_seconds: 2.01,
    })
    .unwrap();
    core.audio_event(duplicate_started).unwrap();
    assert_eq!(core.state.playback.position, 0.0);
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    assert_eq!(play_count(&core, 1), 0);
    assert_eq!(core.store.history(MAX_QUERY_ROWS).unwrap()[0].played_at, 16);
    // A repeated Stop can also return the cached final snapshot of the old source.
    core.finish_playback(
        Ok(Some(audio::AudioSnapshot {
            generation: source,
            position_seconds: 2.01,
            listened_seconds: 2.01,
        })),
        Ok(()),
    )
    .unwrap();
    assert_eq!(play_count(&core, 1), 1);
    assert!(core.transport.retired.is_none());
    assert_eq!(core.state.library.history[0].played_at, 17);
}

#[test]
fn play_count_uses_session_duration_not_the_presentation_snapshot() {
    let (_directory, mut core) = fixture();
    playing(&mut core, 1);
    // The presentation is not the authority for this source's threshold.
    core.state.playback.duration = Some(1000.0);
    progress(&mut core, 3.0, 3.0);
    assert_eq!(play_count(&core, 1), 1);
    assert_eq!(
        core.transport.session.as_ref().unwrap().duration,
        Some(10.0)
    );
    assert_eq!(core.state.playback.duration, Some(1000.0));
}

#[test]
fn retired_duration_and_pending_bitrate_settle_without_republishing_transport() {
    let (_directory, mut core) = fixture_with_database(None);
    precision_pending(&mut core);
    let source = core.transport.generation;
    let mut start = started_event(&core, Some(20.0));
    if let AudioEvent::Started { info, .. } = &mut start {
        info.bitrate_bps = Some(64_000);
    }
    assert!(
        core.finish_playback(Err(anyhow::anyhow!("stop deadline")), Ok(()))
            .is_err()
    );
    let generation = core.transport.generation;
    let seek_revision = core.state.playback.seek_revision;
    let queue_id = core.state.queue.current_id;
    core.database_unavailable = true;
    core.audio_event(start).unwrap();
    core.audio_event(AudioEvent::Progress {
        generation: source,
        seek_revision: 0,
        position_seconds: 19.0,
        listened_seconds: 4.0,
    })
    .unwrap();
    core.audio_event(AudioEvent::Ended {
        generation: source,
        completed_duration: Some(10.0),
        bitrate_bps: Some(192_000),
    })
    .unwrap();
    let retired = core.transport.retired.as_ref().unwrap();
    assert_eq!(retired.stats.duration, Some(20.0));
    assert_eq!(retired.stats.pending_bitrate, Some((192_000, true)));
    assert!(core.transport.session.is_none());
    assert_eq!(play_count(&core, 1), 0);
    assert_eq!(core.state.playback.duration, None);
    core.audio_event(AudioEvent::DecoderStopped {
        snapshot: audio::AudioSnapshot {
            generation: source,
            position_seconds: 19.01,
            listened_seconds: 4.01,
        },
    })
    .unwrap();
    core.database_unavailable = false;
    core.flush_deferred_playback().unwrap();
    assert_eq!(play_count(&core, 1), 1);
    let stored = core.store.track(1).unwrap().unwrap();
    assert_eq!(stored.bitrate_bps, Some(192_000));
    assert!(stored.bitrate_exact);
    assert!(core.transport.retired.is_none());
    assert!(core.transport.session.is_none());
    assert_eq!(core.state.playback.duration, None);
    assert_eq!(core.state.playback.position, 0.0);
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    assert_eq!(core.transport.generation, generation);
    assert_eq!(core.state.playback.seek_revision, seek_revision);
    assert_eq!(core.state.queue.current_id, queue_id);
}
