use super::positions::{close_gaps, move_selection};
use super::rows::{LIBRARY_ROW_COLUMNS_QUALIFIED, library_row_at};
use super::tracks::{SOURCE_FILTER, search_filter, search_query};
use super::{Store, batch_limit};
use anyhow::{Context, Result, ensure};
use rivu_protocol::model::{
    Batch, BatchContinuation, MAX_QUERY_ROWS, Page, QueryStamp, QueueCursor, QueueIdentity,
    QueueIdentityPage, QueueRow, QueueState,
};
use rusqlite::{OptionalExtension, Transaction, params};
use std::collections::HashSet;
use std::path::PathBuf;

pub(crate) struct PreparedQueueRemoval {
    ids: String,
    positions: Vec<i64>,
}

const CLEAR_BATCH_SIZE: usize = 4096;

pub(super) fn delete_queue_rows(tx: &Transaction<'_>) -> Result<bool> {
    // Foreign-key actions collect deletion rowids before removing them. Bound
    // that temporary set while leaving atomicity to the caller's transaction.
    let mut delete = tx.prepare(
        "DELETE FROM playlist_entries WHERE id IN (SELECT id FROM playlist_entries WHERE playlist_id=0 LIMIT ?1)",
    )?;
    let mut changed = false;
    while delete.execute([CLEAR_BATCH_SIZE as i64])? != 0 {
        changed = true;
    }
    Ok(changed)
}

pub(super) fn integer<T: TryFrom<i64>>(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<T> {
    let value = row.get::<_, i64>(index)?;
    T::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

fn reorder_interval(tx: &Transaction<'_>, start: i64, ids: &[u64]) -> Result<bool> {
    if ids.is_empty() {
        return Ok(false);
    }
    let end = start
        .checked_add(i64::try_from(ids.len())?)
        .context("Queue range exceeds database positions")?;
    tx.execute_batch(
        "CREATE TEMP TABLE queue_order_update(id INTEGER PRIMARY KEY,position INTEGER NOT NULL);",
    )?;
    tx.execute("INSERT INTO queue_order_update(id,position) SELECT value,?2+CAST(key AS INTEGER) FROM json_each(?1)", params![serde_json::to_string(ids)?, start])?;
    let matched: usize = tx.query_row(
        "SELECT COUNT(*) FROM queue_order_update JOIN playlist_entries USING(id) WHERE playlist_entries.playlist_id=0 AND playlist_entries.position>=?1 AND playlist_entries.position<?2",
        params![start, end], |row| integer(row, 0),
    )?;
    ensure!(
        matched == ids.len(),
        "Queue entry not found in target range"
    );
    let changed = tx.execute(
        "UPDATE playlist_entries AS e SET position=s.position
         FROM queue_order_update AS s
         WHERE e.id=s.id AND e.playlist_id=0 AND e.position<>s.position",
        [],
    )?;
    tx.execute_batch("DROP TABLE queue_order_update;")?;
    Ok(changed != 0)
}

#[derive(Clone, Copy)]
enum QueueProjection {
    Full,
    Identity,
}

impl QueueProjection {
    fn track_columns(self) -> &'static str {
        match self {
            Self::Full => LIBRARY_ROW_COLUMNS_QUALIFIED,
            Self::Identity => "q.track_id",
        }
    }

    fn tracks_join(self, filtered: bool) -> &'static str {
        if filtered || matches!(self, Self::Full) {
            "JOIN tracks t ON t.id=q.track_id"
        } else {
            ""
        }
    }
}

fn queue_row_at_rank(row: &rusqlite::Row<'_>, rank: Option<usize>) -> rusqlite::Result<QueueRow> {
    let position = integer(row, 1)?;
    Ok(QueueRow {
        id: integer(row, 0)?,
        position,
        offset: rank.unwrap_or(position),
        track: library_row_at(row, 2)?,
    })
}

fn queue_identity(row: &rusqlite::Row<'_>, rank: Option<usize>) -> rusqlite::Result<QueueIdentity> {
    let position = integer(row, 1)?;
    Ok(QueueIdentity {
        id: integer(row, 0)?,
        track_id: row.get(2)?,
        position,
        offset: rank.unwrap_or(position),
    })
}

