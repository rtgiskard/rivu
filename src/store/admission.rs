use super::positions::insert_staged_tracks;
use super::scan::{
    effective_source_from_row, effective_source_select, encode_probe_version,
    staged_bitrate_update_sql, staged_catalog_changes, staged_insert_sql, staged_size_and_bitrate,
    staged_table_schema, staged_update_sql,
};
use super::{CatalogChanges, Store};
use crate::library::ExternalAdmission;
use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};

impl Store {
    /// Refresh exact ordinary identities and queue their requested occurrences in
    /// one transaction. No absence, relocation or duration policy is involved.
    pub(crate) fn admit_external_queue(
        &self,
        admission: &ExternalAdmission,
        index: Option<usize>,
        current_id: Option<u64>,
    ) -> Result<(usize, CatalogChanges, usize)> {
        let tx = self.conn.unchecked_transaction()?;
        let current_id = current_id
            .map(i64::try_from)
            .transpose()
            .context("Queue entry ID exceeds database range")?;
        let observed = || {
            tx.query_row(
                effective_source_select!(
                    "(SELECT track_id FROM playlist_entries WHERE playlist_id=0 AND id=?1)"
                ),
                [current_id],
                effective_source_from_row,
            )
            .optional()
        };
        let current_before = observed()?;
        tx.execute_batch(&format!(
            "CREATE TEMP TABLE external_sources({})",
            staged_table_schema("ordinal INTEGER PRIMARY KEY,resolved_id INTEGER", false),
        ))?;
        {
            let mut existing = tx.prepare_cached("SELECT id FROM tracks INDEXED BY tracks_path WHERE path=?1 AND CASE WHEN cue_sheet IS NULL THEN 0 ELSE NULL END = 0 ORDER BY id LIMIT 1")?;
            let mut stage = tx.prepare("INSERT INTO external_sources VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)")?;
            for (ordinal, record) in admission.records().iter().enumerate() {
                let path = record
                    .path
                    .to_str()
                    .context("External source path is not UTF-8")?;
                let id = existing
                    .query_row([path], |row| row.get::<_, i64>(0))
                    .optional()?;
                let media = &record.media;
                let (size, bitrate, bitrate_exact) =
                    staged_size_and_bitrate(record.size, media.bitrate_bps, media.bitrate_exact)?;
                stage.execute(params![
                    i64::try_from(ordinal)?,
                    id,
                    path,
                    record
                        .fingerprint
                        .as_ref()
                        .map(|hash| hash.as_bytes().as_slice()),
                    size,
                    record.modified_ns,
                    media.title,
                    media.artist,
                    media.album,
                    media.duration,
                    media.codec,
                    i64::from(media.channels),
                    i64::from(media.sample_rate),
                    encode_probe_version(record.probe_provenance),
                    bitrate,
                    bitrate_exact,
                    media.track_number,
                    media.disc_number,
                    media.bits_per_sample,
                    media.release_date,
                    media.replaygain_track_gain,
                ])?;
            }
        }
        // Preserve playback's more precise bitrate only for unchanged content,
        // exactly as ordinary scans do; fresh encoded content replaces old facts.
        tx.execute(
            &staged_bitrate_update_sql("external_sources", false),
            [i64::MIN],
        )?;
        let mut impacts = staged_catalog_changes(&tx, "external_sources", false)?;
        let changed = tx.execute(&staged_update_sql("external_sources", false), [])?;
        let added = tx.execute(
            &staged_insert_sql("external_sources", false, "ORDER BY ordinal"),
            [],
        )?;
        tx.execute("UPDATE external_sources AS s SET resolved_id=(SELECT id FROM tracks INDEXED BY tracks_path WHERE path=s.path AND CASE WHEN cue_sheet IS NULL THEN 0 ELSE NULL END = 0 ORDER BY id LIMIT 1) WHERE resolved_id IS NULL", [])?;
        tx.execute_batch("CREATE TEMP TABLE insertion_tracks(ordinal INTEGER PRIMARY KEY,track_id INTEGER NOT NULL);")?;
        {
            let mut stage = tx.prepare(
                "INSERT INTO insertion_tracks(ordinal,track_id) VALUES(?1,(SELECT resolved_id FROM external_sources WHERE ordinal=?2))",
            )?;
            for (ordinal, &source_index) in admission.occurrences().iter().enumerate() {
                stage.execute(params![
                    i64::try_from(ordinal)?,
                    i64::try_from(source_index)?,
                ])?;
            }
        }
        let count = insert_staged_tracks(&tx, 0, index)?;
        tx.execute(
            "UPDATE rivu_meta SET current_queue_entry_id=?1 WHERE singleton=1 AND current_queue_entry_id IS NOT ?1",
            [current_id],
        )?;
        tx.execute_batch("DROP TABLE external_sources;")?;
        impacts.current_track = Some(observed()? != current_before);
        tx.commit()?;
        impacts.changed = changed != 0 || added != 0;
        impacts.queue_structure = count != 0;
        if impacts.changed {
            self.invalidate_caches();
        }
        Ok((count, impacts, added))
    }
}

#[cfg(test)]
mod tests;
