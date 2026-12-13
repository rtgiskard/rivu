use super::queue_playlists::{append_tracks, playlist_page, playlist_with_tracks};
use super::*;
use rivu_protocol::model::{
    AlbumKey, CollectionDestination, CollectionInsertion, CollectionSource,
};

pub(super) fn from_playlist(playlist_id: i64, revision: u64) -> CollectionSource {
    CollectionSource::Playlist {
        playlist_id,
        revision,
    }
}

pub(super) fn to_playlist(
    playlist_id: i64,
    revision: u64,
    index: Option<u64>,
) -> CollectionDestination {
    CollectionDestination::Playlist {
        playlist_id,
        revision,
        index,
    }
}

pub(super) fn transfer(source: CollectionSource, destination: CollectionDestination) -> Command {
    Command::TransferCollection {
        source,
        destination,
    }
}

fn album_query(core: &Core) -> Query {
    Query::AlbumTracks {
        key: AlbumKey {
            directory: core.track(1).unwrap().path.parent().unwrap().into(),
            title: "Album".into(),
        },
        query: None,
        offset: 0,
        limit: 20,
    }
}

fn playlist_query(playlist_id: i64) -> Query {
    Query::PlaylistEntries {
        playlist_id,
        query: None,
        offset: 0,
        limit: 20,
    }
}

fn collection_fixture() -> (tempfile::TempDir, Core) {
    let (directory, mut core) = fixture();
    for track_id in [1, 2] {
        core.command(edit_album(track_id, "Album")).unwrap();
    }
    for (name, track_ids) in [
        ("source", vec![2, 1]),
        ("target", vec![4]),
        ("unrelated", vec![3]),
    ] {
        core.command(playlist_with_tracks(name, track_ids)).unwrap();
    }
    (directory, core)
}

#[test]
fn album_actions_reject_stale_and_empty_albums_without_mutating() {
    let (_directory, mut core) = collection_fixture();
    let query = album_query(&core);
    let response = core.query_response(&query);
    response.result.unwrap();
    let Query::AlbumTracks { key, .. } = query else {
        unreachable!();
    };
    core.command(edit_album(1, "Moved album")).unwrap();

    let revisions = core.state.query_revisions();
    let playlists = core.store.playlist_ids().unwrap();
    for (key, revision, message) in [
        (key.clone(), response.revisions.album, "Reselect the album"),
        (
            AlbumKey {
                title: "Missing album".into(),
                ..key
            },
            revisions.album,
            "Album is empty",
        ),
    ] {
        for command in [
            Command::SetAlbumFavorite {
                key: key.clone(),
                revision,
                favorite: true,
            },
            Command::CreatePlaylistFromAlbum {
                key,
                revision,
                name: "New playlist".into(),
            },
        ] {
            let error = core.command(command).unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
            assert_eq!(core.state.query_revisions(), revisions);
            assert_eq!(core.store.playlist_ids().unwrap(), playlists);
            assert!(!core.track(1).unwrap().favorite);
            assert!(!core.track(2).unwrap().favorite);
        }
    }
}

#[test]
fn album_actions_use_all_members_instead_of_the_visible_page() {
    let (_directory, mut core) = collection_fixture();
    let Query::AlbumTracks { key, .. } = album_query(&core) else {
        unreachable!();
    };
    let query = Query::AlbumTracks {
        key: key.clone(),
        query: Some("Track 2".into()),
        offset: 0,
        limit: 1,
    };
    let response = core.query_response(&query);
    let ViewResponse::AlbumTracks(page) = response.result.unwrap() else {
        unreachable!();
    };
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].title, "Track 2");
    core.command(Command::SetAlbumFavorite {
        key: key.clone(),
        revision: response.revisions.album,
        favorite: true,
    })
    .unwrap();
    for (id, favorite) in [(1, true), (2, true), (3, false), (4, false)] {
        assert_eq!(core.track(id).unwrap().favorite, favorite);
    }

    let updated = core.query_response(&query);
    assert_eq!(updated.revisions.album, response.revisions.album);
    assert_ne!(updated.revisions.library, response.revisions.library);
    let ViewResponse::AlbumTracks(page) = updated.result.unwrap() else {
        unreachable!();
    };
    assert!(page.rows[0].favorite);
    core.command(Command::CreatePlaylistFromAlbum {
        key,
        revision: response.revisions.album,
        name: "Whole album".into(),
    })
    .unwrap();
    let playlist_id = *core.store.playlist_ids().unwrap().last().unwrap();
    let page = playlist_page(&core, playlist_id, 20);
    assert_eq!(page.total, 2);
    assert_eq!(
        page.rows.iter().map(|row| row.track_id).collect::<Vec<_>>(),
        vec![1, 2],
    );
}

