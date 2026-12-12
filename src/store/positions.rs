use super::tracks::{SOURCE_FILTER, search_filter, validate_encoded_track_ids};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

/// Append explicit track occurrences in input order, preserving multiplicity.
pub(super) fn append_track_ids(
    tx: &Transaction<'_>,
    collection_id: i64,
    tracks: &[i64],
) -> Result<usize> {
    let encoded = serde_json::to_string(tracks)?;
    validate_encoded_track_ids(tx, &encoded)?;
    Ok(tx.execute(
        "INSERT INTO playlist_entries(playlist_id,track_id,position)
         SELECT ?1,value,(SELECT COALESCE(MAX(position)+1,0) FROM playlist_entries WHERE playlist_id=?1)+CAST(key AS INTEGER)
         FROM json_each(?2) ORDER BY CAST(key AS INTEGER)",
        params![collection_id, encoded],
    )?)
}

/// Append a source-filtered track set in track-ID order.
pub(super) fn append_sources(
    tx: &Transaction<'_>,
    collection_id: i64,
    directories: &str,
    ids: &str,
) -> Result<usize> {
    Ok(tx.execute(
        &format!(
            "INSERT INTO playlist_entries(playlist_id,track_id,position)
             SELECT ?3,tracks.id,(SELECT COALESCE(MAX(position)+1,0) FROM playlist_entries WHERE playlist_id=?3)+row_number() OVER (ORDER BY tracks.id)-1
             FROM tracks WHERE {SOURCE_FILTER} ORDER BY tracks.id"
        ),
        params![directories, ids, collection_id],
    )?)
}

