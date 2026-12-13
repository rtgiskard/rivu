use super::*;

#[test]
fn single_append_returns_each_occurrence_and_rejects_missing_tracks() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    store
        .conn
        .execute("INSERT INTO tracks(id,path) VALUES(7,'sample')", [])
        .unwrap();
    let first = store.enqueue_track(7).unwrap();
    assert_eq!(
        store.enqueue_track(8).unwrap_err().to_string(),
        "Track 8 does not exist"
    );
    let second = store.enqueue_track(7).unwrap();
    assert_ne!(first, second);
    assert_eq!(store.queue_location(first).unwrap(), Some((7, 0)));
    assert_eq!(store.queue_location(second).unwrap(), Some((7, 1)));
}

#[test]
fn filtered_identity_batch_stops_at_the_requested_match() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    store
        .conn
        .execute_batch(
            "INSERT INTO tracks(id,path) VALUES(1,'needle'),(2,'other');
         WITH RECURSIVE positions(p) AS (VALUES(0) UNION ALL SELECT p+1 FROM positions WHERE p<2000)
         INSERT INTO playlist_entries(playlist_id,track_id,position)
         SELECT 0,CASE WHEN p IN (0,1,1000,1001) THEN 1 ELSE 2 END,p FROM positions;",
        )
        .unwrap();
    let stamp = QueryStamp::default();
    let query = Some("needle");
    let first = store.queue_identity_page(query, 0, 1, stamp).unwrap();
    assert_eq!(first.total, 4);
    let counter = SqlVmSteps::new(&store.conn);
    let early = store
        .queue_identity_batch(query, first.next.unwrap(), 1, stamp)
        .unwrap();
    let early_steps = counter.take();
    assert_eq!(early.rows[0].position, 1);
    let far = store
        .queue_identity_batch(query, early.next.unwrap(), 1, stamp)
        .unwrap();
    let gap_steps = counter.take();
    assert_eq!(far.rows[0].position, 1000);
    let last = store
        .queue_identity_batch(query, far.next.unwrap(), 16, stamp)
        .unwrap();
    let last_steps = counter.take();
    assert_eq!(last.rows[0].position, 1001);
    assert!(last.next.is_none());
    // Only the middle batch has to cross the thousand-entry gap.
    assert!(early_steps * 10 < gap_steps, "{early_steps} vs {gap_steps}");
    assert!(last_steps * 10 < gap_steps, "{last_steps} vs {gap_steps}");
}

