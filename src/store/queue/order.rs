use super::{QUEUE_LENGTH_SQL, integer};
use crate::store::{Store, positions::move_selection};
use anyhow::{Context, Result, ensure};
use rusqlite::{Transaction, params};

impl Store {
    pub(crate) fn reorder_queue(&self, ids: &[u64]) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let total = queue_length(&tx)?;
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
        let selected = selected_entries(&tx, ids)?;
        let total = queue_length(&tx)?;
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
}

fn queue_length(tx: &Transaction<'_>) -> rusqlite::Result<usize> {
    tx.query_row(QUEUE_LENGTH_SQL, [], |row| integer(row, 0))
}

fn selected_entries(tx: &Transaction<'_>, ids: &[u64]) -> Result<Vec<(i64, i64)>> {
    let input_len = ids.len();
    let ids = serde_json::to_string(ids)?;
    let selected = tx
        .prepare(
            "SELECT id,position FROM playlist_entries NOT INDEXED
         WHERE playlist_id=0 AND id IN (SELECT value FROM json_each(?1)) ORDER BY position",
        )?
        .query_map([&ids], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if selected.len() != input_len {
        let requested: usize = tx.query_row(
            "SELECT COUNT(DISTINCT value) FROM json_each(?1)",
            [&ids],
            |row| integer(row, 0),
        )?;
        ensure!(requested == selected.len(), "Queue entry not found");
    }
    Ok(selected)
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
    tx.execute(
        "INSERT INTO queue_order_update(id,position)
         SELECT value,?2+CAST(key AS INTEGER) FROM json_each(?1)",
        params![serde_json::to_string(ids)?, start],
    )?;
    let matched: usize = tx.query_row(
        "SELECT COUNT(*) FROM queue_order_update JOIN playlist_entries USING(id)
         WHERE playlist_entries.playlist_id=0 AND playlist_entries.position>=?1 AND playlist_entries.position<?2",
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
