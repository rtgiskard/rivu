use super::collection_authority::{from_playlist, to_playlist, transfer};
use super::*;
use rivu_protocol::model::{Page, PlaylistEntryRow};

pub(super) fn playlist_with_tracks(name: &str, track_ids: Vec<i64>) -> Command {
    Command::CreatePlaylistWithTracks {
        name: name.into(),
        track_ids,
    }
}

pub(super) fn append_tracks(playlist_id: i64, track_ids: Vec<i64>) -> Command {
    Command::AddPlaylist {
        playlist_id,
        track_ids,
    }
}

fn insert_tracks(
    playlist_id: i64,
    track_ids: Vec<i64>,
    index: usize,
    expected_revision: u64,
) -> Command {
    Command::InsertPlaylist {
        playlist_id,
        track_ids,
        index,
        expected_revision,
    }
}

pub(super) fn move_entries_before(
    playlist_id: i64,
    entry_ids: Vec<i64>,
    before_entry_id: Option<i64>,
    expected_revision: u64,
) -> Command {
    Command::MovePlaylistEntries {
        playlist_id,
        entry_ids,
        before_entry_id,
        after: false,
        expected_revision,
    }
}

fn remove_entries(playlist_id: i64, entry_ids: Vec<i64>, expected_revision: u64) -> Command {
    Command::RemovePlaylistEntries {
        playlist_id,
        entry_ids,
        expected_revision,
    }
}

pub(super) fn playlist_page(core: &Core, playlist_id: i64, limit: usize) -> Page<PlaylistEntryRow> {
    core.store
        .playlist_entries_page(playlist_id, None, 0, limit)
        .unwrap()
}

pub(super) fn playlist_entry_id(core: &Core, playlist_id: i64, offset: usize) -> i64 {
    core.store
        .playlist_entries_page(playlist_id, None, offset, 1)
        .unwrap()
        .rows[0]
        .id
}

#[test]
fn playlist_catalog_moves_change_only_catalog_order_and_its_revision() {
    let (_directory, mut core) = fixture();
    for (name, track_ids) in [
        ("zebra", vec![1, 2, 1]),
        ("alpha", vec![2, 3]),
        ("middle", vec![4]),
    ] {
        core.command(playlist_with_tracks(name, track_ids)).unwrap();
    }
    pending(&mut core, 3);
    core.transport.record_history(3);
    let audio = recording_audio(&mut core);
    core.publish();
    let initial = core.state.clone();
    let queue = queue_entries(&core);
    let summary = Query::PlaylistSummary { playlist_id: 2 };
    let mut previous = core.query_response(&summary).revisions;
    let contents: Vec<_> = (1..=3)
        .map(|playlist_id| playlist_page(&core, playlist_id, 20))
        .collect();
    let entry_queries: Vec<_> = (1..=3)
        .map(|playlist_id| Query::PlaylistEntryBatch {
            query: None,
            playlist_id,
            after: None,
            limit: 1,
            expected: Some(core.state.playlist_query_revisions(playlist_id)),
        })
        .collect();
    for (playlist_id, before_playlist_id, after, order) in [
        (3, Some(1), false, [3, 1, 2]),
        (3, Some(2), true, [1, 2, 3]),
        (1, None, false, [2, 3, 1]),
    ] {
        let before = core.state.query_revisions();
        let sections = core.state.revisions;
        core.command(Command::MovePlaylist {
            playlist_id,
            before_playlist_id,
            after,
            expected_revision: before.playlist,
        })
        .unwrap();
        core.publish();
        let mut expected = before;
        expected.playlist = expected.playlist.wrapping_add(1);
        assert_eq!(core.state.query_revisions(), expected);
        assert_eq!(
            core.state.revisions.changed_since(sections),
            StateSections {
                library: true,
                ..StateSections::default()
            }
        );
        assert_eq!(
            core.store
                .playlist_summary_page(None, 0, 20)
                .unwrap()
                .rows
                .iter()
                .map(|playlist| playlist.id)
                .collect::<Vec<_>>(),
            order
        );
        let response = core.query_response(&summary);
        assert_ne!(summary.stamp(previous), summary.stamp(response.revisions));
        previous = response.revisions;
        let ViewResponse::PlaylistSummary(Some(row)) = response.result.unwrap() else {
            panic!("expected summary for playlist 2");
        };
        assert_eq!(
            (row.id, row.name.as_str(), row.entry_count),
            (2, "alpha", 2)
        );
        assert_eq!(core.state.library.playlist_total, 3);
        assert!(Arc::ptr_eq(
            &initial.library.playlist_entry_revisions,
            &core.state.library.playlist_entry_revisions
        ));
        assert!(Arc::ptr_eq(
            &initial.library.metadata_revisions,
            &core.state.library.metadata_revisions
        ));
        assert_eq!(core.state.queue, initial.queue);
        assert_eq!(queue_entries(&core), queue);
        assert_eq!(core.state.playback, initial.playback);
        assert_eq!(core.state.source_generation, initial.source_generation);
        assert!(Arc::ptr_eq(
            core.state.current_track.as_ref().unwrap(),
            initial.current_track.as_ref().unwrap()
        ));
        for (index, query) in entry_queries.iter().enumerate() {
            assert!(core.view(query).is_ok());
            assert_eq!(playlist_page(&core, index as i64 + 1, 20), contents[index]);
        }
        assert_eq!(
            core.view(&Query::PlaylistSummaryBatch {
                query: None,
                after: Some(1),
                limit: 1,
                expected: Some(before),
            })
            .unwrap_err(),
            QueryError::RevisionChanged
        );
    }
    assert!(recorded_audio(&audio_port(&mut core), &audio).is_empty());
    for playlist_id in [-1, 0, 4, i64::MAX] {
        assert!(matches!(
            core.view(&Query::PlaylistSummary { playlist_id }).unwrap(),
            ViewResponse::PlaylistSummary(None)
        ));
    }
}

#[test]
fn playlist_catalog_move_noops_and_invalid_identities_preserve_all_revisions() {
    let (_directory, mut core) = fixture();
    for name in ["one", "two", "three"] {
        core.command(Command::CreatePlaylist { name: name.into() })
            .unwrap();
    }
    core.publish();
    let baseline = core.state.query_revisions();
    let sections = core.state.revisions;
    let summaries = core.store.playlist_summary_page(None, 0, 20).unwrap();
    for (playlist_id, anchor, after, valid) in [
        (2, Some(2), false, true),
        (2, Some(2), true, true),
        (1, Some(2), false, true),
        (2, Some(1), true, true),
        (3, None, false, true),
        (3, None, true, true),
        (0, None, false, false),
        (i64::MAX, None, false, false),
        (1, Some(0), false, false),
        (1, Some(i64::MAX), false, false),
    ] {
        let result = core.command(Command::MovePlaylist {
            playlist_id,
            before_playlist_id: anchor,
            after,
            expected_revision: baseline.playlist,
        });
        assert_eq!(
            result.is_ok(),
            valid,
            "move {playlist_id} relative to {anchor:?}"
        );
        core.publish();
        assert_eq!(core.state.query_revisions(), baseline);
        assert_eq!(core.state.revisions, sections);
    }
    assert_eq!(
        core.store.playlist_summary_page(None, 0, 20).unwrap(),
        summaries
    );
}

#[test]
fn playlist_catalog_moves_reject_stale_intents_before_noops_or_storage_validation() {
    let (_directory, mut core) = fixture();
    for name in ["one", "two"] {
        core.command(Command::CreatePlaylist { name: name.into() })
            .unwrap();
    }
    for mutation in [
        Command::RenamePlaylist {
            playlist_id: 1,
            name: "renamed".into(),
        },
        Command::CreatePlaylist {
            name: "three".into(),
        },
        Command::DeletePlaylist { playlist_id: 2 },
    ] {
        let stale = core.state.library.playlist_revision;
        core.command(mutation).unwrap();
        core.publish();
        let baseline = core.state.query_revisions();
        let sections = core.state.revisions;
        let summaries = core.store.playlist_summary_page(None, 0, 20).unwrap();
        for (playlist_id, before_playlist_id) in
            [(1, None), (1, Some(1)), (2, Some(1)), (i64::MAX, Some(0))]
        {
            let error = core
                .command(Command::MovePlaylist {
                    playlist_id,
                    before_playlist_id,
                    after: true,
                    expected_revision: stale,
                })
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("Playlist catalog revision changed")
            );
            core.publish();
            assert_eq!(core.state.query_revisions(), baseline);
            assert_eq!(core.state.revisions, sections);
        }
        assert_eq!(
            core.store.playlist_summary_page(None, 0, 20).unwrap(),
            summaries
        );
    }
}

#[test]
fn indexed_playlist_sources_and_after_moves_update_only_the_target_projection() {
    let (_directory, mut core) = fixture();
    for name in ["target", "other"] {
        core.command(playlist_with_tracks(name, vec![2])).unwrap();
    }
    let other = core.state.playlist_query_revisions(2).playlist_entries;
    let baseline = core.state.playlist_query_revisions(1);
    core.command(Command::InsertPlaylistSources {
        other_tracks: false,
        playlist_id: 1,
        directories: vec![],
        track_ids: vec![4, 1, 4, 3],
        index: 1,
        expected_revision: baseline.playlist_entries.unwrap().revision,
    })
    .unwrap();
    let inserted = core.state.playlist_query_revisions(1);
    assert_ne!(inserted.playlist_entries, baseline.playlist_entries);
    assert_ne!(inserted.playlist, baseline.playlist);
    assert_ne!(inserted.duplicate_members, baseline.duplicate_members);
    assert_eq!(
        core.state.playlist_query_revisions(2).playlist_entries,
        other
    );
    let rows = playlist_page(&core, 1, 20).rows;
    assert_eq!(
        rows.iter().map(|row| row.track_id).collect::<Vec<_>>(),
        [2, 4, 1, 4, 3]
    );
    core.command(Command::MovePlaylistEntries {
        playlist_id: 1,
        entry_ids: vec![rows[0].id],
        before_entry_id: Some(rows[2].id),
        after: true,
        expected_revision: inserted.playlist_entries.unwrap().revision,
    })
    .unwrap();
    let moved = core.state.playlist_query_revisions(1);
    assert_ne!(moved.playlist_entries, inserted.playlist_entries);
    assert_eq!(moved.playlist, inserted.playlist);
    assert_eq!(moved.duplicate_members, inserted.duplicate_members);
    assert_eq!(
        core.state.playlist_query_revisions(2).playlist_entries,
        other
    );
    assert_eq!(
        playlist_page(&core, 1, 20)
            .rows
            .iter()
            .map(|row| row.track_id)
            .collect::<Vec<_>>(),
        [4, 1, 2, 4, 3]
    );
    assert!(
        core.command(Command::MovePlaylistEntries {
            playlist_id: 1,
            entry_ids: vec![],
            before_entry_id: None,
            after: true,
            expected_revision: inserted.playlist_entries.unwrap().revision,
        })
        .is_err()
    );
    core.command(Command::MovePlaylistEntries {
        playlist_id: 1,
        entry_ids: vec![rows[0].id],
        before_entry_id: Some(rows[0].id),
        after: true,
        expected_revision: moved.playlist_entries.unwrap().revision,
    })
    .unwrap();
    assert_eq!(core.state.playlist_query_revisions(1), moved);
}

