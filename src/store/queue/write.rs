use super::{PreparedQueueRemoval, integer};
use crate::store::Store;
use crate::store::positions::{
    append_sources, append_track_ids, close_gaps, copy_into_empty_collection, insert_tracks,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, Transaction, params};
use std::path::PathBuf;

pub(super) const CLEAR_BATCH_SIZE: usize = 4096;

pub(in crate::store) fn delete_queue_rows(tx: &Transaction<'_>) -> Result<bool> {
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

impl Store {
    pub(crate) fn enqueue_track(&self, track_id: i64) -> Result<u64> {
        let tx = self.conn.unchecked_transaction()?;
        let queue_id = tx
            .prepare_cached(
                "INSERT INTO playlist_entries(playlist_id,track_id,position)
                 SELECT 0,id,(SELECT COALESCE(MAX(position)+1,0) FROM playlist_entries WHERE playlist_id=0)
                 FROM tracks WHERE id=?1 RETURNING id",
            )?
            .query_row([track_id], |row| integer(row, 0))
            .optional()?
            .with_context(|| format!("Track {track_id} does not exist"))?;
        tx.commit()?;
        Ok(queue_id)
    }

    pub(crate) fn enqueue_tracks(&self, ids: &[i64]) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let changed = append_track_ids(&tx, 0, ids)?;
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
        let changed = append_sources(&tx, 0, &directories, &ids)?;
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
        let count = insert_tracks(&tx, 0, index, ids, directories)?;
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
            copy_into_empty_collection(&tx, playlist, 0)? != 0,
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
        let missing: Option<i64> = tx.query_row(
            "SELECT requested.value FROM json_each(?1) AS requested
             WHERE NOT EXISTS (SELECT 1 FROM playlist_entries AS e WHERE e.id=requested.value AND e.playlist_id=0)
             LIMIT 1",
            [&ids], |row| row.get(0),
        ).optional()?;
        if let Some(id) = missing {
            anyhow::bail!("Queue entry not found: {id}");
        }
        let positions = tx
            .prepare(
                "SELECT position FROM playlist_entries NOT INDEXED
                 WHERE playlist_id=0 AND id IN (SELECT value FROM json_each(?1)) ORDER BY position",
            )?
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
        tx.execute(
            "DELETE FROM playlist_entries NOT INDEXED
             WHERE playlist_id=0 AND id IN (SELECT value FROM json_each(?1))",
            [&selection.ids],
        )?;
        close_gaps(&tx, &selection.positions, 0)?;
        tx.commit()?;
        Ok(!selection.positions.is_empty())
    }

    #[cfg(test)]
    pub(crate) fn remove_queue_entries(&self, ids: &[u64]) -> Result<bool> {
        self.remove_prepared_queue_entries(self.prepare_queue_removal(ids)?)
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