#[test]
fn queue_identity_projections_preserve_filtered_occurrences_and_scope() {
    use rivu_protocol::model::{MAX_QUERY_ROWS, QueueIdentity};

    let store = Store::open(Path::new(":memory:")).unwrap();
    store
        .conn
        .execute_batch(
            "INSERT INTO tracks(path,artist) VALUES
             ('/music/a.wav','needle %_'),('/needle %_/b.wav','other'),('/music/NEEDLE %_.wav','other');",
        )
        .unwrap();
    store.enqueue_tracks(&[1, 2, 1, 3, 2]).unwrap();
    let ids = store.queue_ids().unwrap();
    store
        .reorder_queue(&[ids[4], ids[2], ids[1], ids[3], ids[0]])
        .unwrap();
    let (playlist, _) = store.create_playlist_from_queue("Other queue").unwrap();
    let foreign: u64 = store
        .conn
        .query_row(
            "SELECT id FROM playlist_entries WHERE playlist_id=?1 AND track_id=1 LIMIT 1",
            [playlist],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
        .try_into()
        .unwrap();

    let query = Some("NEEDLE %_");
    let expected = [
        QueueIdentity {
            id: ids[2],
            track_id: 1,
            position: 1,
            offset: 0,
        },
        QueueIdentity {
            id: ids[3],
            track_id: 3,
            position: 3,
            offset: 1,
        },
        QueueIdentity {
            id: ids[0],
            track_id: 1,
            position: 4,
            offset: 2,
        },
    ];
    let stamp = QueryStamp::default();
    let first = store.queue_identity_page(query, 0, 2, stamp).unwrap();
    let second = store.queue_identity_page(query, 2, 2, stamp).unwrap();
    assert_eq!((first.total, second.total), (3, 3));
    assert_eq!(first.rows, expected[..2]);
    assert_eq!(second.rows, expected[2..]);
    assert!(second.next.is_none());
    let after = first.next.unwrap();
    let rest = store
        .queue_identity_batch(Some("needle %_"), after, 2, stamp)
        .unwrap();
    assert_eq!(rest.rows, second.rows);
    assert!(rest.next.is_none());
    for limit in [0, MAX_QUERY_ROWS + 1] {
        assert!(
            store
                .queue_identity_batch(query, after, limit, stamp)
                .is_err()
        );
    }
    assert!(matches!(
        store
            .queue_identity_batch(Some("other"), after, 1, stamp)
            .unwrap_err()
            .downcast_ref::<rivu_protocol::response::QueryError>(),
        Some(rivu_protocol::response::QueryError::RevisionChanged)
    ));
    assert!(
        store
            .queue_identity_page(query, 3, 1, stamp)
            .unwrap()
            .rows
            .is_empty()
    );

    let locations = store
        .queue_entry_locations(query, &[ids[0], foreign, ids[1], ids[2], ids[0], u64::MAX])
        .unwrap();
    assert_eq!(locations, [expected[0], expected[2]]);
    assert_eq!(
        store.queue_entry_locations(query, &[ids[0]]).unwrap(),
        [expected[2]]
    );
    assert!(
        store
            .queue_entry_locations(query, &[foreign])
            .unwrap()
            .is_empty()
    );
    assert!(store.queue_entry_locations(query, &[]).unwrap().is_empty());
    assert!(
        store
            .queue_entry_locations(query, &[ids[0]; MAX_QUERY_ROWS + 1])
            .is_err()
    );

    let unfiltered = store.queue_identity_page(None, 4, 1, stamp).unwrap();
    assert_eq!(unfiltered.total, 5);
    assert_eq!(
        unfiltered.rows,
        [QueueIdentity {
            offset: 4,
            ..expected[2]
        }]
    );
    assert_eq!(
        store
            .queue_entry_locations(None, &[foreign, ids[0]])
            .unwrap(),
        unfiltered.rows
    );
}

#[test]
fn persistent_queue_accepts_entire_large_library_pages_restarts_and_saves_playlist_in_sql() {
    fs::create_dir_all(".cache").unwrap();
    let directory = tempfile::tempdir_in(".cache").unwrap();
    let path = directory.path().join("library.db");
    let store = Store::open(&path).unwrap();
    store.conn.execute_batch("WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<200000) INSERT INTO tracks(path,title) SELECT '/music/'||n||'.wav','Track '||n FROM ids;").unwrap();
    store
        .enqueue_sources(&[PathBuf::from("/music")], &[], None)
        .unwrap();
    let state = store.queue_projection().unwrap();
    assert_eq!(state.total, 200_000);
    assert!(serde_json::to_vec(&state).unwrap().len() < 160);
    let last = store.queue_page(None, 199_936, 256).unwrap();
    assert_eq!(last.rows.len(), 64);
    assert_eq!(last.rows[63].position, 199_999);
    assert_eq!(last.rows[63].track.id, 200_000);
    assert!(
        store
            .queue_page(None, 200_000, 256)
            .unwrap()
            .rows
            .is_empty()
    );
    let first = store
        .queue_batch(None, None, 256, QueryStamp::default())
        .unwrap();
    let second = store
        .queue_batch(None, first.next, 256, QueryStamp::default())
        .unwrap();
    assert_eq!(second.rows[0].position, 256);
    let current = last.rows[63].id;
    store.set_queue_current(Some(current)).unwrap();
    let (playlist, has_members) = store.create_playlist_from_queue("All").unwrap();
    assert!(has_members);
    assert_eq!(
        store
            .playlist_entries_page(playlist, None, 199_999, 1)
            .unwrap()
            .total,
        200_000
    );
    drop(store);
    let store = Store::open(&path).unwrap();
    let before = store.queue_projection().unwrap();
    assert_eq!(before.current_id, Some(current));
    assert_eq!(before.current_position, Some(199_999));
    assert_eq!(before.total, 200_000);
    assert!(store.enqueue_tracks(&[1, 999_999]).is_err());
    assert_eq!(store.queue_projection().unwrap(), before);
    assert!(store.queue_entry_locations(None, &[current; 257]).is_err());
    store
        .conn
        .execute("INSERT INTO tracks(path) VALUES('/music/later.wav')", [])
        .unwrap();
    assert_eq!(store.queue_projection().unwrap().total, 200_000);
}

#[test]
fn queue_interval_deletion_preserves_survivors_positions_and_current_identity() {
    for removed in [
        vec![],
        vec![0],
        vec![4],
        vec![8],
        vec![1, 3, 6],
        vec![1, 2, 3],
        vec![6, 7, 8],
        vec![0, 1, 4, 5, 8],
        (0..9).collect(),
    ] {
        let store = Store::open(Path::new(":memory:")).unwrap();
        store
            .conn
            .execute("INSERT INTO tracks(path) VALUES('/music/a.wav')", [])
            .unwrap();
        store.enqueue_tracks(&[1; 9]).unwrap();
        let ids = store.queue_ids().unwrap();
        store.set_queue_current(Some(ids[4])).unwrap();
        let mut requested: Vec<_> = removed.iter().rev().map(|&index| ids[index]).collect();
        if let Some(&id) = requested.first() {
            requested.push(id);
        }
        if removed == [0] {
            // Reject a mixed selection, then retry with just the valid occurrence.
            let before = store.queue_projection().unwrap();
            assert!(store.remove_queue_entries(&[ids[0], 9999]).is_err());
            assert_eq!(store.queue_projection().unwrap(), before);
            assert_eq!(store.queue_ids().unwrap(), ids);
        }
        store.remove_queue_entries(&requested).unwrap();
        let expected: Vec<_> = ids
            .iter()
            .enumerate()
            .filter(|(index, _)| !removed.contains(index))
            .map(|(_, &id)| id)
            .collect();
        let page = store.queue_page(None, 0, 9).unwrap();
        assert_eq!(page.total, expected.len());
        assert_eq!(page.rows.len(), expected.len());
        for (position, (row, &id)) in page.rows.iter().zip(&expected).enumerate() {
            assert_eq!((row.id, row.position), (id, position));
        }
        let state = store.queue_projection().unwrap();
        assert_eq!(
            state.current_id,
            expected.contains(&ids[4]).then_some(ids[4])
        );
        assert_eq!(
            state.current_position,
            expected.iter().position(|&id| id == ids[4])
        );
    }
}

#[test]
fn queue_dedup_compacts_original_slots_while_retaining_any_playing_occurrence() {
    let tracks = [1, 2, 1, 3, 2, 1, 4, 3];
    for current in 0..tracks.len() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        store
            .conn
            .execute_batch("INSERT INTO tracks(path) VALUES('/a'),('/b'),('/c'),('/d');")
            .unwrap();
        store.enqueue_tracks(&tracks).unwrap();
        let ids = store.queue_ids().unwrap();
        store.set_queue_current(Some(ids[current])).unwrap();
        let expected: Vec<_> = [1, 2, 3, 4]
            .into_iter()
            .map(|track| {
                if tracks[current] == track {
                    ids[current]
                } else {
                    ids[tracks.iter().position(|&id| id == track).unwrap()]
                }
            })
            .collect();
        store.deduplicate_queue().unwrap();
        let rows = store.queue_page(None, 0, 8).unwrap().rows;
        assert_eq!(
            rows.iter()
                .map(|row| (row.id, row.track.id, row.position))
                .collect::<Vec<_>>(),
            expected
                .iter()
                .enumerate()
                .map(|(position, &id)| (id, position as i64 + 1, position))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            store.queue_projection().unwrap().current_id,
            Some(ids[current])
        );
        assert_eq!(
            store.queue_projection().unwrap().current_position,
            expected.iter().position(|&id| id == ids[current])
        );
    }
}