#[test]
fn indexed_queue_commands_preserve_playing_occurrence_and_reject_stale_empty_intents() {
    let (_directory, mut core) = pending_fixture(3);
    core.transport.record_history(3);
    let audio = recording_audio(&mut core);
    let revision = core.state.queue.revision;
    let structure = core.state.queue.structure_revision;
    core.command(Command::InsertQueue {
        track_ids: vec![4, 1, 4],
        index: 1,
        expected_revision: structure,
    })
    .unwrap();
    assert_eq!(
        queue_entries(&core)
            .iter()
            .map(|&(_, track)| track)
            .collect::<Vec<_>>(),
        [1, 4, 1, 4, 2, 2, 3, 4]
    );
    assert_eq!(core.state.queue.current_id, Some(3));
    assert_eq!(core.state.queue.current_position, Some(5));
    assert_eq!(core.state.current_track().unwrap().id, 2);
    assert_eq!(core.state.playback.status, PlaybackStatus::Playing);
    assert_eq!(core.transport.history, [3]);
    assert_eq!(core.state.queue.revision, revision + 1);
    let state = core.state.queue.clone();
    let ids = core.store.queue_ids().unwrap();
    for command in [
        Command::InsertQueue {
            track_ids: vec![],
            index: 0,
            expected_revision: structure,
        },
        Command::InsertQueueSources {
            other_tracks: false,
            directories: vec![],
            track_ids: vec![],
            index: 0,
            expected_revision: structure,
        },
        Command::InsertQueue {
            track_ids: vec![],
            index: state.total + 1,
            expected_revision: state.structure_revision,
        },
        Command::InsertQueueSources {
            other_tracks: false,
            directories: vec![],
            track_ids: vec![],
            index: state.total + 1,
            expected_revision: state.structure_revision,
        },
        Command::InsertQueue {
            track_ids: vec![1, 999],
            index: 0,
            expected_revision: state.structure_revision,
        },
    ] {
        assert!(core.command(command).is_err());
        assert_eq!(core.store.queue_ids().unwrap(), ids);
        assert_eq!(core.state.queue, state);
    }
    core.command(Command::InsertQueueSources {
        other_tracks: false,
        directories: vec![],
        track_ids: vec![4, 1, 4],
        index: state.total,
        expected_revision: state.structure_revision,
    })
    .unwrap();
    assert_eq!(
        queue_entries(&core)[state.total..]
            .iter()
            .map(|&(_, track)| track)
            .collect::<Vec<_>>(),
        [4, 1, 4]
    );
    assert_eq!(core.state.queue.current_id, Some(3));
    assert_eq!(core.state.playback.status, PlaybackStatus::Playing);
    assert!(recorded_audio(&audio_port(&mut core), &audio).is_empty());
}

#[test]
fn indexed_playlist_commands_advance_only_changed_members_and_reject_stale_drops() {
    let (_directory, mut core) = fixture();
    core.command(playlist_with_tracks("insert", vec![1, 2]))
        .unwrap();
    let baseline = core.state.playlist_query_revisions(1);
    let token = baseline.playlist_entries.unwrap().revision;
    let queue = core.store.queue_ids().unwrap();
    core.command(insert_tracks(1, vec![4, 2, 3, 4], 1, token))
        .unwrap();
    let after = core.state.playlist_query_revisions(1);
    let next = after.playlist_entries.unwrap().revision;
    assert_ne!(next, token);
    assert_ne!(after.playlist, baseline.playlist);
    assert_ne!(after.duplicate_members, baseline.duplicate_members);
    assert_eq!(after.library, baseline.library);
    assert_eq!(after.structure, baseline.structure);
    let rows = playlist_page(&core, 1, 20).rows;
    assert_eq!(
        rows.iter().map(|row| row.track_id).collect::<Vec<_>>(),
        [1, 4, 2, 3, 4, 2]
    );
    for command in [
        insert_tracks(1, vec![], 0, token),
        Command::InsertPlaylistSources {
            other_tracks: false,
            playlist_id: 1,
            directories: vec![],
            track_ids: vec![1],
            index: 0,
            expected_revision: token,
        },
        insert_tracks(1, vec![1], rows.len() + 1, next),
        Command::InsertPlaylistSources {
            other_tracks: false,
            playlist_id: 1,
            directories: vec![],
            track_ids: vec![],
            index: rows.len() + 1,
            expected_revision: next,
        },
        insert_tracks(1, vec![1, 999], 0, next),
        insert_tracks(999, vec![], 0, next),
    ] {
        assert!(core.command(command).is_err());
        assert_eq!(core.state.playlist_query_revisions(1), after);
    }
    core.command(insert_tracks(1, vec![], 0, next)).unwrap();
    core.command(Command::InsertPlaylistSources {
        other_tracks: false,
        playlist_id: 1,
        directories: vec![],
        track_ids: vec![],
        index: rows.len(),
        expected_revision: next,
    })
    .unwrap();
    assert_eq!(core.state.playlist_query_revisions(1), after);
    assert_eq!(core.store.queue_ids().unwrap(), queue);
}

#[test]
fn playlist_creation_count_failure_keeps_the_committed_lifetime_registered() {
    let (directory, mut core) = fixture();
    // Fixture a committed producer result before exercising Core's completion.
    let playlist_id = core.store.create_playlist("Committed playlist").unwrap();
    core.projections.playlist_total = true;
    let before = core.state.query_revisions();
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection
        .execute_batch("PRAGMA foreign_keys=OFF; DROP TABLE playlists;")
        .unwrap();
    let error = core.playlist_created(playlist_id, false).unwrap_err();
    assert!(error.to_string().contains("Playlist creation committed"));
    assert!(format!("{error:#}").contains("Refreshing playlist count failed"));
    assert!(core.projections.playlist_total);
    assert_ne!(core.state.library.playlist_revision, before.playlist);
    assert!(
        core.state
            .library
            .playlist_entry_revisions
            .contains_key(&playlist_id)
    );
    assert_eq!(core.state.library.playlist_entry_revisions.len(), 1);
    assert_eq!(core.state.library.playlist_total, 0);
    assert_eq!(core.state.library.revision, before.library);
    assert_eq!(
        core.state.library.duplicate_members_revision,
        before.duplicate_members
    );
    assert_eq!(core.state.queue.revision, before.queue);
}

#[test]
fn sql_queue_restores_order_duplicates_current_and_clear_does_not_reuse_ids() {
    let (_directory, mut core) = fixture();
    core.state.queue.current_id = Some(3);
    core.save_queue().unwrap();
    core.state.queue = QueueState::default();
    core.load_initial_state().unwrap();
    assert_eq!(
        queue_entries(&core),
        [(1, 1), (2, 2), (3, 2), (4, 3), (5, 4)]
    );
    assert_eq!(core.state.queue.current_id, Some(3));
    assert_eq!(core.state.queue.current_position, Some(2));
    assert_eq!(core.state.current_track().unwrap().id, 2);
    core.command(Command::ClearQueue).unwrap();
    core.enqueue(&[1]).unwrap();
    assert!(core.store.queue_id_at(0).unwrap().unwrap() > 5);
    core.load_initial_state().unwrap();
    assert_eq!(core.state.queue.total, 1);
    assert!(core.state.current_track.is_none());
}

#[test]
fn playlist_mutations_preserve_track_traversal_and_playback_sections() {
    let (_directory, mut core) = fixture();
    core.publish();
    let track_revision = core.state.query_revisions();
    let sections = core.state.revisions;
    let operations = [
        (
            Command::CreatePlaylist {
                name: "empty".into(),
            },
            1,
            false,
        ),
        (playlist_with_tracks("mix", vec![1, 2]), 2, true),
        (
            Command::RenamePlaylist {
                playlist_id: 2,
                name: "renamed".into(),
            },
            2,
            false,
        ),
        (append_tracks(2, vec![3]), 2, true),
        (
            Command::AddPlaylistSources {
                other_tracks: false,
                playlist_id: 2,
                directories: vec![],
                track_ids: vec![4],
            },
            2,
            true,
        ),
        (Command::RemovePlaylistEntry { entry_id: 1 }, 2, true),
        (Command::DeletePlaylist { playlist_id: 1 }, 1, false),
        (Command::DeletePlaylist { playlist_id: 2 }, 0, true),
    ];
    for (command, total, members_changed) in operations {
        let command = match command {
            Command::RemovePlaylistEntry { .. } => Command::RemovePlaylistEntry {
                entry_id: playlist_entry_id(&core, 2, 0),
            },
            command => command,
        };
        let before = core.state.query_revisions();
        core.command(command).unwrap();
        core.publish();
        assert_eq!(core.state.library.playlist_total, total);
        let after = core.state.query_revisions();
        assert_eq!(after.library, track_revision.library);
        assert_eq!(after.duplicate_groups, before.duplicate_groups);
        assert_eq!(
            after.duplicate_members != before.duplicate_members,
            members_changed
        );
        assert_eq!(
            core.state.query_revisions().structure,
            track_revision.structure
        );
        assert_eq!(core.state.revisions.queue, sections.queue);
        assert_eq!(core.state.revisions.playback, sections.playback);
        let ViewResponse::TrackBatch(batch) = core
            .view(&Query::TrackBatch {
                query: None,
                favorite: None,
                missing: None,
                after: Some(1),
                limit: 2,
                expected: Some(track_revision),
            })
            .unwrap()
        else {
            panic!("expected track batch")
        };
        assert_eq!(
            batch.rows.iter().map(|track| track.id).collect::<Vec<_>>(),
            [2, 3]
        );
        assert!(
            core.view(&Query::PlaylistSummaryBatch {
                query: None,
                after: None,
                limit: 2,
                expected: Some(before),
            })
            .is_err()
        );
    }
}

