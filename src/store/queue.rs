use super::Store;
use anyhow::{Context, Result, ensure};
use rivu_protocol::model::QueueState;
use rusqlite::{OptionalExtension, params};
use std::collections::HashSet;

mod order;
mod query;
mod write;

pub(super) use write::delete_queue_rows;

pub(crate) struct PreparedQueueRemoval {
    ids: String,
    positions: Vec<i64>,
}

const QUEUE_LENGTH_SQL: &str =
    "SELECT COALESCE(MAX(position)+1,0) FROM playlist_entries WHERE playlist_id=0";

pub(super) fn integer<T: TryFrom<i64>>(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<T> {
    let value = row.get::<_, i64>(index)?;
    T::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

fn optional_integer<T: TryFrom<i64>>(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<Option<T>> {
    row.get::<_, Option<i64>>(index)?
        .map(|value| {
            T::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
        })
        .transpose()
}

impl Store {
    /// Committed queue facts; Core owns and attaches the revision tokens.
    pub(crate) fn queue_projection(&self) -> Result<QueueState> {
        let mut statement = self.conn.prepare_cached(
            "SELECT current_queue_entry_id,
                    (SELECT position FROM playlist_entries WHERE playlist_id=0 AND id=current_queue_entry_id),
                    (SELECT COALESCE(MAX(position)+1,0) FROM playlist_entries WHERE playlist_id=0)
             FROM rivu_meta WHERE singleton=1",
        )?;
        Ok(statement.query_row([], |row| {
            Ok(QueueState {
                total: integer(row, 2)?,
                current_id: optional_integer(row, 0)?,
                current_position: optional_integer(row, 1)?,
                ..QueueState::default()
            })
        })?)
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
        let mut statement = self.conn.prepare_cached(
            "SELECT id FROM playlist_entries NOT INDEXED
             WHERE playlist_id=0 AND id IN (SELECT value FROM json_each(?1))",
        )?;
        Ok(statement
            .query_map([serde_json::to_string(ids)?], |row| integer(row, 0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn queued_track(&self, track_id: i64) -> Result<Option<u64>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT id FROM playlist_entries WHERE playlist_id=0 AND track_id=?1
             ORDER BY position,id LIMIT 1",
        )?;
        Ok(statement
            .query_row([track_id], |row| integer(row, 0))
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
            let saved: bool = self.conn.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM rivu_meta WHERE singleton=1 AND current_queue_entry_id IS ?1)",
            )?.query_row([current], |row| row.get(0))?;
            ensure!(saved, "Queue current selection was not saved");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
