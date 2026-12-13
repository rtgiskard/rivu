use super::Store;
use super::write::CLEAR_BATCH_SIZE;
use anyhow::Result;
use rivu_protocol::model::MAX_QUERY_ROWS;
use std::collections::HashSet;
use std::path::Path;

fn fixture() -> Result<Store> {
    let store = Store::open(Path::new(":memory:"))?;
    store.conn.execute_batch(
        "INSERT INTO tracks(path) VALUES('/music/a'),('/music/b'),('/music/c'),('/other/d');",
    )?;
    Ok(store)
}

fn assert_compact(store: &Store) -> Result<()> {
    let rows = store.queue_page(None, 0, MAX_QUERY_ROWS)?.rows;
    assert!(
        rows.iter()
            .enumerate()
            .all(|(index, row)| row.position == index)
    );
    Ok(())
}

#[test]
fn database_selection_moves_and_removes_duplicate_occurrences() -> Result<()> {
    let store = fixture()?;
    store.enqueue_tracks(&[1, 2, 1, 3])?;
    let ids = store.queue_ids()?;
    assert_eq!(store.queue_location(ids[2])?, Some((1, 2)));
    assert_eq!(store.queue_id_at(4)?, None);
    assert_eq!(
        store.queue_existing_ids(&[ids[0], ids[0], u64::MAX])?,
        HashSet::from([ids[0]])
    );
    assert!(
        store
            .move_queue_entries(&[ids[2], ids[0], ids[2]], usize::MAX)
            .is_err()
    );
    assert_eq!(store.queue_ids()?, ids);
    assert!(
        store
            .move_queue_entries(&[ids[2], ids[0], ids[2]], 3)
            .is_err()
    );
    assert_eq!(store.queue_ids()?, ids);
    assert!(store.move_queue_entries(&[ids[2], ids[0], ids[2]], 2)?);
    assert_eq!(store.queue_ids()?, [ids[1], ids[3], ids[0], ids[2]]);
    assert_compact(&store)?;
    assert!(store.prepare_queue_removal(&[ids[0], u64::MAX]).is_err());
    let prepared = store.prepare_queue_removal(&[ids[2], ids[2], ids[1]])?;
    assert!(store.remove_prepared_queue_entries(prepared)?);
    assert_eq!(store.queue_ids()?, [ids[3], ids[0]]);
    assert_eq!(store.queue_projection()?.total, 2);
    assert_compact(&store)
}

#[test]
fn staged_ordinal_gaps_do_not_become_position_gaps() -> Result<()> {
    let store = fixture()?;
    store.enqueue_tracks(&[2])?;
    let tx = store.conn.unchecked_transaction()?;
    tx.execute_batch("CREATE TEMP TABLE insertion_tracks(ordinal INTEGER PRIMARY KEY,track_id INTEGER NOT NULL); INSERT INTO insertion_tracks VALUES(4,1),(99,1),(1000,3);")?;
    assert_eq!(
        super::super::positions::insert_staged_tracks(&tx, 0, Some(0))?,
        3
    );
    tx.commit()?;
    assert_eq!(
        store
            .queue_page(None, 0, 10)?
            .rows
            .iter()
            .map(|row| row.track.id)
            .collect::<Vec<_>>(),
        [1, 1, 3, 2]
    );
    assert_compact(&store)
}

#[test]
fn indexed_queue_insertion_preserves_order_duplicates_and_current_occurrence() -> Result<()> {
    for index in 0..=3 {
        let store = fixture()?;
        store.enqueue_tracks(&[1, 2, 2])?;
        let original = store.queue_ids()?;
        store.set_queue_current(Some(original[2]))?;
        let inserted = store.insert_queue_tracks(&[3, 1, 3], index)?;
        assert_eq!(inserted, 3);
        let mut expected_ids = original.clone();
        expected_ids.splice(
            index..index,
            store.queue_ids()?[index..index + inserted].iter().copied(),
        );
        assert_eq!(store.queue_ids()?, expected_ids);
        let mut expected_tracks = vec![1, 2, 2];
        expected_tracks.splice(index..index, [3, 1, 3]);
        let rows = store.queue_page(None, 0, MAX_QUERY_ROWS)?.rows;
        assert_eq!(
            rows.iter().map(|row| row.track.id).collect::<Vec<_>>(),
            expected_tracks
        );
        assert!(
            rows.iter()
                .enumerate()
                .all(|(position, row)| row.position == position)
        );
        let after = store.queue_projection()?;
        assert_eq!(after.current_id, Some(original[2]));
        assert_eq!(
            after.current_position,
            Some(2 + if index <= 2 { 3 } else { 0 })
        );
    }
    Ok(())
}