#[test]
fn playlist_group_commands_reject_stale_intents_and_preserve_noop_revisions() {
    let (_directory, mut core) = fixture();
    for name in ["one", "two"] {
        core.command(playlist_with_tracks(name, vec![1, 2, 3, 4]))
            .unwrap();
    }
    let entries = playlist_page(&core, 1, 4).rows;
    let ids: Vec<_> = entries.iter().map(|row| row.id).collect();
    let baseline = core.state.playlist_query_revisions(1);
    let token = baseline.playlist_entries.unwrap().revision;
    for command in [
        remove_entries(1, vec![], token),
        move_entries_before(1, vec![ids[0], ids[1]], Some(ids[2]), token),
        move_entries_before(1, vec![ids[0], ids[2]], Some(ids[2]), token),
    ] {
        core.command(command).unwrap();
        assert_eq!(core.state.playlist_query_revisions(1), baseline);
    }
    for command in [
        remove_entries(1, vec![ids[0], i64::MAX], token),
        move_entries_before(1, vec![ids[0]], Some(i64::MAX), token),
        move_entries_before(999, vec![], None, token),
    ] {
        assert!(core.command(command).is_err());
        assert_eq!(core.state.playlist_query_revisions(1), baseline);
        assert_eq!(playlist_page(&core, 1, 4).rows, entries);
    }
    let other = playlist_entry_id(&core, 2, 0);
    core.command(move_entries_before(
        2,
        vec![other],
        None,
        core.state.library.playlist_entry_revisions[&2],
    ))
    .unwrap();
    assert_eq!(core.state.playlist_query_revisions(1), baseline);
    core.command(move_entries_before(1, vec![ids[2], ids[0]], None, token))
        .unwrap();
    let reordered = core.state.playlist_query_revisions(1);
    assert_eq!(core.state.library.playlist_total, 2);
    assert_eq!(reordered.duplicate_members, baseline.duplicate_members);
    assert_eq!(reordered.playlist, baseline.playlist);
    assert_ne!(reordered.playlist_entries, baseline.playlist_entries);
    assert_eq!(core.store.playlist_track_ids(1, 4).unwrap(), [2, 4, 1, 3]);
    for command in [
        remove_entries(1, vec![ids[0]], token),
        move_entries_before(1, vec![], None, token),
    ] {
        assert!(core.command(command).is_err());
        assert_eq!(core.state.playlist_query_revisions(1), reordered);
        assert_eq!(core.store.playlist_track_ids(1, 4).unwrap(), [2, 4, 1, 3]);
    }
    core.command(remove_entries(
        1,
        vec![ids[2], ids[0]],
        reordered.playlist_entries.unwrap().revision,
    ))
    .unwrap();
    assert_eq!(core.state.library.playlist_total, 2);
    let removed = core.state.playlist_query_revisions(1);
    assert_ne!(removed.duplicate_members, reordered.duplicate_members);
    assert_ne!(removed.playlist, reordered.playlist);
    assert_ne!(removed.playlist_entries, reordered.playlist_entries);
    assert_eq!(core.store.playlist_track_ids(1, 4).unwrap(), [2, 4]);
    assert!(
        core.command(remove_entries(1, vec![ids[1]], token))
            .is_err()
    );
    assert!(
        core.command(move_entries_before(
            1,
            vec![ids[1]],
            None,
            reordered.playlist_entries.unwrap().revision
        ))
        .is_err()
    );
    assert_eq!(core.store.playlist_track_ids(1, 4).unwrap(), [2, 4]);
    assert_eq!(core.state.playlist_query_revisions(1), removed);
}

#[test]
fn playlist_location_batches_publish_scoped_tokens_even_for_empty_results() {
    let (_directory, mut core) = fixture();
    core.command(playlist_with_tracks("mix", vec![1, 2]))
        .unwrap();
    let entry = playlist_entry_id(&core, 1, 0);
    let query = Query::PlaylistEntryLocations {
        query: None,
        playlist_id: 1,
        entry_ids: vec![entry, i64::MAX],
    };
    let before = core.query_response(&query);
    assert_eq!(before.revisions, core.state.playlist_query_revisions(1));
    assert!(
        matches!(before.result, Ok(ViewResponse::PlaylistEntryLocations(Some(batch))) if batch.rows.len() == 1 && batch.rows[0].position == 0)
    );
    let empty = core.query_response(&Query::PlaylistEntryLocations {
        query: None,
        playlist_id: 1,
        entry_ids: vec![i64::MAX],
    });
    assert_eq!(empty.revisions, before.revisions);
    assert!(matches!(
        empty.result,
        Ok(ViewResponse::PlaylistEntryLocations(None))
    ));
    let oversized = core.query_response(&Query::PlaylistEntryLocations {
        query: None,
        playlist_id: 1,
        entry_ids: vec![entry; MAX_QUERY_ROWS + 1],
    });
    assert_eq!(oversized.revisions, before.revisions);
    assert!(matches!(oversized.result, Err(QueryError::Message(_))));
    core.command(append_tracks(1, vec![3])).unwrap();
    assert!(
        core.command(move_entries_before(
            1,
            vec![entry],
            None,
            before.revisions.playlist_entries.unwrap().revision
        ))
        .is_err()
    );
    assert_eq!(core.store.playlist_track_ids(1, 4).unwrap(), [1, 2, 3]);
    let current = core.query_response(&query);
    assert_ne!(
        current.revisions.playlist_entries,
        before.revisions.playlist_entries
    );
    assert!(
        matches!(current.result, Ok(ViewResponse::PlaylistEntryLocations(Some(batch))) if batch.total == 3)
    );
}

#[test]
fn playlist_append_and_move_only_invalidate_changed_pages() {
    let (_directory, mut core) = fixture();
    core.command(playlist_with_tracks("mix", vec![1, 2]))
        .unwrap();
    let entry_id = playlist_entry_id(&core, 1, 0);
    let expected = core.state.playlist_query_revisions(1);
    let query = Query::PlaylistEntryBatch {
        query: None,
        playlist_id: 1,
        after: None,
        limit: 1,
        expected: Some(expected),
    };
    for command in [
        append_tracks(1, vec![]),
        Command::AddPlaylistSources {
            other_tracks: false,
            playlist_id: 1,
            directories: vec![],
            track_ids: vec![],
        },
        move_entries_before(
            1,
            vec![entry_id],
            Some(entry_id),
            expected.playlist_entries.unwrap().revision,
        ),
    ] {
        core.command(command).unwrap();
        assert_eq!(core.state.playlist_query_revisions(1), expected);
        assert!(core.view(&query).is_ok());
    }
    for command in [
        append_tracks(999, vec![]),
        append_tracks(1, vec![3, 999]),
        Command::AddPlaylistSources {
            other_tracks: false,
            playlist_id: 999,
            directories: vec![],
            track_ids: vec![],
        },
        Command::AddPlaylistSources {
            other_tracks: false,
            playlist_id: 1,
            directories: vec![],
            track_ids: vec![3, 999],
        },
        move_entries_before(
            1,
            vec![entry_id],
            Some(i64::MAX),
            expected.playlist_entries.unwrap().revision,
        ),
        move_entries_before(
            1,
            vec![i64::MAX],
            None,
            expected.playlist_entries.unwrap().revision,
        ),
    ] {
        assert!(core.command(command).is_err());
        assert_eq!(core.state.playlist_query_revisions(1), expected);
        assert_eq!(core.store.playlist_track_ids(1, 10).unwrap(), [1, 2]);
    }
    for step in 0..3 {
        let command = match step {
            0 => append_tracks(1, vec![3]),
            1 => Command::AddPlaylistSources {
                other_tracks: false,
                playlist_id: 1,
                directories: vec![],
                track_ids: vec![4],
            },
            _ => move_entries_before(
                1,
                vec![entry_id],
                None,
                core.state.library.playlist_entry_revisions[&1],
            ),
        };
        let reordered = matches!(command, Command::MovePlaylistEntries { .. });
        let before = core.state.playlist_query_revisions(1);
        let query = Query::PlaylistEntryBatch {
            query: None,
            playlist_id: 1,
            after: None,
            limit: 1,
            expected: Some(before),
        };
        core.command(command).unwrap();
        let after = core.state.playlist_query_revisions(1);
        if reordered {
            assert_eq!(after.playlist, before.playlist);
            assert_ne!(after.playlist_entries, before.playlist_entries);
        } else {
            assert_ne!(after.playlist, before.playlist);
        }
        assert_eq!(after.library, before.library);
        assert_eq!(after.queue, before.queue);
        assert_eq!(core.view(&query).unwrap_err(), QueryError::RevisionChanged);
    }
    assert_eq!(core.store.playlist_track_ids(1, 10).unwrap(), [2, 3, 4, 1]);
    for command in [
        append_tracks(1, vec![2, 1, 2]),
        Command::AddPlaylistSources {
            other_tracks: false,
            playlist_id: 1,
            directories: vec![],
            track_ids: vec![1, 2],
        },
    ] {
        let before = core.state.playlist_query_revisions(1);
        core.command(command).unwrap();
        assert_ne!(
            core.state.playlist_query_revisions(1).playlist_entries,
            before.playlist_entries
        );
    }
    assert_eq!(
        core.store.playlist_track_ids(1, 20).unwrap(),
        [2, 3, 4, 1, 2, 1, 2, 1, 2]
    );
}