/// Resolve entry positions and display ranks within a collection, ordered by `(position, id)`.
/// Selected columns are `(id, position, track_id, match_offset)`.
pub(super) fn collection_entry_locations<T>(
    conn: &Connection,
    collection_id: i64,
    query: Option<&str>,
    ids: &[i64],
    mut decode: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // A target's rank only depends on the prefix through its position.
    // Read the bounded ID set by rowid, not by scanning playlist_order.
    let encoded;
    let (sql, identity): (&'static str, &dyn rusqlite::ToSql) = if let (Some(_), [id]) =
        (query, ids)
    {
        (
            concat!(
                "SELECT e.id,e.position,e.track_id,
                    (SELECT COUNT(*) FROM playlist_entries p JOIN tracks t ON t.id=p.track_id
                     WHERE p.playlist_id=?1 AND p.position<=e.position
                       AND (p.position,p.id)<(e.position,e.id) AND ",
                search_filter!("t", "?3"),
                ") AS match_offset
                 FROM playlist_entries e JOIN tracks t ON t.id=e.track_id
                 WHERE e.id=?2 AND e.playlist_id=?1 AND ",
                search_filter!("t", "?3"),
            ),
            id,
        )
    } else {
        encoded = serde_json::to_string(ids)?;
        let sql = if query.is_some() {
            concat!(
                "WITH matched AS (
                    SELECT e.id,e.track_id,e.position,row_number() OVER (ORDER BY e.position,e.id)-1 AS match_offset
                    FROM playlist_entries e JOIN tracks t ON t.id=e.track_id
                    WHERE e.playlist_id=?1 AND e.position <= (
                        SELECT MAX(target.position) FROM playlist_entries target NOT INDEXED
                        WHERE target.playlist_id=?1 AND target.id IN (SELECT value FROM json_each(?2))
                    ) AND ",
                search_filter!("t", "?3"),
                ") SELECT e.id,e.position,e.track_id,e.match_offset
                 FROM matched e
                 WHERE e.id IN (SELECT value FROM json_each(?2)) ORDER BY e.position,e.id",
            )
        } else {
            "SELECT e.id,e.position,e.track_id,e.position AS match_offset
             FROM playlist_entries e NOT INDEXED
             WHERE e.playlist_id=?1 AND e.id IN (SELECT value FROM json_each(?2)) AND ?3 IS NULL
             ORDER BY e.position,e.id"
        };
        (sql, &encoded)
    };
    let mut statement = conn.prepare_cached(sql)?;
    Ok(statement
        .query_map(params![collection_id, identity, query], |row| decode(row))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Copy all occurrences to an empty destination, preserving their positions.
pub(super) fn copy_into_empty_collection(
    tx: &Transaction<'_>,
    source: i64,
    destination: i64,
) -> Result<usize> {
    Ok(tx.execute(
        "INSERT INTO playlist_entries(playlist_id,track_id,position)
         SELECT ?2,track_id,position FROM playlist_entries WHERE playlist_id=?1 ORDER BY position,id",
        params![source, destination],
    )?)
}

/// Stage incoming occurrences; directory unions alone are set selections.
pub(super) fn insert_tracks(
    tx: &Transaction<'_>,
    collection_id: i64,
    index: usize,
    ids: &str,
    directories: Option<&str>,
) -> Result<usize> {
    tx.execute_batch("CREATE TEMP TABLE insertion_tracks(ordinal INTEGER PRIMARY KEY,track_id INTEGER NOT NULL);")?;
    if let Some(directories) = directories {
        tx.execute(&format!(
            "INSERT INTO insertion_tracks SELECT tracks.id,tracks.id FROM tracks WHERE {} ORDER BY tracks.id",
            super::tracks::SOURCE_FILTER,
        ), params![directories, ids])?;
    } else {
        tx.execute(
            "INSERT INTO insertion_tracks SELECT CAST(key AS INTEGER),value FROM json_each(?1)",
            [ids],
        )?;
    }
    insert_staged_tracks(tx, collection_id, Some(index))
}

/// Consume SQL-staged occurrences without changing their order or multiplicity.
/// Resolve append positions and validate the staged count in this transaction;
/// callers provide neither a trusted count nor a previously read target length.
pub(super) fn insert_staged_tracks(
    tx: &Transaction<'_>,
    collection_id: i64,
    index: Option<usize>,
) -> Result<usize> {
    let (total, count): (i64, i64) = tx
        .query_row(
            "SELECT (SELECT COALESCE(MAX(position)+1,0) FROM playlist_entries WHERE playlist_id=?1),(SELECT COUNT(*) FROM insertion_tracks) FROM playlists WHERE id=?1",
            [collection_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .context("Playlist not found")?;
    ensure!(total >= 0, "Invalid collection position");
    let index = index.map(i64::try_from).transpose()?.unwrap_or(total);
    ensure!(index <= total, "Insertion index out of range");
    ensure!(
        total.checked_add(count).is_some(),
        "Insertion exceeds database positions"
    );
    if count != 0 {
        tx.execute("UPDATE playlist_entries SET position=position+?2 WHERE playlist_id=?3 AND position>=?1", params![index, count, collection_id])?;
        tx.execute("INSERT INTO playlist_entries(playlist_id,track_id,position) SELECT ?2,track_id,?1+row_number() OVER (ORDER BY ordinal)-1 FROM insertion_tracks ORDER BY ordinal", params![index, collection_id])?;
    }
    tx.execute_batch("DROP TABLE insertion_tracks;")?;
    Ok(usize::try_from(count)?)
}

/// Close deletion gaps using sorted, unique positions captured before deletion.
/// Ascending, disjoint original intervals prevent shifting a survivor twice.
pub(super) fn close_gaps(
    tx: &Transaction<'_>,
    positions: &[i64],
    collection_id: i64,
) -> Result<()> {
    let Some(&last) = positions.last() else {
        return Ok(());
    };
    let mut update: Option<rusqlite::Statement<'_>> = None;
    for (index, interval) in positions.windows(2).enumerate() {
        let lower = interval[0];
        let upper = interval[1] - 1;
        if upper <= lower {
            continue;
        }
        let update = match update.as_mut() {
            Some(update) => update,
            None => update.insert(tx.prepare("UPDATE playlist_entries SET position=position-?3 WHERE playlist_id=?4 AND position>?1 AND position<=?2")?),
        };
        update.execute(params![
            lower,
            upper,
            i64::try_from(index + 1)?,
            collection_id
        ])?;
    }
    tx.execute(
        "UPDATE playlist_entries SET position=position-?2 WHERE playlist_id=?3 AND position>?1",
        params![last, i64::try_from(positions.len())?, collection_id],
    )?;
    Ok(())
}

/// Move a validated, position-sorted selection without mapping survivors.
/// Shift original intervals left in ascending order and right in descending order.
pub(super) fn move_selection(
    tx: &Transaction<'_>,
    collection_id: i64,
    selected: &[(i64, i64)],
    insertion: i64,
) -> Result<bool> {
    if selected.is_empty()
        || selected
            .iter()
            .enumerate()
            .all(|(ordinal, &(_, position))| position == insertion + ordinal as i64)
    {
        return Ok(false);
    }
    let count = i64::try_from(selected.len())?;
    let first = selected[0].1.min(insertion);
    let last = selected[selected.len() - 1].1.max(insertion + count - 1);
    let mut destinations = Vec::new();
    serde::ser::Serializer::collect_seq(
        &mut serde_json::Serializer::new(&mut destinations),
        selected
            .iter()
            .enumerate()
            .map(|(ordinal, &(id, _))| (id, insertion + ordinal as i64)),
    )?;
    let destinations = String::from_utf8(destinations)?;
    let mut update = tx.prepare("UPDATE playlist_entries SET position=position+?1 WHERE position BETWEEN ?2 AND ?3 AND playlist_id=?4")?;
    let mut shift_interval = |index: usize, left: bool| -> Result<()> {
        let lower = if index == 0 {
            first
        } else {
            selected[index - 1].1 + 1
        };
        let upper = if index == selected.len() {
            last
        } else {
            selected[index].1 - 1
        };
        let picked = i64::try_from(index)?;
        let (lower, upper, shift) = if left {
            (lower, upper.min(insertion + picked - 1), -picked)
        } else {
            (lower.max(insertion + picked), upper, count - picked)
        };
        if lower <= upper && shift != 0 {
            update.execute(params![shift, lower, upper, collection_id])?;
        }
        Ok(())
    };
    for index in 0..=selected.len() {
        shift_interval(index, true)?;
    }
    for index in (0..=selected.len()).rev() {
        shift_interval(index, false)?;
    }
    tx.execute(
        "UPDATE playlist_entries SET position=json_extract(destination.value,'$[1]')
         FROM json_each(?1) AS destination
         WHERE playlist_entries.id=json_extract(destination.value,'$[0]')
         AND playlist_entries.playlist_id=?2
         AND playlist_entries.position<>json_extract(destination.value,'$[1]')",
        params![destinations, collection_id],
    )?;
    Ok(true)
}