#[test]
fn queue_dedup_uses_first_position_not_allocation_order_and_track_deletes_remove_references() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    store
        .apply_scan(&scan(vec![
            rec("/music/a.wav", "a", "A", 1.),
            rec("/music/b.wav", "b", "B", 1.),
        ]))
        .unwrap();
    store.enqueue_tracks(&[1, 2, 1]).unwrap();
    let ids = store.queue_ids().unwrap();
    store.reorder_queue(&[ids[2], ids[1], ids[0]]).unwrap();
    store.deduplicate_queue().unwrap();
    assert_eq!(store.queue_ids().unwrap(), [ids[2], ids[1]]);
    let (playlist, has_members) = store.create_playlist_from_queue("First order").unwrap();
    assert!(has_members);
    assert_eq!(store.playlist_track_ids(playlist, 2).unwrap(), [1, 2]);
    store.set_queue_current(Some(ids[2])).unwrap();
    let before = store.queue_projection().unwrap();
    assert!(store.remove_tracks(&[1, 999]).is_err());
    assert_eq!(store.queue_projection().unwrap(), before);
    store.remove_tracks(&[1, 1]).unwrap();
    assert_eq!(store.queue_ids().unwrap(), [ids[1]]);
    assert_eq!(store.queue_projection().unwrap().current_id, None);
    assert_eq!(store.queue_page(None, 0, 1).unwrap().rows[0].position, 0);
    assert_eq!(store.playlist_track_ids(playlist, 2).unwrap(), [2]);
    store
        .conn
        .execute("UPDATE tracks SET missing=1 WHERE id=2", [])
        .unwrap();
    store.remove_missing_tracks().unwrap();
    assert_eq!(store.queue_projection().unwrap().total, 0);
    assert_eq!(
        store
            .playlist_entries_page(playlist, None, 0, 1)
            .unwrap()
            .total,
        0
    );
}