#[test]
fn playlist_reorders_preserve_catalog_and_other_playlist_queries() {
    let (_directory, mut core) = fixture();
    for (name, tracks) in [("one", vec![1, 2, 3]), ("two", vec![2, 3, 4])] {
        core.command(playlist_with_tracks(name, tracks)).unwrap();
    }
    core.publish();
    let before = core.state.revisions;
    let summaries = Query::PlaylistSummaries {
        query: None,
        offset: 0,
        limit: 2,
    };
    let catalog = core.query_response(&summaries);
    let first_entry = playlist_entry_id(&core, 1, 0);
    let old_lookup = core.query_response(&Query::PlaylistEntry {
        entry_id: first_entry,
    });
    let batch = |playlist_id, after, expected| Query::PlaylistEntryBatch {
        query: None,
        playlist_id,
        after,
        limit: 1,
        expected,
    };
    let first = core.query_response(&batch(1, None, Some(catalog.revisions)));
    let other = core.query_response(&batch(2, None, Some(catalog.revisions)));
    let Ok(ViewResponse::PlaylistEntryBatch(entries)) = &first.result else {
        panic!("expected first entry batch");
    };
    let continuation = entries.next;
    let old_snapshot = &core.state.clone();
    core.command(move_entries_before(
        1,
        vec![first_entry],
        None,
        core.state.library.playlist_entry_revisions[&1],
    ))
    .unwrap();
    core.publish();
    assert_eq!(
        core.state.revisions.changed_since(before),
        StateSections {
            library: true,
            ..StateSections::default()
        }
    );
    assert_eq!(
        serde_json::to_value(core.query_response(&summaries)).unwrap(),
        serde_json::to_value(&catalog).unwrap(),
    );
    assert_eq!(old_snapshot.library.playlist_entry_revisions.len(), 2);
    assert_eq!(core.state.library.playlist_entry_revisions.len(), 2);
    assert_ne!(
        old_snapshot.library.playlist_entry_revisions.get(&1),
        core.state.library.playlist_entry_revisions.get(&1)
    );
    assert_eq!(
        old_snapshot.library.playlist_entry_revisions.get(&2),
        core.state.library.playlist_entry_revisions.get(&2)
    );
    assert_eq!(core.state.query_revisions(), catalog.revisions);
    assert_eq!(
        core.view(&batch(1, continuation, Some(first.revisions)))
            .unwrap_err(),
        QueryError::RevisionChanged
    );
    assert!(core.view(&batch(2, None, Some(other.revisions))).is_ok());
    // A summary baseline cannot silently continue an entry traversal.
    assert_eq!(
        core.view(&batch(1, continuation, Some(catalog.revisions)))
            .unwrap_err(),
        QueryError::RevisionChanged
    );
    let fresh = core.query_response(&Query::PlaylistEntry {
        entry_id: first_entry,
    });
    assert_ne!(
        fresh.revisions.playlist_entries,
        old_lookup.revisions.playlist_entries
    );
    assert!(
        matches!(fresh.result, Ok(ViewResponse::PlaylistEntry(Some(entry)))
        if entry.id == first_entry && entry.position == 2)
    );
    assert!(
        core.view(&Query::PlaylistSummaryBatch {
            query: None,
            after: Some(1),
            limit: 1,
            expected: Some(catalog.revisions),
        })
        .is_ok()
    );
    assert!(
        core.view(&Query::TrackBatch {
            query: None,
            favorite: None,
            missing: None,
            after: None,
            limit: 1,
            expected: Some(catalog.revisions),
        })
        .is_ok()
    );

    let current = core.state.playlist_query_revisions(1);
    let other_entry = playlist_entry_id(&core, 2, 0);
    // Two mutations may coalesce into one snapshot; both scoped tokens survive.
    for index in [2, 1] {
        let rows = playlist_page(&core, 2, 3).rows;
        core.command(Command::MovePlaylistEntries {
            playlist_id: 2,
            entry_ids: vec![other_entry],
            before_entry_id: Some(rows[index].id),
            after: index == 2,
            expected_revision: core.state.library.playlist_entry_revisions[&2],
        })
        .unwrap();
    }
    core.publish();
    assert!(core.view(&batch(1, None, Some(current))).is_ok());
    assert_eq!(
        core.view(&batch(2, None, Some(other.revisions)))
            .unwrap_err(),
        QueryError::RevisionChanged
    );
    assert_eq!(core.state.library.playlist_entry_revisions.len(), 2);
    assert_eq!(core.state.query_revisions(), catalog.revisions);
    // A token for another playlist is never an entry-order baseline.
    assert_eq!(
        core.view(&batch(2, None, Some(current))).unwrap_err(),
        QueryError::RevisionChanged
    );
}

#[test]
fn playlist_catalog_changes_preserve_unrelated_content_and_metadata_has_its_own_stamp() {
    let (_directory, mut core) = fixture();
    core.command(playlist_with_tracks("one", vec![1, 2, 3]))
        .unwrap();
    let removed = playlist_entry_id(&core, 1, 0);
    for (command, total) in [
        (Command::CreatePlaylist { name: "two".into() }, 2),
        (
            Command::RenamePlaylist {
                playlist_id: 1,
                name: "renamed".into(),
            },
            2,
        ),
        (append_tracks(1, vec![4]), 2),
        (Command::RemovePlaylistEntry { entry_id: removed }, 2),
        (Command::DeletePlaylist { playlist_id: 1 }, 1),
    ] {
        let page = playlist_page(&core, 1, 1);
        core.command(move_entries_before(
            1,
            vec![page.rows[0].id],
            None,
            core.state.library.playlist_entry_revisions[&1],
        ))
        .unwrap();
        let expected = core.state.playlist_query_revisions(1);
        let content_changed = matches!(
            command,
            Command::AddPlaylist { .. }
                | Command::RemovePlaylistEntry { .. }
                | Command::DeletePlaylist { .. }
        );
        core.command(command).unwrap();
        assert_eq!(core.state.library.playlist_total, total);
        assert_ne!(core.state.library.playlist_revision, expected.playlist);
        assert_eq!(core.state.library.revision, expected.library);
        let current = core.state.playlist_query_revisions(1);
        assert_eq!(
            current.duplicate_members != expected.duplicate_members,
            content_changed
        );
        assert_eq!(
            core.state.library.playlist_entry_revisions.len(),
            core.store.playlist_summary_page(None, 0, 0).unwrap().total
        );
        let query = Query::PlaylistEntryBatch {
            query: None,
            playlist_id: 1,
            after: None,
            limit: 1,
            expected: Some(expected),
        };
        if content_changed {
            assert_ne!(current.playlist_entries, expected.playlist_entries);
            assert_eq!(core.view(&query).unwrap_err(), QueryError::RevisionChanged);
        } else {
            assert_eq!(current.playlist_entries, expected.playlist_entries);
            assert!(core.view(&query).is_ok());
        }
    }
    core.command(append_tracks(2, vec![1, 2])).unwrap();
    let expected = core.state.playlist_query_revisions(2);
    core.command(edit_title(1, "edited")).unwrap();
    assert_ne!(core.state.library.revision, expected.library);
    assert_eq!(
        core.view(&Query::PlaylistEntryBatch {
            query: None,
            playlist_id: 2,
            after: None,
            limit: 1,
            expected: Some(expected),
        })
        .unwrap_err(),
        QueryError::RevisionChanged
    );
    let response = core.query_response(&Query::PlaylistEntries {
        query: None,
        playlist_id: 2,
        offset: 0,
        limit: 1,
    });
    assert!(
        matches!(response.result, Ok(ViewResponse::PlaylistEntries(page))
        if page.rows[0].title == "edited")
    );
}

#[test]
fn playlist_lifecycles_only_invalidate_member_facts_for_committed_members() {
    for (command, has_members, empty_queue) in [
        (
            Command::CreatePlaylist {
                name: "empty".into(),
            },
            false,
            false,
        ),
        (playlist_with_tracks("empty tracks", vec![]), false, false),
        (playlist_with_tracks("tracks", vec![1, 2, 1]), true, false),
        (
            Command::CreatePlaylistFromQueue {
                name: "queue".into(),
            },
            true,
            false,
        ),
        (
            Command::CreatePlaylistFromQueue {
                name: "empty queue".into(),
            },
            false,
            true,
        ),
    ] {
        let (_directory, mut core) = fixture();
        core.command(playlist_with_tracks("unaffected", vec![3, 4]))
            .unwrap();
        if empty_queue {
            core.command(Command::ClearQueue).unwrap();
        }
        let unaffected = core.state.playlist_query_revisions(1);
        let other_query = Query::PlaylistEntryBatch {
            query: None,
            playlist_id: 1,
            after: None,
            limit: 2,
            expected: Some(unaffected),
        };
        let members_query = Query::DuplicateMembers {
            fingerprint: blake3::hash(b"lifecycle facts").to_hex().to_string(),
            offset: 0,
            limit: 10,
        };
        for invalid in [
            playlist_with_tracks("invalid track", vec![1, i64::MAX]),
            Command::DeletePlaylist {
                playlist_id: i64::MAX,
            },
            Command::RenamePlaylist {
                playlist_id: i64::MAX,
                name: "invalid".into(),
            },
        ] {
            assert!(core.command(invalid).is_err());
            assert_eq!(core.state.playlist_query_revisions(1), unaffected);
            assert_eq!(core.state.library.playlist_total, 1);
            assert!(core.view(&other_query).is_ok());
        }
        let playlist_query = Query::PlaylistEntries {
            query: None,
            playlist_id: 2,
            offset: 0,
            limit: 10,
        };
        let members_before = core.query_response(&members_query);
        assert!(members_before.result.is_ok());
        let before = members_before.revisions;
        core.command(command).unwrap();
        let created = core.query_response(&playlist_query);
        let Ok(ViewResponse::PlaylistEntries(page)) = created.result else {
            panic!("expected committed playlist");
        };
        assert_eq!(page.total != 0, has_members);
        assert!(created.revisions.playlist_entries.is_some());
        assert_eq!(core.state.library.playlist_total, 2);
        for deleting in [false, true] {
            let previous = if deleting {
                core.command(Command::DeletePlaylist { playlist_id: 2 })
                    .unwrap();
                created.revisions
            } else {
                before
            };
            let members_after = core.query_response(&members_query);
            assert!(members_after.result.is_ok());
            let after = members_after.revisions;
            assert_eq!(after.library, previous.library);
            assert_eq!(after.structure, previous.structure);
            assert_eq!(after.queue, previous.queue);
            assert_eq!(after.duplicate_groups, previous.duplicate_groups);
            assert_ne!(after.playlist, previous.playlist);
            assert_eq!(
                after.duplicate_members != previous.duplicate_members,
                has_members
            );
            assert_eq!(
                members_query.stamp(after) != members_query.stamp(previous),
                has_members
            );
            let other = core.query_response(&other_query);
            assert!(other.result.is_ok());
            assert_eq!(
                other.revisions.playlist_entries,
                unaffected.playlist_entries
            );
        }
        let deleted = core.query_response(&playlist_query);
        assert!(deleted.result.is_err());
        assert!(deleted.revisions.playlist_entries.is_none());
        assert_eq!(core.state.library.playlist_total, 1);
    }
}