#[test]
fn indexed_queue_sources_keep_union_order_and_reject_invalid_boundaries() -> Result<()> {
    let store = fixture()?;
    store.enqueue_tracks(&[4])?;
    store.insert_queue_sources(&["/music".into(), "/music".into()], &[3, 1, 3], None, 0)?;
    let state = store.queue_projection()?;
    let order = store.queue_ids()?;
    assert_eq!(
        store
            .queue_page(None, 0, 10)?
            .rows
            .iter()
            .map(|row| row.track.id)
            .collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
    for index in [state.total + 1, usize::MAX] {
        assert!(store.insert_queue_tracks(&[], index).is_err());
        assert!(store.insert_queue_sources(&[], &[], None, index).is_err());
    }
    assert!(store.insert_queue_tracks(&[1, 999], 1).is_err());
    assert!(
        store
            .insert_queue_sources(&["/music".into()], &[999], None, 1)
            .is_err()
    );
    assert_eq!(store.insert_queue_tracks(&[], state.total)?, 0);
    assert_eq!(
        store.insert_queue_sources(&["/absent".into()], &[], None, 0)?,
        0
    );
    assert_eq!(store.queue_projection()?, state);
    assert_eq!(store.queue_ids()?, order);
    Ok(())
}

#[test]
fn indexed_queue_insertions_roll_back_gap_entries_and_current() -> Result<()> {
    let store = fixture()?;
    store.enqueue_tracks(&[1, 2, 2])?;
    let order = store.queue_ids()?;
    store.set_queue_current(Some(order[2]))?;
    let before = store.queue_projection()?;
    store.conn.execute_batch("CREATE TEMP TRIGGER reject_insertion BEFORE INSERT ON playlist_entries WHEN new.playlist_id=0 AND new.track_id=3 BEGIN SELECT RAISE(ABORT,'reject entry'); END;")?;
    assert!(store.insert_queue_tracks(&[3, 3], 1).is_err());
    assert!(
        store
            .insert_queue_sources(&["/music".into()], &[], None, 1)
            .is_err()
    );
    assert_eq!(store.queue_ids()?, order);
    assert_eq!(store.queue_projection()?, before);
    store.conn.execute_batch("DROP TRIGGER reject_insertion;")?;
    assert_eq!(store.insert_queue_tracks(&[3], 1)?, 1);
    Ok(())
}

#[test]
fn structural_changes_return_effects_but_noops_do_not() -> Result<()> {
    let store = fixture()?;
    let before = store.queue_projection()?;
    assert!(!store.enqueue_tracks(&[])?);
    assert!(!store.enqueue_sources(&[], &[], None)?);
    assert!(!store.enqueue_sources(&["/absent".into()], &[], None)?);
    assert!(!store.reorder_queue(&[])?);
    assert!(!store.move_queue_entries(&[], 0)?);
    assert!(!store.remove_queue_entries(&[])?);
    assert!(!store.clear_queue()?);
    assert!(!store.deduplicate_queue()?);
    assert_eq!(store.queue_projection()?, before);

    assert!(store.enqueue_tracks(&[1, 2, 3])?);
    let ids = store.queue_ids()?;
    store.set_queue_current(Some(ids[1]))?;
    let before = store.queue_projection()?;
    assert!(!store.move_queue_entries(&[ids[1]], 1)?);
    assert!(!store.reorder_queue(&ids)?);
    assert!(!store.move_queue_entries(&[ids[1], ids[2]], 1)?);
    assert!(!store.remove_queue_entries(&[])?);
    assert!(!store.deduplicate_queue()?);
    assert_eq!(store.queue_projection()?, before);

    assert!(store.move_queue_entries(&[ids[0]], 2)?);
    assert_eq!(store.queue_ids()?, [ids[1], ids[2], ids[0]]);
    assert!(store.reorder_queue(&ids)?);
    assert!(store.move_queue_entries(&[ids[2]], 1)?);
    assert!(store.remove_queue_entries(&[ids[0]])?);
    assert!(store.enqueue_sources(&[], &[1], None)?);
    assert!(store.enqueue_tracks(&[2])?);
    assert!(store.deduplicate_queue()?);
    assert_compact(&store)?;
    assert_eq!(store.queue_projection()?.current_id, Some(ids[1]));
    let playlist = store.create_playlist("Replacement")?;
    store.add_playlist(playlist, &[1, 3])?;
    store.replace_queue_from_playlist(playlist)?;
    assert_compact(&store)?;
    assert_eq!(store.queue_projection()?.current_id, None);
    assert!(store.clear_queue()?);
    assert!(!store.clear_queue()?);
    Ok(())
}

#[test]
fn clear_spans_batches_without_changing_playlists_or_reusing_occurrences() -> Result<()> {
    let store = fixture()?;
    let count = 2 * CLEAR_BATCH_SIZE + 3;
    store.enqueue_tracks(&vec![1; count])?;
    let ids = store.queue_ids()?;
    store.set_queue_current(Some(ids[CLEAR_BATCH_SIZE + 1]))?;
    let playlist = store.create_playlist("Preserved")?;
    store.add_playlist(playlist, &[1, 1, 2])?;
    let saved = store.playlist_entries_page(playlist, None, 0, 10)?;

    assert!(store.clear_queue()?);
    let state = store.queue_projection()?;
    assert_eq!(state.total, 0);
    assert_eq!(state.current_id, None);
    assert_eq!(state.current_position, None);
    assert_eq!(store.playlist_entries_page(playlist, None, 0, 10)?, saved);
    assert!(!store.clear_queue()?);
    store.enqueue_tracks(&[1])?;
    assert!(store.queue_ids()?[0] > *ids.last().unwrap());
    Ok(())
}

#[test]
fn clear_failure_after_completed_batches_restores_all_occurrences_and_current() -> Result<()> {
    let store = fixture()?;
    let count = 2 * CLEAR_BATCH_SIZE + 3;
    store.enqueue_tracks(&vec![1; count])?;
    let ids = store.queue_ids()?;
    store.set_queue_current(Some(ids[0]))?;
    let before = store.queue_projection()?;
    store.conn.execute_batch(&format!(
        "CREATE TEMP TABLE clear_count(value INTEGER NOT NULL);
             INSERT INTO clear_count VALUES(0);
             CREATE TEMP TRIGGER reject_later_clear AFTER DELETE ON playlist_entries
             WHEN old.playlist_id=0 BEGIN
                 UPDATE clear_count SET value=value+1;
                 SELECT CASE WHEN value={} THEN RAISE(ABORT,'injected later clear failure') END FROM clear_count;
             END;",
        2 * CLEAR_BATCH_SIZE + 1,
    ))?;

    assert!(store.clear_queue().is_err());
    assert_eq!(store.queue_ids()?, ids);
    assert_eq!(store.queue_projection()?, before);
    store
        .conn
        .execute_batch("DROP TRIGGER reject_later_clear;")?;
    assert!(store.clear_queue()?);
    assert_eq!(store.queue_projection()?.current_id, None);
    Ok(())
}

#[test]
fn dedup_rolls_back_earlier_batches_when_replacing_the_first_occurrence_fails() -> Result<()> {
    let store = fixture()?;
    store.enqueue_tracks(&vec![1; CLEAR_BATCH_SIZE + 2])?;
    let ids = store.queue_ids()?;
    let current = *ids.last().unwrap();
    store.set_queue_current(Some(current))?;
    let before = store.queue_projection()?;
    store.conn.execute_batch(&format!(
        "CREATE TEMP TRIGGER reject_first_occurrence BEFORE DELETE ON playlist_entries
             WHEN old.id={} BEGIN SELECT RAISE(ABORT,'injected dedup failure'); END;",
        ids[0],
    ))?;

    assert!(store.deduplicate_queue().is_err());
    assert_eq!(store.queue_ids()?, ids);
    assert_eq!(store.queue_projection()?, before);

    store
        .conn
        .execute_batch("DROP TRIGGER reject_first_occurrence")?;
    assert!(store.deduplicate_queue()?);
    assert_eq!(store.queue_ids()?, [current]);
    assert_eq!(store.queue_projection()?.current_id, Some(current));
    assert_eq!(store.queue_projection()?.current_position, Some(0));
    Ok(())
}

#[test]
fn replacement_insert_failure_restores_queue_after_multiple_delete_batches() -> Result<()> {
    let store = fixture()?;
    store.enqueue_tracks(&vec![1; 2 * CLEAR_BATCH_SIZE + 3])?;
    let ids = store.queue_ids()?;
    store.set_queue_current(Some(ids[CLEAR_BATCH_SIZE + 1]))?;
    let before = store.queue_projection()?;
    let playlist = store.create_playlist("Replacement")?;
    store.add_playlist(playlist, &[2, 3])?;
    store.conn.execute(
        "UPDATE tracks SET album='Replacement' WHERE id IN (2,3)",
        [],
    )?;
    let album = rivu_protocol::model::AlbumKey {
        directory: "/music".into(),
        title: "Replacement".into(),
    };
    store.conn.execute_batch(
        "CREATE TEMP TRIGGER reject_replacement_insert AFTER INSERT ON playlist_entries
             WHEN new.playlist_id=0 BEGIN SELECT RAISE(ABORT,'injected replacement failure'); END;",
    )?;

    assert!(store.replace_queue_from_playlist(playlist).is_err());
    assert_eq!(store.queue_ids()?, ids);
    assert_eq!(store.queue_projection()?, before);
    assert!(store.replace_queue_with_album(&album).is_err());
    assert_eq!(store.queue_ids()?, ids);
    assert_eq!(store.queue_projection()?, before);

    store
        .conn
        .execute_batch("DROP TRIGGER reject_replacement_insert;")?;
    store.replace_queue_with_album(&album)?;
    assert_eq!(store.queue_projection()?.total, 2);
    assert_eq!(store.queue_projection()?.current_id, None);
    assert!(
        store
            .queue_ids()?
            .iter()
            .all(|id| *id > *ids.last().unwrap())
    );
    Ok(())
}

#[test]
fn queued_metadata_favorites_and_statistics_return_precise_effects() -> Result<()> {
    let store = fixture()?;
    store.enqueue_tracks(&[1, 1, 2])?;
    assert!(
        store
            .edit_track(1, Some("Title"), None, None, None, None)?
            .queue
    );
    assert!(store.set_favorite(&[1], true)?.queue);
    assert!(store.increment_play_count(1)?.queue);
    assert!(!store.mark_played(1, 123)?.unwrap().queue);
    assert!(
        !store
            .edit_track(1, Some("Title"), None, None, None, None)?
            .queue
    );
    assert!(!store.set_favorite(&[1], true)?.queue);
    assert!(
        !store
            .edit_track(4, Some("Unqueued"), None, None, None, None)?
            .queue
    );
    assert!(!store.set_favorite(&[4], true)?.queue);
    assert!(!store.increment_play_count(4)?.queue);
    Ok(())
}

#[test]
fn track_cascades_return_effects_compact_and_preserve_surviving_current() -> Result<()> {
    let store = fixture()?;
    store.enqueue_tracks(&[1, 2, 1, 3, 1, 2])?;
    let ids = store.queue_ids()?;
    store.set_queue_current(Some(ids[3]))?;
    let before = store.queue_projection()?;
    let removal = store.prepare_track_removal(&[4])?;
    assert!(!store.remove_prepared_tracks(removal)?.queue);
    assert!(!store.remove_missing_tracks()?.queue);
    assert_eq!(store.queue_projection()?, before);
    let removal = store.prepare_track_removal(&[1])?;
    assert!(store.remove_prepared_tracks(removal)?.queue);
    assert_compact(&store)?;
    assert_eq!(store.queue_ids()?, [ids[1], ids[3], ids[5]]);
    assert_eq!(store.queue_projection()?.current_id, Some(ids[3]));
    assert_eq!(store.queue_projection()?.current_position, Some(1));
    assert_eq!(store.queue_location(ids[3])?, Some((3, 1)));
    assert_eq!(store.queue_projection()?.total, 3);
    store
        .conn
        .execute("UPDATE tracks SET missing=1 WHERE id=3", [])?;
    assert!(store.remove_missing_tracks()?.queue);
    assert_compact(&store)?;
    assert_eq!(store.queue_ids()?, [ids[1], ids[5]]);
    assert_eq!(store.queue_projection()?.current_id, None);
    Ok(())
}

#[test]
fn structural_failures_roll_back_order_and_current() -> Result<()> {
    let store = fixture()?;
    store.enqueue_tracks(&[1, 2, 1, 3])?;
    let ids = store.queue_ids()?;
    store.set_queue_current(Some(ids[2]))?;
    let before = store.queue_projection()?;
    let rows = store.queue_page(None, 0, 10)?;
    assert!(
        store
            .reorder_queue(&[ids[0], ids[0], ids[2], ids[3]])
            .is_err()
    );
    assert!(store.remove_queue_entries(&[ids[0], 999]).is_err());
    assert!(store.enqueue_tracks(&[1, 999]).is_err());
    assert_eq!(store.queue_projection()?, before);
    assert_eq!(store.queue_page(None, 0, 10)?, rows);
    let playlist = store.create_playlist("Replacement")?;
    store.add_playlist(playlist, &[2, 3])?;
    store.conn.execute_batch(
        "CREATE TEMP TRIGGER reject_queue_insert AFTER INSERT ON playlist_entries WHEN new.playlist_id=0 BEGIN SELECT RAISE(ABORT,'injected failure'); END;
             CREATE TEMP TRIGGER reject_queue_update AFTER UPDATE ON playlist_entries WHEN new.playlist_id=0 BEGIN SELECT RAISE(ABORT,'injected failure'); END;
             CREATE TEMP TRIGGER reject_queue_delete AFTER DELETE ON playlist_entries WHEN old.playlist_id=0 BEGIN SELECT RAISE(ABORT,'injected failure'); END;",
    )?;
    assert!(store.enqueue_tracks(&[1]).is_err());
    assert!(store.enqueue_sources(&[], &[1], None).is_err());
    assert!(store.move_queue_entries(&[ids[0]], 3).is_err());
    assert!(
        store
            .reorder_queue(&[ids[3], ids[2], ids[1], ids[0]])
            .is_err()
    );
    assert!(store.move_queue_entries(&[ids[0], ids[2]], 2).is_err());
    assert!(store.remove_queue_entries(&[ids[2]]).is_err());
    assert!(store.deduplicate_queue().is_err());
    assert!(store.clear_queue().is_err());
    assert!(store.replace_queue_from_playlist(playlist).is_err());
    assert!(store.remove_tracks(&[1]).is_err());
    assert_eq!(store.queue_projection()?, before);
    assert_eq!(store.queue_page(None, 0, 10)?, rows);
    assert!(store.track(1)?.is_some());
    store
        .conn
        .execute("UPDATE tracks SET missing=1 WHERE id=1", [])?;
    let rows = store.queue_page(None, 0, 10)?;
    assert!(store.remove_missing_tracks().is_err());
    assert_eq!(store.queue_projection()?, before);
    assert_eq!(store.queue_page(None, 0, 10)?, rows);
    assert!(store.track(1)?.is_some());
    Ok(())
}