impl Store {
    /// Committed queue facts; Core owns and attaches the revision tokens.
    pub(crate) fn queue_projection(&self) -> Result<QueueState> {
        Ok(self.conn.prepare_cached("SELECT current_queue_entry_id,(SELECT position FROM playlist_entries WHERE playlist_id=0 AND id=current_queue_entry_id),(SELECT COALESCE(MAX(position)+1,0) FROM playlist_entries WHERE playlist_id=0) FROM rivu_meta WHERE singleton=1")?.query_row([], |row| Ok(QueueState {
            total: integer(row, 2)?,
            current_id: row.get::<_, Option<i64>>(0)?.map(|value| u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, value))).transpose()?,
            current_position: row.get::<_, Option<i64>>(1)?.map(|value| usize::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(1, value))).transpose()?,
            ..QueueState::default()
        }),)?)
    }

    pub(crate) fn queue_ids(&self) -> Result<Vec<u64>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT id FROM playlist_entries WHERE playlist_id=0 ORDER BY position,id",
        )?;
        Ok(statement
            .query_map([], |row| integer(row, 0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn queue_id_at(&self, position: usize) -> Result<Option<u64>> {
        let Ok(position) = i64::try_from(position) else {
            return Ok(None);
        };
        Ok(self
            .conn
            .prepare_cached("SELECT id FROM playlist_entries WHERE playlist_id=0 AND position=?1")?
            .query_row([position], |row| integer(row, 0))
            .optional()?)
    }

    pub(crate) const AUTOPLAY_SCAN_ROWS: usize = 128;

    pub(crate) fn first_untried_queue_id(
        &self,
        positions: std::ops::Range<usize>,
        attempted: &HashSet<u64>,
    ) -> Result<Option<u64>> {
        ensure!(
            positions.len() <= Self::AUTOPLAY_SCAN_ROWS,
            "Autoplay scan exceeds its row budget"
        );
        let mut statement = self.conn.prepare_cached(
            "SELECT position,id FROM playlist_entries WHERE playlist_id=0 AND position>=?1 AND position<?2 ORDER BY position",
        )?;
        let mut rows = statement.query(params![
            i64::try_from(positions.start)?,
            i64::try_from(positions.end)?
        ])?;
        for position in positions {
            let row = rows.next()?.context("Queue positions are inconsistent")?;
            ensure!(
                integer::<usize>(row, 0)? == position,
                "Queue positions are inconsistent"
            );
            let id = integer(row, 1)?;
            if !attempted.contains(&id) {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    pub(crate) fn queue_location(&self, id: u64) -> Result<Option<(i64, usize)>> {
        let Ok(id) = i64::try_from(id) else {
            return Ok(None);
        };
        Ok(self
            .conn
            .prepare_cached(
                "SELECT track_id,position FROM playlist_entries WHERE playlist_id=0 AND id=?1",
            )?
            .query_row([id], |row| Ok((row.get(0)?, integer(row, 1)?)))
            .optional()?)
    }

    pub(crate) fn queue_track_id(&self, id: u64) -> Result<i64> {
        let id = i64::try_from(id).context("Queue entry ID exceeds database range")?;
        self.conn
            .prepare_cached("SELECT track_id FROM playlist_entries WHERE playlist_id=0 AND id=?1")?
            .query_row([id], |row| row.get(0))
            .optional()?
            .context("Queue entry not found")
    }

    pub(crate) fn queue_existing_ids(&self, ids: &[u64]) -> Result<HashSet<u64>> {
        // NOT INDEXED still permits rowid lookup. Otherwise SQLite can prefer
        // scanning playlist_order for playlist_id=0 over probing these few IDs.
        Ok(self.conn.prepare_cached("SELECT id FROM playlist_entries NOT INDEXED WHERE playlist_id=0 AND id IN (SELECT value FROM json_each(?1))")?.query_map([serde_json::to_string(ids)?], |row| integer(row, 0))?.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn queued_track(&self, track_id: i64) -> Result<Option<u64>> {
        Ok(self.conn.prepare_cached("SELECT id FROM playlist_entries WHERE playlist_id=0 AND track_id=?1 ORDER BY position,id LIMIT 1")?.query_row([track_id],
        |row| integer(row, 0),)
            .optional()?)
    }

    pub(crate) fn set_queue_current(&self, current: Option<u64>) -> Result<()> {
        let current = current
            .map(i64::try_from)
            .transpose()
            .context("Queue entry ID exceeds database range")?;
        if let Some(id) = current {
            let exists: bool = self
                .conn
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM playlist_entries WHERE playlist_id=0 AND id=?1)",
                )?
                .query_row([id], |row| row.get(0))?;
            ensure!(exists, "Queue entry not found");
        }
        let changed = self.conn.execute(
            "UPDATE rivu_meta SET current_queue_entry_id=?1 WHERE singleton=1 AND current_queue_entry_id IS NOT ?1",
            [current],
        )?;
        if changed == 0 {
            let saved: bool = self.conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM rivu_meta WHERE singleton=1 AND current_queue_entry_id IS ?1)")?.query_row([current],
            |row| row.get(0),)?;
            ensure!(saved, "Queue current selection was not saved");
        }
        Ok(())
    }

    pub(crate) fn queue_page(
        &self,
        query: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Page<QueueRow>> {
        self.queue_page_with(
            search_query(query).as_deref(),
            offset,
            limit,
            QueueProjection::Full,
            queue_row_at_rank,
        )
    }

    pub(crate) fn queue_identity_page(
        &self,
        query: Option<&str>,
        offset: usize,
        limit: usize,
        revisions: QueryStamp,
    ) -> Result<QueueIdentityPage> {
        let query = search_query(query);
        let Page { rows, total } = self.queue_page_with(
            query.as_deref(),
            offset,
            limit,
            QueueProjection::Identity,
            queue_identity,
        )?;
        let next = rows
            .last()
            .filter(|row| row.offset + 1 < total)
            .map(|row| BatchContinuation {
                cursor: QueueCursor {
                    position: row.position,
                    id: row.id,
                },
                offset: row.offset + 1,
                scope: revisions.continuation_scope(query.as_deref(), None),
            });
        Ok(QueueIdentityPage { total, rows, next })
    }

    fn queue_match_count(&self, query: Option<&str>) -> Result<usize> {
        self.cached_count(super::CountDomain::Queue, &[query.unwrap_or("")], || {
            if query.is_some() {
                Ok(self.conn.prepare_cached(concat!("SELECT COUNT(*) FROM playlist_entries q JOIN tracks t ON t.id=q.track_id WHERE q.playlist_id=0 AND ", search_filter!("t", "?1")))?.query_row([query], |row| integer(row, 0))?)
            } else {
                Ok(self.conn.prepare_cached("SELECT COALESCE(MAX(position)+1,0) FROM playlist_entries WHERE playlist_id=0")?.query_row([], |row| integer(row, 0))?)
            }
        })
    }

    fn queue_page_with<T>(
        &self,
        query: Option<&str>,
        offset: usize,
        limit: usize,
        projection: QueueProjection,
        decode: impl Fn(&rusqlite::Row<'_>, Option<usize>) -> rusqlite::Result<T>,
    ) -> Result<Page<T>> {
        let total = self.queue_match_count(query)?;
        if limit == 0 || offset >= total {
            return Ok(Page {
                total,
                rows: Vec::new(),
            });
        }
        let filtered = query.is_some();
        let (filter, paging) = if filtered {
            (
                search_filter!("t", "?1"),
                "ORDER BY q.position,q.id LIMIT ?3 OFFSET ?2",
            )
        } else {
            (
                "?1 IS NULL",
                "AND q.position>=?2 ORDER BY q.position,q.id LIMIT ?3",
            )
        };
        let columns = projection.track_columns();
        let join = projection.tracks_join(filtered);
        let mut statement = self.conn.prepare_cached(&format!(
            "SELECT q.id,q.position,{columns} FROM playlist_entries q {join}
             WHERE q.playlist_id=0 AND {filter} {paging}"
        ))?;
        let limit = limit.min(MAX_QUERY_ROWS);
        let mut rows = statement.query(params![
            query,
            offset.min(i64::MAX as usize) as i64,
            limit as i64
        ])?;
        let mut result = Vec::with_capacity((total - offset).min(limit));
        while let Some(row) = rows.next()? {
            let rank = filtered.then(|| offset + result.len());
            result.push(decode(row, rank)?);
        }
        Ok(Page {
            total,
            rows: result,
        })
    }

    pub fn queue_batch(
        &self,
        query: Option<&str>,
        after: Option<BatchContinuation<QueueCursor>>,
        limit: usize,
        revisions: QueryStamp,
    ) -> Result<Batch<QueueRow, BatchContinuation<QueueCursor>>> {
        self.queue_batch_with(
            query,
            after,
            limit,
            revisions,
            QueueProjection::Full,
            queue_row_at_rank,
        )
    }

    pub(crate) fn queue_identity_batch(
        &self,
        query: Option<&str>,
        after: BatchContinuation<QueueCursor>,
        limit: usize,
        revisions: QueryStamp,
    ) -> Result<Batch<QueueIdentity, BatchContinuation<QueueCursor>>> {
        self.queue_batch_with(
            query,
            Some(after),
            limit,
            revisions,
            QueueProjection::Identity,
            queue_identity,
        )
    }

    fn queue_batch_with<T>(
        &self,
        query: Option<&str>,
        after: Option<BatchContinuation<QueueCursor>>,
        limit: usize,
        revisions: QueryStamp,
        projection: QueueProjection,
        decode: impl Fn(&rusqlite::Row<'_>, Option<usize>) -> rusqlite::Result<T>,
    ) -> Result<Batch<T, BatchContinuation<QueueCursor>>> {
        let limit = batch_limit(limit)?;
        let query = search_query(query);
        let scope = revisions.continuation_scope(query.as_deref(), None);
        if after.is_some_and(|after| after.scope != scope) {
            return Err(rivu_protocol::response::QueryError::RevisionChanged.into());
        }
        let filtered = query.is_some();
        let filter = if filtered {
            search_filter!("t", "?4")
        } else {
            "?4 IS NULL"
        };
        let columns = projection.track_columns();
        let join = projection.tracks_join(filtered);
        let mut statement = self.conn.prepare_cached(&format!(
            "SELECT q.id,q.position,{columns} FROM playlist_entries q {join}
             WHERE q.playlist_id=0 AND (q.position,q.id)>(?1,?2) AND {filter}
             ORDER BY q.position,q.id LIMIT ?3"
        ))?;
        let (position, id) = after.map_or((-1, 0), |cursor| {
            (
                cursor.cursor.position.min(i64::MAX as usize) as i64,
                cursor.cursor.id,
            )
        });
        let id = i64::try_from(id).context("Queue cursor ID exceeds database range")?;
        let start = after.map_or(0, |cursor| cursor.offset);
        let mut rows = Vec::new();
        let mut has_more = false;
        let sql_limit = match projection {
            QueueProjection::Identity => {
                let remaining = self
                    .queue_match_count(query.as_deref())?
                    .saturating_sub(start);
                let size = remaining.min(limit as usize);
                rows.reserve_exact(size);
                has_more = remaining > size;
                size as i64
            }
            QueueProjection::Full => limit + 1,
        };
        let mut result = statement.query(params![position, id, sql_limit, query])?;
        let mut next = None;
        while let Some(row) = result.next()? {
            let rank = if filtered {
                Some(
                    start
                        .checked_add(rows.len())
                        .context("Queue matching offset overflow")?,
                )
            } else {
                None
            };
            rows.push(decode(row, rank)?);
            if rows.len() == limit as usize {
                let cursor = QueueCursor {
                    position: integer(row, 1)?,
                    id: integer(row, 0)?,
                };
                if matches!(projection, QueueProjection::Full) {
                    has_more = result.next()?.is_some();
                }
                if has_more {
                    next = Some(BatchContinuation {
                        cursor,
                        offset: start
                            .checked_add(rows.len())
                            .context("Queue matching offset overflow")?,
                        scope,
                    });
                }
                break;
            }
        }
        Ok(Batch { rows, next })
    }

    pub(crate) fn queue_entry_locations(
        &self,
        query: Option<&str>,
        ids: &[u64],
    ) -> Result<Vec<QueueIdentity>> {
        ensure!(
            ids.len() <= MAX_QUERY_ROWS,
            "Queue entry query exceeds {MAX_QUERY_ROWS} IDs"
        );
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let query = search_query(query);
        // A target's rank only depends on the prefix through its position.
        // Read the bounded ID set by rowid, not by scanning playlist_order.
        let encoded;
        let single_id;
        let (sql, identity): (_, &dyn rusqlite::ToSql) = if let (Some(_), [id]) = (&query, ids) {
            let Ok(id) = i64::try_from(*id) else {
                return Ok(Vec::new());
            };
            single_id = id;
            let filter = search_filter!("t", "?2");
            (
                format!(
                    "SELECT q.id,q.position,q.track_id,
                    (SELECT COUNT(*) FROM playlist_entries p JOIN tracks t ON t.id=p.track_id
                     WHERE p.playlist_id=0 AND p.position<=q.position
                       AND (p.position,p.id)<(q.position,q.id) AND {filter}) AS match_offset
                 FROM playlist_entries q JOIN tracks t ON t.id=q.track_id
                 WHERE q.id=?1 AND q.playlist_id=0 AND {filter}"
                ),
                &single_id,
            )
        } else {
            encoded = serde_json::to_string(ids)?;
            let sql = if query.is_some() {
                format!(
                "WITH matched AS (
                    SELECT q.id,q.track_id,q.position,row_number() OVER (ORDER BY q.position,q.id)-1 AS match_offset
                    FROM playlist_entries q JOIN tracks t ON t.id=q.track_id
                    WHERE q.playlist_id=0 AND q.position <= (
                        SELECT MAX(target.position) FROM playlist_entries target NOT INDEXED
                        WHERE target.playlist_id=0 AND target.id IN (SELECT value FROM json_each(?1))
                    ) AND {}
                 ) SELECT q.id,q.position,q.track_id,q.match_offset
                 FROM matched q
                 WHERE q.id IN (SELECT value FROM json_each(?1)) ORDER BY q.position,q.id",
                search_filter!("t", "?2")
            )
            } else {
                "SELECT q.id,q.position,q.track_id,q.position AS match_offset
                 FROM playlist_entries q NOT INDEXED
                 WHERE q.playlist_id=0 AND q.id IN (SELECT value FROM json_each(?1)) AND ?2 IS NULL
                 ORDER BY q.position,q.id"
                    .to_owned()
            };
            (sql, &encoded)
        };
        let mut statement = self.conn.prepare_cached(&sql)?;
        Ok(statement
            .query_map(params![identity, query], |row| {
                queue_identity(row, Some(row.get::<_, i64>("match_offset")? as usize))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn enqueue_tracks(&self, ids: &[i64]) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let ids = self.validated_track_ids(ids)?;
        let changed = tx.execute("INSERT INTO playlist_entries(playlist_id,track_id,position) SELECT 0,value,(SELECT COALESCE(MAX(position)+1,0) FROM playlist_entries WHERE playlist_id=0)+CAST(key AS INTEGER) FROM json_each(?1) ORDER BY CAST(key AS INTEGER)", [ids])?;
        tx.commit()?;
        Ok(changed != 0)
    }

    pub(crate) fn enqueue_sources(
        &self,
        directories: &[PathBuf],
        ids: &[i64],
        other_roots: Option<&[PathBuf]>,
    ) -> Result<bool> {
        if directories.is_empty() && other_roots.is_none() {
            return self.enqueue_tracks(ids);
        }
        let tx = self.conn.unchecked_transaction()?;
        let (directories, ids) = self.source_parameters(directories, ids, other_roots)?;
        let changed = tx.execute(&format!("INSERT INTO playlist_entries(playlist_id,track_id,position) SELECT 0,tracks.id,(SELECT COALESCE(MAX(position)+1,0) FROM playlist_entries WHERE playlist_id=0)+row_number() OVER (ORDER BY tracks.id)-1 FROM tracks WHERE {SOURCE_FILTER} ORDER BY tracks.id"), params![directories, ids])?;
        tx.commit()?;
        Ok(changed != 0)
    }

    pub(crate) fn insert_queue_tracks(&self, ids: &[i64], index: usize) -> Result<usize> {
        let ids = self.validated_track_ids(ids)?;
        self.insert_queue(&ids, None, index)
    }

    pub(crate) fn insert_queue_sources(
        &self,
        directories: &[PathBuf],
        ids: &[i64],
        other_roots: Option<&[PathBuf]>,
        index: usize,
    ) -> Result<usize> {
        if directories.is_empty() && other_roots.is_none() {
            return self.insert_queue_tracks(ids, index);
        }
        let (directories, ids) = self.source_parameters(directories, ids, other_roots)?;
        self.insert_queue(&ids, Some(&directories), index)
    }

    fn insert_queue(&self, ids: &str, directories: Option<&str>, index: usize) -> Result<usize> {
        let tx = self.conn.unchecked_transaction()?;
        let count = super::positions::insert_tracks(&tx, 0, index, ids, directories)?;
        tx.commit()?;
        Ok(count)
    }

    pub(crate) fn playlist_has_entries(&self, playlist: i64) -> Result<bool> {
        self.conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM playlist_entries WHERE playlist_id=?1) FROM playlists WHERE id=?1 AND id>0")?
            .query_row([playlist], |row| row.get(0))
            .optional()?
            .context("Playlist not found")
    }

    pub(crate) fn replace_queue_from_playlist(&self, playlist: i64) -> Result<()> {
        ensure!(playlist > 0, "Playlist not found");
        let tx = self.conn.unchecked_transaction()?;
        delete_queue_rows(&tx)?;
        ensure!(
            super::positions::copy_into_empty_collection(&tx, playlist, 0)? != 0,
            "Playlist is empty or not found"
        );
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn prepare_queue_removal(&self, ids: &[u64]) -> Result<PreparedQueueRemoval> {
        for &id in ids {
            i64::try_from(id).context("Queue entry ID exceeds database range")?;
        }
        let tx = self.conn.unchecked_transaction()?;
        let ids = serde_json::to_string(ids)?;
        let missing: Option<i64> = tx.query_row("SELECT requested.value FROM json_each(?1) AS requested WHERE NOT EXISTS (SELECT 1 FROM playlist_entries AS e WHERE e.id=requested.value AND e.playlist_id=0) LIMIT 1", [&ids], |row| row.get(0)).optional()?;
        ensure!(
            missing.is_none(),
            "Queue entry not found: {}",
            missing.unwrap_or_default()
        );
        let positions = tx
            .prepare("SELECT position FROM playlist_entries NOT INDEXED WHERE playlist_id=0 AND id IN (SELECT value FROM json_each(?1)) ORDER BY position")?
            .query_map([&ids], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        tx.commit()?;
        Ok(PreparedQueueRemoval { ids, positions })
    }

    pub(crate) fn remove_prepared_queue_entries(
        &self,
        selection: PreparedQueueRemoval,
    ) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM playlist_entries NOT INDEXED WHERE playlist_id=0 AND id IN (SELECT value FROM json_each(?1))", [&selection.ids])?;
        close_gaps(&tx, &selection.positions, 0)?;
        tx.commit()?;
        Ok(!selection.positions.is_empty())
    }

    #[cfg(test)]
    pub(crate) fn remove_queue_entries(&self, ids: &[u64]) -> Result<bool> {
        self.remove_prepared_queue_entries(self.prepare_queue_removal(ids)?)
    }

    pub(crate) fn reorder_queue(&self, ids: &[u64]) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let total: usize = tx.query_row(
            "SELECT COALESCE(MAX(position)+1,0) FROM playlist_entries WHERE playlist_id=0",
            [],
            |row| integer(row, 0),
        )?;
        ensure!(
            total == ids.len(),
            "Queue order does not contain every entry"
        );
        let changed = reorder_interval(&tx, 0, ids)?;
        tx.commit()?;
        Ok(changed)
    }

    pub(crate) fn move_queue_entries(&self, ids: &[u64], index: usize) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let input_len = ids.len();
        let ids = serde_json::to_string(ids)?;
        let selected = tx.prepare("SELECT id,position FROM playlist_entries NOT INDEXED WHERE playlist_id=0 AND id IN (SELECT value FROM json_each(?1)) ORDER BY position")?.query_map([&ids], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        if selected.len() != input_len {
            let requested: usize = tx.query_row(
                "SELECT COUNT(DISTINCT value) FROM json_each(?1)",
                [&ids],
                |row| integer(row, 0),
            )?;
            ensure!(requested == selected.len(), "Queue entry not found");
        }
        let total: usize = tx.query_row(
            "SELECT COALESCE(MAX(position)+1,0) FROM playlist_entries WHERE playlist_id=0",
            [],
            |row| integer(row, 0),
        )?;
        // Index is an insertion slot after removing the distinct selection.
        // The last slot appends; larger destinations are invalid, not clamped.
        ensure!(
            index <= total - selected.len(),
            "Queue target position out of range"
        );
        let insertion = i64::try_from(index)?;
        let changed = move_selection(&tx, 0, &selected, insertion)?;
        tx.commit()?;
        Ok(changed)
    }

    pub(crate) fn clear_queue(&self) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let changed = delete_queue_rows(&tx)?;
        tx.commit()?;
        Ok(changed)
    }

    pub(crate) fn deduplicate_queue(&self) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        // Removed slots are the original non-first occurrences, even when the
        // playing occurrence is relocated to replace its track's first one.
        let positions = tx
            .prepare("WITH repeated AS (
                SELECT track_id,MIN(position) AS first FROM playlist_entries INDEXED BY playlist_order
                WHERE playlist_id=0 GROUP BY track_id HAVING COUNT(*)>1
             ) SELECT e.position FROM repeated
             CROSS JOIN playlist_entries AS e INDEXED BY playlist_track_lookup
             WHERE e.playlist_id=0 AND e.track_id=repeated.track_id AND e.position>repeated.first
             ORDER BY e.position")?
            .query_map([], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if positions.is_empty() {
            return Ok(false);
        }
        let current: Option<(i64, i64, i64)> = tx
            .query_row(
                "SELECT id,track_id,position FROM playlist_entries
                 WHERE playlist_id=0 AND id=(SELECT current_queue_entry_id FROM rivu_meta)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        // Delete the first occurrence instead if the playing occurrence is a duplicate.
        // Compaction still uses the unmodified set of original duplicate slots.
        let relocation = if let Some((id, track_id, position)) = current
            && positions.binary_search(&position).is_ok()
        {
            let first: i64 = tx.query_row(
                "SELECT MIN(position) FROM playlist_entries WHERE track_id=?1 AND playlist_id=0",
                [track_id],
                |row| row.get(0),
            )?;
            Some((id, position, first))
        } else {
            None
        };
        {
            let mut delete = tx.prepare_cached(
                "DELETE FROM playlist_entries WHERE id IN (
                    SELECT e.id FROM json_each(?1) AS p
                    CROSS JOIN playlist_entries AS e INDEXED BY playlist_order
                    WHERE e.playlist_id=0 AND e.position=CASE p.value WHEN ?2 THEN ?3 ELSE p.value END
                )",
            )?;
            let mut encoded = Vec::new();
            let original = relocation.map(|(_, position, _)| position);
            let first = relocation.map(|(_, _, first)| first);
            for batch in positions.chunks(CLEAR_BATCH_SIZE) {
                encoded.clear();
                serde_json::to_writer(&mut encoded, batch)?;
                let encoded = std::str::from_utf8(&encoded)?;
                delete.execute(params![encoded, original, first])?;
            }
        }
        if let Some((id, _, first)) = relocation {
            tx.execute(
                "UPDATE playlist_entries SET position=?2 WHERE id=?1 AND playlist_id=0",
                params![id, first],
            )?;
        }
        close_gaps(&tx, &positions, 0)?;
        tx.commit()?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