#[test]
fn album_commands_resolve_all_members_and_reject_stale_keys_before_stop() {
    use rivu_protocol::model::{CollectionDestination, CollectionSource};

    let (directory, mut core) = fixture();
    let records = (0..MAX_QUERY_ROWS + 3)
        .map(|number| ScanRecord {
            path: directory.path().join(format!("album-{number}.wav")),
            size: 1,
            modified_ns: 1,
            fingerprint: None,
            probe_provenance: Default::default(),
            media: MediaInfo {
                title: format!("Track {number}"),
                artist: String::new(),
                album: "Large".into(),
                duration: Some(10.0),
                codec: "pcm".into(),
                channels: 2,
                sample_rate: 48_000,
                bitrate_bps: None,
                bitrate_exact: false,
                track_number: Some(number as u32 + 1),
                disc_number: None,
                bits_per_sample: None,
                release_date: None,
                replaygain_track_gain: None,
            },
        })
        .collect::<Vec<_>>();
    let impacts = core
        .store
        .apply_scan(&ScanResult {
            roots: vec![directory.path().into()],
            records: records.into_iter().map(std::sync::Arc::new).collect(),
            ..ScanResult::default()
        })
        .unwrap();
    core.apply_catalog_changes(impacts).unwrap();
    let key = rivu_protocol::model::AlbumKey {
        directory: directory.path().into(),
        title: "Large".into(),
    };
    core.command(transfer(
        CollectionSource::Album {
            key: key.clone(),
            revision: core.state.library.album_revision,
        },
        CollectionDestination::Queue { insertion: None },
    ))
    .unwrap();
    assert_eq!(core.state.queue.total, MAX_QUERY_ROWS + 8);
    let first = core.store.album_tracks_page(&key, None, 0, 1).unwrap().rows[0].id;
    core.command(Command::CreatePlaylist {
        name: "whole album".into(),
    })
    .unwrap();
    let source = rivu_protocol::model::CollectionSource::Album {
        key: key.clone(),
        revision: core.state.library.album_revision,
    };
    core.command(transfer(
        source,
        to_playlist(1, core.state.library.playlist_entry_revisions[&1], None),
    ))
    .unwrap();
    assert_eq!(playlist_page(&core, 1, 0).total, MAX_QUERY_ROWS + 3);
    write_pcm(&core.track(first).unwrap().path);
    let commands = recording_audio(&mut core);
    let port = audio_port(&mut core);
    core.command(Command::PlayAlbum { key }).unwrap();
    assert!(matches!(
        recorded_audio(&port, &commands).as_slice(),
        [AudioCommand::StopAndSnapshot(_), AudioCommand::Load { .. }]
    ));
    assert_eq!(core.state.queue.total, MAX_QUERY_ROWS + 3);
    assert_eq!(
        core.store
            .queue_track_id(core.store.queue_id_at(0).unwrap().unwrap())
            .unwrap(),
        first
    );
    assert_eq!(
        core.state.queue.current_id,
        Some(core.store.queue_id_at(0).unwrap().unwrap())
    );
    let queue = core.store.queue_ids().unwrap();
    let generation = core.transport.generation;
    let current_id = core.state.queue.current_id;
    let playback_status = core.state.playback.status;
    for title in ["Absent", "", " \t\r\n", "\u{a0}\u{2003}\u{202f}\u{3000}"] {
        let key = rivu_protocol::model::AlbumKey {
            directory: directory.path().into(),
            title: title.into(),
        };
        for command in [
            Command::PlayAlbum { key: key.clone() },
            transfer(
                CollectionSource::Album {
                    key: key.clone(),
                    revision: core.state.library.album_revision,
                },
                CollectionDestination::Queue { insertion: None },
            ),
        ] {
            assert!(core.command(command).is_err());
            assert_eq!(core.store.queue_ids().unwrap(), queue);
            assert_eq!(core.transport.generation, generation);
            assert_eq!(core.state.queue.current_id, current_id);
            assert_eq!(core.state.playback.status, playback_status);
        }
    }
}

#[test]
fn single_queue_removal_survives_restore() {
    let (_directory, mut core) = fixture();
    core.state.queue.current_id = Some(2);
    core.save_queue().unwrap();
    core.command(Command::RemoveQueue { queue_id: 2 }).unwrap();
    core.load_initial_state().unwrap();
    assert_eq!(queue_entries(&core), [(1, 1), (3, 2), (4, 3), (5, 4)]);
    assert_eq!(core.state.queue.current_id, None);
}

#[test]
fn playlist_creation_failure_leaves_catalog_and_versions_unchanged() {
    let (_directory, mut core) = fixture();
    core.publish();
    let before = core.state.query_revisions();
    assert!(
        core.command(playlist_with_tracks("invalid", vec![1, 999]))
            .is_err()
    );
    core.publish();
    assert_eq!(
        core.store.playlist_summary_page(None, 0, 1).unwrap().total,
        0
    );
    assert_eq!(core.state.library.playlist_total, 0);
    assert_eq!(core.state.query_revisions(), before);
    core.command(playlist_with_tracks("valid", vec![2, 1, 2]))
        .unwrap();
    let playlist = core.store.playlist_summary_page(None, 0, 1).unwrap().rows[0].id;
    assert_eq!(
        core.store.playlist_track_ids(playlist, 10).unwrap(),
        [2, 1, 2]
    );
    assert_eq!(core.state.library.playlist_total, 1);
}

#[test]
fn playlist_dedup_preserves_first_entries_and_is_scoped_revision_safe() {
    let (_directory, mut core) = fixture();
    for (name, track_ids) in [
        ("Repeated", vec![2, 1, 2, 3, 1]),
        ("Independent", vec![1, 1]),
    ] {
        core.command(playlist_with_tracks(name, track_ids)).unwrap();
    }
    let before = playlist_page(&core, 1, 10).rows;
    let independent = playlist_page(&core, 2, 10);
    let queue = core.store.queue_page(None, 0, 10).unwrap();
    let queue_revision = core.state.queue.revision;
    let revision = core.state.library.playlist_entry_revisions[&1];
    let independent_revision = core.state.library.playlist_entry_revisions[&2];
    core.command(Command::DeduplicatePlaylist {
        playlist_id: 1,
        expected_revision: revision,
    })
    .unwrap();
    let after = playlist_page(&core, 1, 10).rows;
    assert_eq!(
        after.iter().map(|entry| entry.track_id).collect::<Vec<_>>(),
        [2, 1, 3]
    );
    assert_eq!(
        after.iter().map(|entry| entry.id).collect::<Vec<_>>(),
        [before[0].id, before[1].id, before[3].id]
    );
    assert_eq!(
        after.iter().map(|entry| entry.position).collect::<Vec<_>>(),
        [0, 1, 2]
    );
    assert_eq!(playlist_page(&core, 2, 10), independent);
    assert_eq!(core.store.queue_page(None, 0, 10).unwrap(), queue);
    assert_eq!(core.state.queue.revision, queue_revision);
    assert_eq!(
        core.state.library.playlist_entry_revisions[&2],
        independent_revision
    );
    let deduplicated_revision = core.state.library.playlist_entry_revisions[&1];
    assert_ne!(deduplicated_revision, revision);
    assert!(
        core.command(Command::DeduplicatePlaylist {
            playlist_id: 1,
            expected_revision: revision,
        })
        .is_err()
    );
    core.command(Command::DeduplicatePlaylist {
        playlist_id: 1,
        expected_revision: deduplicated_revision,
    })
    .unwrap();
    assert_eq!(
        core.state.library.playlist_entry_revisions[&1],
        deduplicated_revision
    );
    assert!(
        core.command(Command::DeduplicatePlaylist {
            playlist_id: 0,
            expected_revision: 0,
        })
        .is_err()
    );
}

#[test]
fn interval_queue_moves_match_stable_selection_order_and_preserve_current() {
    let (_directory, mut core) = fixture();
    let original = core.store.queue_ids().unwrap();
    let current = original[2];
    core.store.set_queue_current(Some(current)).unwrap();
    for mask in 0..(1usize << original.len()) {
        for target in (0..=original.len()).chain(std::iter::once(usize::MAX)) {
            core.store.reorder_queue(&original).unwrap();
            core.refresh_queue_tracks().unwrap();
            let selected: Vec<_> = original
                .iter()
                .enumerate()
                .filter(|(index, _)| mask & (1 << index) != 0)
                .map(|(_, &id)| id)
                .collect();
            let mut expected: Vec<_> = original
                .iter()
                .copied()
                .filter(|id| !selected.contains(id))
                .collect();
            let invalid = !selected.is_empty() && target > expected.len();
            if invalid || selected.is_empty() {
                expected = original.clone();
            } else {
                expected.splice(target..target, selected.iter().copied());
            }
            let mut requested: Vec<_> = selected.iter().rev().copied().collect();
            if let Some(&id) = selected.first() {
                requested.push(id);
            }
            let revision = core.state.queue.revision;
            let result = core.command(Command::MoveQueueEntries {
                queue_ids: requested,
                index: target,
                expected_revision: core.state.queue.structure_revision,
            });
            assert_eq!(result.is_err(), invalid, "mask={mask} target={target}");
            assert_eq!(
                core.store.queue_ids().unwrap(),
                expected,
                "mask={mask} target={target}"
            );
            assert_queue_saved(&core);
            assert_eq!(
                core.state.queue.revision,
                revision + u64::from(expected != original),
                "mask={mask} target={target}"
            );
            assert_eq!(core.state.queue.current_id, Some(current));
            assert_eq!(
                core.state.queue.current_position,
                expected.iter().position(|&id| id == current)
            );
            let ViewResponse::QueuePage(page) = core
                .view(&Query::QueuePage {
                    query: None,
                    offset: 0,
                    limit: MAX_QUERY_ROWS,
                })
                .unwrap()
            else {
                panic!("expected queue page")
            };
            assert_eq!(page.total, original.len());
            assert_eq!(page.rows.len(), expected.len());
            for (position, row) in page.rows.iter().enumerate() {
                assert_eq!(
                    (row.id, row.position),
                    (expected[position], position),
                    "mask={mask} target={target}"
                );
            }
        }
    }
}

#[test]
fn failed_queue_moves_preserve_memory_order_current_history_and_revision() {
    let (directory, mut core) = playing_fixture(3);
    core.transport.history = vec![1, 3, 5];
    core.transport.history_cursor = 2;
    let order = core.store.queue_ids().unwrap();
    let state = core.state.queue.clone();
    let generation = core.transport.generation;
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_queue_move BEFORE UPDATE OF position ON playlist_entries
             WHEN NEW.playlist_id=0 BEGIN SELECT RAISE(ABORT,'queue move rejected'); END;",
        )
        .unwrap();
    for command in [
        Command::MoveQueue {
            queue_id: 3,
            index: 0,
            expected_revision: core.state.queue.structure_revision,
        },
        Command::MoveQueueEntries {
            queue_ids: vec![5, 1, 3, 1],
            index: 1,
            expected_revision: core.state.queue.structure_revision,
        },
    ] {
        assert!(core.command(command).is_err());
        assert_eq!(core.store.queue_ids().unwrap(), order);
        assert_eq!(core.state.queue, state);
        assert_queue_saved(&core);
        assert_eq!(core.transport.generation, generation);
        assert_eq!(core.state.playback.status, PlaybackStatus::Playing);
        assert_eq!(core.transport.history, [1, 3, 5]);
        assert_eq!(core.transport.history_cursor, 2);
    }
}