#[test]
fn core_source_changes_reject_collection_transfers_without_destination_changes() {
    for album in [true, false] {
        let (_directory, mut core) = collection_fixture();
        let query = if album {
            album_query(&core)
        } else {
            playlist_query(1)
        };
        let response = core.query_response(&query);
        response.result.unwrap();
        let source = if let Query::AlbumTracks { key, .. } = query {
            core.command(edit_album(1, "Changed album")).unwrap();
            CollectionSource::Album {
                key,
                revision: response.revisions.album,
            }
        } else {
            core.command(append_tracks(1, vec![3])).unwrap();
            from_playlist(1, response.revisions.playlist_entries.unwrap().revision)
        };
        let queue = core.store.queue_page(None, 0, 20).unwrap();
        let queue_state = core.state.queue.clone();
        let target = playlist_page(&core, 2, 20);
        let target_revision = core.state.library.playlist_entry_revisions[&2];
        for destination in [
            CollectionDestination::Queue { insertion: None },
            CollectionDestination::Queue {
                insertion: Some(CollectionInsertion {
                    index: 1,
                    revision: queue_state.structure_revision,
                }),
            },
            to_playlist(2, target_revision, Some(0)),
        ] {
            assert!(core.command(transfer(source.clone(), destination)).is_err());
            assert_eq!(core.store.queue_page(None, 0, 20).unwrap(), queue);
            assert_eq!(core.state.queue, queue_state);
            assert_eq!(playlist_page(&core, 2, 20), target);
            assert_eq!(
                core.state.library.playlist_entry_revisions[&2],
                target_revision
            );
        }
    }
}

#[test]
fn collection_transfer_rollback_preserves_all_tokens_and_rows() {
    let (directory, mut core) = collection_fixture();
    let before = core.state.query_revisions();
    let scopes = core.state.library.playlist_entry_revisions.clone();
    let queue = core.store.queue_page(None, 0, 20).unwrap();
    let target = playlist_page(&core, 2, 20);
    let connection = rusqlite::Connection::open(directory.path().join("library.db")).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_transfer BEFORE INSERT ON playlist_entries
         WHEN NEW.playlist_id=0 AND NEW.track_id=1 BEGIN SELECT RAISE(ABORT,'queue insertion refused'); END;
         CREATE TRIGGER reject_playlist_transfer BEFORE INSERT ON playlist_entries
         WHEN NEW.playlist_id=2 AND NEW.track_id=1
         BEGIN SELECT RAISE(ABORT,'playlist insertion refused'); END;",
        )
        .unwrap();
    for (destination, failure_marker) in [
        (
            CollectionDestination::Queue { insertion: None },
            "queue insertion refused",
        ),
        (
            to_playlist(2, scopes[&2], None),
            "playlist insertion refused",
        ),
    ] {
        let error = core
            .command(transfer(from_playlist(1, scopes[&1]), destination))
            .unwrap_err();
        assert!(format!("{error:#}").contains(failure_marker));
        assert_eq!(core.state.query_revisions(), before);
        assert!(Arc::ptr_eq(
            &core.state.library.playlist_entry_revisions,
            &scopes
        ));
        assert_eq!(core.store.queue_page(None, 0, 20).unwrap(), queue);
        assert_eq!(playlist_page(&core, 2, 20), target);
    }
}

#[test]
fn core_destination_changes_reject_stale_collection_intents() {
    let (_directory, mut core) = collection_fixture();
    let source_revision = core.state.library.playlist_entry_revisions[&1];
    let target_revision = core.state.library.playlist_entry_revisions[&2];
    core.command(append_tracks(2, vec![3])).unwrap();
    let target = playlist_page(&core, 2, 20);
    assert!(
        core.command(transfer(
            from_playlist(1, source_revision),
            to_playlist(2, target_revision, Some(0))
        ))
        .is_err()
    );
    assert_eq!(playlist_page(&core, 2, 20), target);
}