#[test]
fn bulk_queue_edits_preserve_current_order_history_and_reject_invalid_ids_atomically() {
    let (_directory, mut core) = playing_fixture(3);
    progress(&mut core, 1.5, 1.5);
    core.transport.history = vec![1, 3, 5];
    core.transport.history_cursor = 2;
    let generation = core.transport.generation;
    let before = queue_entries(&core);
    for command in [
        Command::MoveQueueEntries {
            queue_ids: vec![3, 99],
            index: 0,
            expected_revision: core.state.queue.structure_revision,
        },
        Command::RemoveQueueEntries {
            queue_ids: vec![3, 99],
        },
        Command::MoveQueue {
            queue_id: 3,
            index: usize::MAX,
            expected_revision: core.state.queue.structure_revision,
        },
    ] {
        assert!(core.command(command).is_err());
        assert_eq!(queue_entries(&core), before);
        assert_eq!(core.transport.generation, generation);
        assert_eq!(core.state.playback.status, PlaybackStatus::Playing);
    }
    core.command(Command::MoveQueueEntries {
        queue_ids: vec![5, 1, 3, 1],
        index: 1,
        expected_revision: core.state.queue.structure_revision,
    })
    .unwrap();
    assert_eq!(
        queue_entries(&core),
        [(2, 2), (1, 1), (3, 2), (5, 4), (4, 3)]
    );
    assert_eq!(core.state.queue.current_id, Some(3));
    assert_eq!(core.state.queue.current_position, Some(2));
    assert_eq!(core.transport.generation, generation);
    assert_eq!(core.transport.history, [1, 3, 5]);
    core.command(Command::MoveQueueEntries {
        queue_ids: vec![1, 3, 5],
        index: core.state.queue.total - 3,
        expected_revision: core.state.queue.structure_revision,
    })
    .unwrap();
    assert_eq!(
        queue_entries(&core),
        [(2, 2), (4, 3), (1, 1), (3, 2), (5, 4)]
    );
    core.command(Command::RemoveQueueEntries {
        queue_ids: vec![1, 1],
    })
    .unwrap();
    assert_eq!(core.transport.generation, generation);
    assert_eq!(core.transport.history, [3, 5]);
    assert_eq!(core.transport.history_cursor, 1);
    core.command(Command::RemoveQueueEntries {
        queue_ids: vec![3, 3],
    })
    .unwrap();
    assert_eq!(core.state.queue.current_id, None);
    assert!(core.state.current_track().is_none());
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    assert_queue_saved(&core);
}

#[test]
fn dedup_preserves_playing_duplicate_identity_at_first_position_and_prunes_history() {
    let (_directory, mut core) = fixture();
    core.command(Command::MoveQueue {
        queue_id: 3,
        index: 4,
        expected_revision: core.state.queue.structure_revision,
    })
    .unwrap();
    playing(&mut core, 3);
    core.transport.history = vec![1, 2, 4, 3, 2, 5];
    core.transport.history_cursor = 4;
    let generation = core.transport.generation;
    core.command(Command::DeduplicateQueue).unwrap();
    assert_eq!(queue_entries(&core), [(1, 1), (3, 2), (4, 3), (5, 4)]);
    assert_eq!(core.state.queue.current_id, Some(3));
    assert_eq!(core.state.queue.current_position, Some(1));
    assert_eq!(core.transport.history, [1, 4, 3, 5]);
    assert_eq!(core.transport.history_cursor, 3);
    assert_eq!(core.transport.generation, generation);
    assert_queue_saved(&core);
}

#[test]
fn randomize_changes_order_without_changing_current_or_history() {
    use rand::SeedableRng;
    let (_directory, mut core) = playing_fixture(3);
    core.transport.history = vec![1, 3, 5];
    core.transport.history_cursor = 2;
    let generation = core.transport.generation;
    let original = core.store.queue_ids().unwrap();
    core.randomize_queue(&mut rand::rngs::StdRng::seed_from_u64(42))
        .unwrap();
    assert_ne!(core.store.queue_ids().unwrap(), original);
    assert_queue_saved(&core);
    let mut actual = core.store.queue_ids().unwrap();
    actual.sort_unstable();
    let mut expected = original;
    expected.sort_unstable();
    assert_eq!(actual, expected);
    assert_eq!(core.state.queue.current_id, Some(3));
    assert_eq!(core.transport.history, [1, 3, 5]);
    assert_eq!(core.transport.history_cursor, 2);
    assert_eq!(core.transport.generation, generation);
}

#[test]
fn empty_and_singleton_queue_edits_are_valid_and_empty_bulk_requests_are_no_ops() {
    let (_directory, mut core) = fixture();
    let before = core.state.queue.clone();
    core.command(Command::RemoveQueueEntries { queue_ids: vec![] })
        .unwrap();
    core.command(Command::MoveQueueEntries {
        queue_ids: vec![],
        index: usize::MAX,
        expected_revision: core.state.queue.structure_revision,
    })
    .unwrap();
    assert_eq!(core.state.queue, before);
    for singleton in [false, true] {
        core.command(Command::ClearQueue).unwrap();
        if singleton {
            core.enqueue(&[2]).unwrap();
        }
        let before = core.store.queue_ids().unwrap();
        core.command(Command::RandomizeQueue).unwrap();
        core.command(Command::DeduplicateQueue).unwrap();
        assert_eq!(core.store.queue_ids().unwrap(), before);
    }
}

#[test]
fn invalid_playlist_play_keeps_the_current_playback_and_queue() {
    let (_directory, mut core) = playing_fixture(1);
    let empty = core.store.create_playlist("Empty").unwrap();
    let before = core.state.queue.clone();
    let ids = core.store.queue_ids().unwrap();
    for (playlist_id, expected) in [
        (0, "Playlist not found"),
        (i64::MAX, "Playlist not found"),
        (empty, "Playlist is empty"),
    ] {
        let error = core
            .command(Command::PlayPlaylist { playlist_id })
            .unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        assert_eq!(core.state.playback.status, PlaybackStatus::Playing);
        assert_eq!(core.state.queue, before);
        assert_eq!(core.store.queue_ids().unwrap(), ids);
    }
    assert!(core.store.replace_queue_from_playlist(empty).is_err());
    assert_eq!(core.store.queue_ids().unwrap(), ids);
    assert_queue_saved(&core);
}

#[test]
fn failed_playlist_start_does_not_keep_an_obsolete_queue_selection() {
    let (_directory, mut core) = playing_fixture(1);
    let playlist_id = core.store.create_playlist("missing").unwrap();
    core.store.add_playlist(playlist_id, &[2]).unwrap();
    core.playlist_created(playlist_id, true).unwrap();
    let commands = recording_audio(&mut core);
    let port = audio_port(&mut core);
    let error = core
        .command(Command::PlayPlaylist { playlist_id })
        .unwrap_err();
    assert!(error.to_string().contains("2.wav"));
    assert!(matches!(
        recorded_audio(&port, &commands).as_slice(),
        [AudioCommand::StopAndSnapshot(_)]
    ));
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    assert_eq!(core.state.queue.current_position, Some(0));
    assert_eq!(core.state.current_track().unwrap().id, 2);
    assert_queue_saved(&core);
    missing(&mut core, Command::Resume, 2);
}

#[test]
fn collection_transfers_reject_source_changes_after_the_last_page() {
    use rivu_protocol::model::{AlbumKey, CollectionDestination, CollectionSource};
    let (_directory, mut core) = fixture();
    for track_id in [1, 2] {
        core.command(edit_album(track_id, "Album")).unwrap();
    }
    core.command(playlist_with_tracks("source", vec![2, 1]))
        .unwrap();
    core.command(playlist_with_tracks("target", vec![4]))
        .unwrap();
    let key = AlbumKey {
        directory: core.track(1).unwrap().path.parent().unwrap().into(),
        title: "Album".into(),
    };
    let album_source = CollectionSource::Album {
        key: key.clone(),
        revision: core.state.library.album_revision,
    };
    // Finish every page before changing the source; the submitted intent must
    // still be rejected rather than copy either the old IDs or the latest album.
    assert_eq!(
        core.store
            .album_tracks_page(&key, None, 0, 1)
            .unwrap()
            .rows
            .len(),
        1
    );
    assert_eq!(
        core.store
            .album_tracks_page(&key, None, 1, 1)
            .unwrap()
            .rows
            .len(),
        1
    );
    core.command(edit_album(2, "Other")).unwrap();
    let playlist_source = from_playlist(1, core.state.library.playlist_entry_revisions[&1]);
    let last_entry = playlist_entry_id(&core, 1, 1);
    let first_entry = playlist_entry_id(&core, 1, 0);
    core.command(move_entries_before(
        1,
        vec![last_entry],
        Some(first_entry),
        core.state.library.playlist_entry_revisions[&1],
    ))
    .unwrap();
    let queue = core.store.queue_ids().unwrap();
    let queue_state = core.state.queue.clone();
    let target = core.store.playlist_track_ids(2, 20).unwrap();
    let target_revision = core.state.library.playlist_entry_revisions[&2];
    for source in [album_source, playlist_source] {
        for destination in [
            CollectionDestination::Queue { insertion: None },
            to_playlist(2, target_revision, None),
        ] {
            assert!(core.command(transfer(source.clone(), destination)).is_err());
            assert_eq!(core.store.queue_ids().unwrap(), queue);
            assert_eq!(core.state.queue, queue_state);
            assert_eq!(core.store.playlist_track_ids(2, 20).unwrap(), target);
            assert_eq!(
                core.state.library.playlist_entry_revisions[&2],
                target_revision
            );
        }
    }
}

#[test]
fn collection_transfers_keep_source_order_and_existing_occurrences() {
    use rivu_protocol::model::{CollectionDestination, CollectionInsertion};
    let (_directory, mut core) = fixture();
    core.command(playlist_with_tracks("source", vec![4, 2, 1]))
        .unwrap();
    let source = from_playlist(1, core.state.library.playlist_entry_revisions[&1]);
    let current = core.store.queue_id_at(2).unwrap().unwrap();
    core.state.queue.current_id = Some(current);
    core.save_queue().unwrap();
    core.command(transfer(
        source.clone(),
        CollectionDestination::Queue {
            insertion: Some(CollectionInsertion {
                index: 1,
                revision: core.state.queue.structure_revision,
            }),
        },
    ))
    .unwrap();
    assert_eq!(
        queue_entries(&core)
            .iter()
            .map(|&(_, track)| track)
            .collect::<Vec<_>>(),
        [1, 4, 2, 1, 2, 2, 3, 4]
    );
    assert_eq!(core.state.queue.current_id, Some(current));
    assert_eq!(core.state.queue.current_position, Some(5));
    core.command(playlist_with_tracks("target", vec![2, 3]))
        .unwrap();
    core.command(transfer(
        source,
        to_playlist(2, core.state.library.playlist_entry_revisions[&2], Some(1)),
    ))
    .unwrap();
    assert_eq!(
        core.store.playlist_track_ids(2, 20).unwrap(),
        [2, 4, 2, 1, 3]
    );
}

#[test]
fn committed_playlist_creation_registers_tokens_and_refreshes_count() {
    for has_members in [false, true] {
        let (_directory, mut core) = fixture();
        let before = core.state.query_revisions();
        let command = if has_members {
            playlist_with_tracks("Committed", vec![2, 3])
        } else {
            Command::CreatePlaylist {
                name: "Committed".into(),
            }
        };
        core.command(command).unwrap();
        assert_eq!(core.state.library.playlist_total, 1);
        assert!(core.state.library.playlist_entry_revisions.contains_key(&1));
        assert_ne!(core.state.library.playlist_entry_revisions[&1], 0);
        assert_eq!(core.state.library.playlist_revision, before.playlist + 1);
        assert_eq!(
            core.state.library.duplicate_members_revision,
            before.duplicate_members + u64::from(has_members)
        );
        assert_eq!(
            core.store.playlist_track_ids(1, 20).unwrap(),
            if has_members { vec![2, 3] } else { vec![] }
        );
    }
}

#[test]
fn regular_playlist_lifecycle_recounts_after_unrefreshed_catalog_creation() {
    for delete in [false, true] {
        let (_directory, mut core) = fixture();
        core.create_playlist("Existing".into()).unwrap();
        // Model a confirmed import whose prepared count was never accepted.
        let imported = core
            .store
            .create_playlist_with_tracks("Imported", &[1])
            .unwrap();
        core.advance_playlist_entry_revision(imported);
        core.invalidate_playlist_creation(true);
        assert_eq!(core.state.library.playlist_total, 1);

        if delete {
            core.delete_playlist(imported).unwrap();
        } else {
            core.create_playlist("New".into()).unwrap();
        }
        let expected = if delete { 1 } else { 3 };
        assert_eq!(core.state.library.playlist_total, expected);
        assert!(!core.projections.playlist_total);
    }
}

#[test]
fn stale_queue_recovery_retries_projection_and_prunes_shuffle_history_without_replacing_audio() {
    let (directory, mut core) = fixture();
    let track = core.track(1).unwrap();
    write_pcm_frames(&track.path, 1);
    super::playback::scan_written_source(&mut core, track.path, |_| {});
    pending(&mut core, 1);
    let source = core
        .transport
        .session
        .as_ref()
        .unwrap()
        .source
        .as_ref()
        .unwrap();
    let source_facts = (
        source.0.id,
        source.0.path.clone(),
        source.0.file_size,
        source.0.modified_ns,
    );
    core.transport.history = vec![1, 2, 3, 4, 5];
    core.transport.history_cursor = 4;
    let connection = committed_queue_scalar_refresh_failure(&mut core, directory.path());
    let generation = core.transport.generation;
    let revision = core.state.queue.revision;
    let commands = recording_audio(&mut core);
    assert!(core.ensure_queue_control_ready().is_err());
    assert!(core.transport.projection_stale);
    assert_eq!(core.transport.history, [1, 4, 5]);
    assert_eq!(core.transport.history_cursor, 2);
    repair_queue_scalar(&connection);
    connection
        .execute_batch("UPDATE tracks SET channels='unreadable' WHERE id=1;")
        .unwrap();
    // This raw SQL fault bypasses Store's mutation-owned cache invalidation.
    // Evict the surviving track so recovery actually decodes the corrupt row.
    core.store.invalidate_caches();
    assert!(core.ensure_queue_control_ready().is_err());
    assert_eq!(core.store.queue_ids().unwrap(), [1, 4, 5]);
    assert_eq!(core.transport.history, [1, 4, 5]);
    assert_eq!(core.transport.history_cursor, 2);
    connection
        .execute_batch("UPDATE tracks SET channels=2 WHERE id=1;")
        .unwrap();
    core.ensure_queue_control_ready().unwrap();
    assert!(!core.transport.projection_stale);
    assert_eq!(core.state.queue.total, 3);
    assert_eq!(core.state.queue.current_id, Some(1));
    assert_eq!(core.state.current_track().unwrap().id, 1);
    assert_eq!(core.state.queue.revision, revision);
    assert_eq!(core.transport.generation, generation);
    assert_eq!(core.state.playback.status, PlaybackStatus::Playing);
    assert_eq!(core.transport.session.as_ref().unwrap().loaded_track.id, 1);
    let source = core
        .transport
        .session
        .as_ref()
        .unwrap()
        .source
        .as_ref()
        .unwrap();
    assert_eq!(
        (
            source.0.id,
            source.0.path.clone(),
            source.0.file_size,
            source.0.modified_ns
        ),
        source_facts
    );
    assert!(recorded_audio(&audio_port(&mut core), &commands).is_empty());
}

#[test]
fn stale_queue_does_not_block_pause_toggle_pause_or_stop() {
    let (directory, mut core) = pending_fixture(1);
    let _connection = committed_queue_scalar_refresh_failure(&mut core, directory.path());
    let _commands = recording_audio(&mut core);
    core.command(Command::Pause).unwrap();
    assert_eq!(core.state.playback.status, PlaybackStatus::Paused);
    // Resume of an existing owner is independent of queue identity recovery.
    core.command(Command::Toggle).unwrap();
    assert_eq!(core.state.playback.status, PlaybackStatus::Playing);
    core.command(Command::Toggle).unwrap();
    assert_eq!(core.state.playback.status, PlaybackStatus::Paused);
    core.command(Command::Stop).unwrap();
    assert_eq!(core.state.playback.status, PlaybackStatus::Stopped);
    assert!(core.transport.projection_stale);
}

#[test]
fn queue_queries_recover_committed_structure_before_reply_without_replaying_mutations() {
    use rivu_protocol::model::QueueIdentity;

    for worker in [false, true] {
        for kind in [
            "page",
            "batch",
            "identity-page",
            "identity-batch",
            "locations",
        ] {
            let (directory, mut core) = pending_fixture(5);
            let identity_batch = (kind == "identity-batch").then(|| {
                let ViewResponse::QueueIdentityPage(page) = core
                    .view(&Query::QueueIdentityPage {
                        query: None,
                        offset: 0,
                        limit: 1,
                    })
                    .unwrap()
                else {
                    panic!("expected identity page")
                };
                Query::QueueIdentityBatch {
                    query: None,
                    after: page.next.unwrap(),
                    limit: 10,
                }
            });
            let connection = committed_queue_scalar_refresh_failure(&mut core, directory.path());
            let revision = core.state.queue.revision;
            let generation = core.transport.generation;
            let commands = recording_audio(&mut core);
            core.publish();
            if worker {
                super::lifecycle::attach_read_owner(&mut core, directory.path());
            }
            let query = match kind {
                "page" => Query::QueuePage {
                    query: None,
                    offset: 0,
                    limit: 10,
                },
                "batch" => Query::QueueBatch {
                    query: None,
                    after: None,
                    limit: 10,
                    expected: Some(core.state.query_revisions()),
                },
                "identity-page" => Query::QueueIdentityPage {
                    query: None,
                    offset: 0,
                    limit: 10,
                },
                "identity-batch" => identity_batch.unwrap(),
                "locations" => Query::QueueEntryLocations {
                    query: None,
                    queue_ids: vec![1, 4, 5],
                },
                _ => unreachable!(),
            };
            for repaired in [false, true] {
                if repaired {
                    repair_queue_scalar(&connection);
                    // Recovery must reconcile runtime selection, not replace it
                    // with the database selection captured by a prior read.
                    core.store.set_queue_current(Some(1)).unwrap();
                    core.transport.selection_pending = true;
                }
                let (reply, response) = oneshot::channel();
                core.dispatch_request(Request {
                    operation: Operation::Query {
                        query: query.clone(),
                        ticket: None,
                    },
                    reply: Some(reply),
                });
                // This must be published before even a worker-backed read can
                // deliver rows, rather than recovered after submitting it.
                assert_eq!(core.shared.read().queue.total, if repaired { 3 } else { 5 });
                assert_eq!(core.transport.projection_stale, !repaired);
                let CoreResponse::Query(response) = futures::executor::block_on(async {
                    rivu_protocol::transport::timeout(Duration::from_secs(5), response)
                        .await
                        .unwrap()
                        .unwrap()
                }) else {
                    panic!("expected queue response");
                };
                assert_eq!(response.revisions.queue, revision);
                if repaired {
                    if kind == "identity-batch" {
                        assert!(matches!(response.result, Err(QueryError::RevisionChanged)));
                    } else {
                        let rows = match response.result.unwrap() {
                            ViewResponse::QueuePage(page) => {
                                assert_eq!(page.total, 3);
                                page.rows.iter().map(QueueIdentity::from).collect()
                            }
                            ViewResponse::QueueBatch(batch) => {
                                batch.rows.iter().map(QueueIdentity::from).collect()
                            }
                            ViewResponse::QueueIdentityPage(page) => {
                                assert_eq!(page.total, 3);
                                page.rows
                            }
                            ViewResponse::QueueEntryLocations(rows) => rows,
                            _ => panic!("expected queue rows"),
                        };
                        assert_eq!(rows.iter().map(|row| row.id).collect::<Vec<_>>(), [1, 4, 5]);
                    }
                    assert_eq!(core.shared.read().queue.current_id, Some(5));
                    assert_eq!(core.shared.read().queue.current_position, Some(2));
                    assert!(!core.transport.selection_pending);
                    assert_queue_saved(&core);
                } else {
                    assert!(response.result.is_err());
                }
                assert_eq!(core.store.queue_ids().unwrap(), [1, 4, 5]);
                assert_eq!(core.state.queue.revision, revision);
                assert_eq!(core.transport.generation, generation);
                assert!(recorded_audio(&audio_port(&mut core), &commands).is_empty());
            }
        }
    }
}

#[test]
fn incremental_queue_commits_recover_projection_before_previous() {
    type QueueEdit = fn(u64) -> Command;
    let cases: &[(&str, QueueEdit)] = &[
        ("INSERT", |_| Command::Enqueue { track_ids: vec![1] }),
        ("INSERT", |_| Command::EnqueueSources {
            other_tracks: false,
            directories: vec![],
            track_ids: vec![1],
        }),
        ("INSERT", |expected_revision| Command::InsertQueue {
            track_ids: vec![1],
            index: 0,
            expected_revision,
        }),
        ("INSERT", |expected_revision| Command::InsertQueueSources {
            other_tracks: false,
            directories: vec![],
            track_ids: vec![1],
            index: 0,
            expected_revision,
        }),
        ("DELETE", |_| Command::RemoveQueueEntries {
            queue_ids: vec![1, 2],
        }),
        ("UPDATE OF position", |expected_revision| {
            Command::MoveQueueEntries {
                queue_ids: vec![5],
                index: 0,
                expected_revision,
            }
        }),
        ("UPDATE OF position", |_| Command::RandomizeQueue),
    ];
    for &(event, command) in cases {
        let (directory, mut core) = fixture();
        core.state.queue.current_id = Some(5);
        core.save_queue().unwrap();
        core.refresh_queue_tracks().unwrap();
        let command = command(core.state.queue.structure_revision);
        let append = matches!(command, Command::Enqueue { .. });
        let connection = fail_queue_projection_after(directory.path(), event);
        let commands = recording_audio(&mut core);
        // Seed randomization so the mutation is deterministic, not a possible no-op.
        if matches!(command, Command::RandomizeQueue) {
            use rand::SeedableRng;
            assert!(
                core.randomize_queue(&mut rand::rngs::StdRng::seed_from_u64(42))
                    .is_err()
            );
        } else {
            assert!(core.command(command).is_err());
        }
        assert!(core.transport.projection_stale);
        if append {
            assert_eq!(core.store.queue_ids().unwrap(), [1, 2, 3, 4, 5, 6]);
        }
        assert!(core.command(Command::Previous).is_err());
        assert!(recorded_audio(&audio_port(&mut core), &commands).is_empty());
        repair_queue_projection(&connection);
        if append {
            core.ensure_queue_control_ready().unwrap();
            assert_eq!(core.state.queue.total, 6);
            assert_eq!(core.state.queue.current_id, Some(5));
            assert_eq!(core.state.queue.current_position, Some(4));
            assert_eq!(core.store.queue_ids().unwrap(), [1, 2, 3, 4, 5, 6]);
            assert_queue_saved(&core);
        }
        let ids = core.store.queue_ids().unwrap();
        let position = ids.iter().position(|&id| id == 5).unwrap();
        let expected = ids[position.saturating_sub(1)];
        core.command(Command::Previous).unwrap();
        assert_eq!(core.state.queue.current_id, Some(expected));
        assert_eq!(core.state.queue.total, ids.len());
        assert_eq!(core.store.queue_ids().unwrap(), ids);
        assert_queue_saved(&core);
    }
}