#[test]
fn collection_tokens_survive_unrelated_playlist_edits_and_repeated_transfers() {
    let (_directory, mut core) = collection_fixture();
    let source_revision = core.state.library.playlist_entry_revisions[&1];
    let album_revision = core.state.library.album_revision;
    core.command(append_tracks(3, vec![4])).unwrap();
    assert_eq!(
        core.state.library.playlist_entry_revisions[&1],
        source_revision
    );
    assert_eq!(core.state.library.album_revision, album_revision);
    let before = core.state.queue.total;
    for _ in 0..2 {
        core.command(transfer(
            from_playlist(1, source_revision),
            CollectionDestination::Queue { insertion: None },
        ))
        .unwrap();
    }
    let rows = core.store.queue_page(None, before, 20).unwrap().rows;
    assert_eq!(
        rows.iter().map(|row| row.track.id).collect::<Vec<_>>(),
        [2, 1, 2, 1]
    );
    assert_eq!(
        core.state.library.playlist_entry_revisions[&1],
        source_revision
    );
}

#[test]
fn core_queue_change_rejects_positional_collection_transfer() {
    let (_directory, mut core) = collection_fixture();
    let source_revision = core.state.library.playlist_entry_revisions[&1];
    let expected_queue = core.state.queue.structure_revision;
    core.command(Command::Enqueue { track_ids: vec![3] })
        .unwrap();
    let queue = core.store.queue_page(None, 0, 20).unwrap();
    let state = core.state.queue.clone();
    assert_ne!(state.structure_revision, expected_queue);
    assert!(
        core.command(transfer(
            from_playlist(1, source_revision),
            CollectionDestination::Queue {
                insertion: Some(CollectionInsertion {
                    index: 1,
                    revision: expected_queue
                }),
            }
        ))
        .is_err()
    );
    assert_eq!(core.store.queue_page(None, 0, 20).unwrap(), queue);
    assert_eq!(core.state.queue, state);
}

#[test]
fn core_playlist_change_rejects_stale_batch_cursor() {
    let (_directory, mut core) = collection_fixture();
    let first = core.query_response(&Query::PlaylistEntryBatch {
        playlist_id: 1,
        query: None,
        after: None,
        limit: 1,
        expected: None,
    });
    let Ok(ViewResponse::PlaylistEntryBatch(page)) = first.result else {
        panic!("Expected playlist batch")
    };
    let after = page.next;
    assert!(after.is_some());
    core.command(append_tracks(1, vec![3])).unwrap();
    let continued = core.query_response(&Query::PlaylistEntryBatch {
        playlist_id: 1,
        query: None,
        after,
        limit: 1,
        expected: Some(first.revisions),
    });
    assert_eq!(continued.result.unwrap_err(), QueryError::RevisionChanged);
    assert_ne!(
        continued.revisions.playlist_entries,
        first.revisions.playlist_entries
    );
}

#[test]
fn core_playlist_recreation_never_reuses_a_stale_lifetime_token() {
    let (_directory, mut core) = collection_fixture();
    let old = core.state.playlist_query_revisions(3);
    let token = old.playlist_entries.unwrap().revision;
    core.command(Command::DeletePlaylist { playlist_id: 3 })
        .unwrap();
    assert!(!core.state.library.playlist_entry_revisions.contains_key(&3));
    core.command(playlist_with_tracks("replacement", vec![4]))
        .unwrap();
    let replacement_id = *core.store.playlist_ids().unwrap().last().unwrap();
    assert_ne!(replacement_id, 3);
    assert!(core.state.library.playlist_entry_revisions[&replacement_id] > token);
    let queue = core.store.queue_ids().unwrap();
    assert!(
        core.command(transfer(
            from_playlist(replacement_id, token),
            CollectionDestination::Queue { insertion: None }
        ))
        .is_err()
    );
    assert_eq!(core.store.queue_ids().unwrap(), queue);
    assert_eq!(
        core.query_response(&Query::PlaylistEntryBatch {
            playlist_id: replacement_id,
            query: None,
            after: None,
            limit: 1,
            expected: Some(old),
        })
        .result
        .unwrap_err(),
        QueryError::RevisionChanged
    );
}