#[test]
fn removal_projection_failure_recovers_two_entry_position_and_shuffle_history() {
    for shuffle in [false, true] {
        let (directory, mut core) = fixture();
        core.command(Command::RemoveQueue { queue_id: 5 }).unwrap();
        core.state.queue.current_id = Some(4);
        core.save_queue().unwrap();
        core.refresh_queue_tracks().unwrap();
        edit_preferences(&mut core, |config| config.shuffle = shuffle);
        core.transport.history = vec![3, 1, 2, 4];
        core.transport.history_cursor = 4;
        let connection = fail_queue_projection_after(directory.path(), "DELETE");
        let _commands = recording_audio(&mut core);
        assert!(
            core.command(Command::RemoveQueueEntries {
                queue_ids: vec![1, 2]
            })
            .is_err()
        );
        assert_eq!(core.store.queue_ids().unwrap(), [3, 4]);
        assert!(core.command(Command::Previous).is_err());
        repair_queue_projection(&connection);
        core.command(Command::Previous).unwrap();
        assert_eq!(core.state.queue.current_id, Some(3));
        assert_eq!(core.state.queue.current_position, Some(0));
        assert_eq!(core.state.queue.total, 2);
        assert!(!core.transport.history.contains(&1));
        assert!(!core.transport.history.contains(&2));
        assert_queue_saved(&core);
    }
}

#[test]
fn delayed_queue_projection_preserves_pending_selection_at_its_committed_position() {
    let (directory, mut core) = fixture();
    core.state.queue.current_id = Some(1);
    core.save_queue().unwrap();
    let delayed = core.read_queue_projection();
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection.execute_batch(
        "CREATE TRIGGER reject_queue_selection BEFORE UPDATE OF current_queue_entry_id ON rivu_meta
         BEGIN SELECT RAISE(ABORT,'selection rejected'); END;",
    ).unwrap();
    core.state.queue.current_id = Some(3);
    assert!(core.save_queue().is_err());
    assert!(core.transport.selection_pending);
    connection
        .execute_batch("DROP TRIGGER reject_queue_selection")
        .unwrap();
    core.store.reorder_queue(&[5, 3, 1, 2, 4]).unwrap();
    core.accept_queue_projection(delayed).unwrap();
    assert!(!core.transport.selection_pending);
    assert!(!core.transport.projection_stale);
    assert_eq!(core.state.queue.current_id, Some(3));
    assert_eq!(core.state.queue.current_position, Some(1));
    assert_queue_saved(&core);
}

#[test]
fn delayed_projection_cannot_replace_a_selection_already_saved_after_its_read() {
    let (_directory, mut core) = fixture();
    core.state.queue.current_id = Some(1);
    core.save_queue().unwrap();
    let delayed = core.read_queue_projection();
    core.start_with_status(3, QueueHistory::Record, PlaybackStatus::Stopped)
        .unwrap();
    assert!(!core.transport.selection_pending);
    core.accept_queue_projection(delayed).unwrap();
    assert_eq!(core.state.queue.current_id, Some(3));
    assert_eq!(core.state.queue.current_position, Some(2));
    assert_eq!(core.state.current_track().unwrap().id, 2);
    assert_queue_saved(&core);
}

#[test]
fn stale_queue_move_indices_are_rejected_without_changing_order() {
    let (_directory, mut core) = fixture();
    let observed = core.state.queue.structure_revision;
    core.command(Command::MoveQueue {
        queue_id: 3,
        index: 0,
        expected_revision: observed,
    })
    .unwrap();
    let order = core.store.queue_ids().unwrap();
    let revision = core.state.queue.structure_revision;
    assert_ne!(revision, observed);
    for command in [
        Command::MoveQueue {
            queue_id: 3,
            index: 2,
            expected_revision: observed,
        },
        Command::MoveQueueEntries {
            queue_ids: vec![3],
            index: 2,
            expected_revision: observed,
        },
    ] {
        assert!(
            core.command(command)
                .unwrap_err()
                .to_string()
                .contains("Queue structure revision changed")
        );
        assert_eq!(core.store.queue_ids().unwrap(), order);
        assert_eq!(core.state.queue.structure_revision, revision);
    }
    core.command(Command::SetPlayCount {
        track_id: 1,
        play_count: 7,
    })
    .unwrap();
    assert_eq!(core.state.queue.structure_revision, revision);
    assert_ne!(core.state.queue.revision, revision);
    core.command(Command::MoveQueueEntries {
        queue_ids: vec![3],
        index: 2,
        expected_revision: revision,
    })
    .unwrap();
    assert_eq!(core.store.queue_ids().unwrap()[2], 3);
}

#[test]
fn single_and_batch_queue_moves_share_post_removal_bounds() {
    for batch in [false, true] {
        let (_directory, mut core) = fixture();
        let before = core.store.queue_ids().unwrap();
        let revision = core.state.queue.structure_revision;
        let command = |index| {
            if batch {
                Command::MoveQueueEntries {
                    queue_ids: vec![before[0]],
                    index,
                    expected_revision: revision,
                }
            } else {
                Command::MoveQueue {
                    queue_id: before[0],
                    index,
                    expected_revision: revision,
                }
            }
        };
        for index in [before.len(), usize::MAX] {
            assert!(core.command(command(index)).is_err());
            assert_eq!(core.store.queue_ids().unwrap(), before);
            assert_eq!(core.state.queue.structure_revision, revision);
        }
        core.command(command(before.len() - 1)).unwrap();
        let mut expected = before[1..].to_vec();
        expected.push(before[0]);
        assert_eq!(core.store.queue_ids().unwrap(), expected);
    }
}

#[test]
fn clear_and_dedup_commits_recover_without_replaying_mutation() {
    for clear in [false, true] {
        let (directory, mut core) = fixture();
        let connection = fail_queue_projection_after(directory.path(), "DELETE");
        let revision = core.state.queue.revision;
        let _commands = recording_audio(&mut core);
        assert!(
            core.command(if clear {
                Command::ClearQueue
            } else {
                Command::DeduplicateQueue
            })
            .is_err()
        );
        let saved = core.store.queue_ids().unwrap();
        assert!(saved.len() < 5);
        assert_eq!(core.state.queue.revision, revision + 1);
        assert!(core.transport.projection_stale);
        repair_queue_projection(&connection);
        core.ensure_queue_control_ready().unwrap();
        assert_eq!(core.store.queue_ids().unwrap(), saved);
        assert_eq!(core.state.queue.total, saved.len());
        assert_eq!(core.state.queue.revision, revision + 1);
    }
}

#[test]
fn collection_enqueue_failures_distinguish_commits_without_replaying_writes() {
    for entry in ["album_transfer", "playlist_transfer"] {
        for committed in [false, true] {
            let (directory, mut core) = fixture();
            core.edit_track(1, None, None, Some("Queued album".into()), None, None)
                .unwrap();
            core.create_playlist_with_tracks("Source".into(), vec![1, 1])
                .unwrap();
            core.state.queue.current_id = Some(5);
            core.save_queue().unwrap();
            let key = AlbumKey {
                directory: directory.path().into(),
                title: "Queued album".into(),
            };
            let command = match entry {
                "album_transfer" => transfer(
                    CollectionSource::Album {
                        key,
                        revision: core.state.library.album_revision,
                    },
                    CollectionDestination::Queue { insertion: None },
                ),
                _ => transfer(
                    from_playlist(1, core.state.library.playlist_entry_revisions[&1]),
                    CollectionDestination::Queue { insertion: None },
                ),
            };
            let before = core.store.queue_ids().unwrap();
            let revision = core.state.queue.revision;
            let connection = if committed {
                fail_queue_projection_after(directory.path(), "INSERT")
            } else {
                let connection =
                    rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
                connection
                    .execute_batch(
                        "CREATE TRIGGER reject_queue_insert BEFORE INSERT ON playlist_entries
                         WHEN NEW.playlist_id=0 BEGIN SELECT RAISE(ABORT,'queue insert rejected'); END;",
                    )
                    .unwrap();
                connection
            };
            let error = core.command(command).unwrap_err().error;
            assert_eq!(
                error
                    .downcast_ref::<super::super::queue::QueueSyncError>()
                    .is_some(),
                committed,
                "{entry}: {error:#}"
            );
            assert_eq!(error.to_string().contains("do not repeat"), committed);
            assert_eq!(core.state.queue.revision, revision + u64::from(committed));
            let saved = core.store.queue_ids().unwrap();
            if committed {
                let added = if entry == "playlist_transfer" { 2 } else { 1 };
                assert_eq!(saved.len(), before.len() + added);
                assert!(core.transport.projection_stale);
                for _ in 0..2 {
                    assert!(core.ensure_queue_control_ready().is_err());
                    assert_eq!(core.store.queue_ids().unwrap(), saved);
                }
                repair_queue_projection(&connection);
            } else {
                assert_eq!(saved, before);
                assert!(!core.transport.projection_stale);
                connection
                    .execute_batch("DROP TRIGGER reject_queue_insert")
                    .unwrap();
            }
            for _ in 0..2 {
                core.ensure_queue_control_ready().unwrap();
                assert_eq!(core.store.queue_ids().unwrap(), saved);
                assert_eq!(core.state.queue.total, saved.len());
                assert_eq!(core.state.queue.current_id, Some(5));
                assert_eq!(core.state.queue.revision, revision + u64::from(committed));
            }
            assert_queue_saved(&core);
        }
    }
}
