use super::Store;
use super::rows::{LIBRARY_ROW_COLUMNS, fingerprint_from_row, library_row_from_row};
use super::tracks::{search_filter, search_query};
use anyhow::{Context, Result, ensure};
use rivu_format::database::{DIRECTORY, ORDER, TITLE, eligible_title};
use rivu_protocol::model::{
    AlbumKey, AlbumSort, AlbumSummary, ArtworkSource, LibraryRow, MAX_QUERY_ROWS, Page,
};
use rusqlite::params;
use std::path::Path;

// Exact parent and effective title match the leading member-index expressions;
// descendants and same-titled albums in other directories are separate ranges.
pub(super) fn album_filter() -> String {
    format!(
        "{DIRECTORY}=?1 AND {TITLE}=?2 AND {}",
        eligible_title(TITLE)
    )
}

pub(super) fn eligible_member(alias: &str) -> String {
    eligible_title(&format!("{alias}.album"))
}

pub(super) fn representative(alias: &str) -> String {
    let directory = DIRECTORY.replace("path", &format!("{alias}.path"));
    format!(
        "({eligible} AND {alias}.id=(SELECT id FROM tracks INDEXED BY tracks_album_members WHERE {DIRECTORY}={directory} AND {TITLE}={alias}.album ORDER BY {ORDER} LIMIT 1))",
        eligible = eligible_member(alias)
    )
}

impl Store {
    pub fn albums_page(
        &self,
        query: Option<&str>,
        sort: AlbumSort,
        offset: usize,
        limit: usize,
    ) -> Result<Page<AlbumSummary>> {
        let filter = "?1 IS NULL OR instr(lower(p.title),lower(COALESCE(?1,'')))>0 OR EXISTS(SELECT 1 FROM album_artists WHERE directory=p.directory AND title=p.title AND instr(lower(artist),lower(COALESCE(?1,'')))>0)";
        let total =
            self.cached_count(super::CountDomain::Albums, &[query.unwrap_or("")], || {
                if query.unwrap_or("").is_empty() {
                    return Ok(self
                        .conn
                        .prepare_cached("SELECT COUNT(*) FROM albums")?
                        .query_row([], |row| row.get::<_, i64>(0))?
                        as usize);
                }
                Ok(self
                    .conn
                    .prepare_cached(&format!("SELECT COUNT(*) FROM albums AS p WHERE {filter}"))?
                    .query_row([query], |row| row.get::<_, i64>(0))? as usize)
            })?;
        let sql_offset = i64::try_from(offset)?;
        if limit == 0 || offset >= total {
            return Ok(Page {
                total,
                rows: Vec::new(),
            });
        }
        let order = match sort {
            AlbumSort::Title => "p.title,p.directory",
            AlbumSort::Artist => "COALESCE(p.artist,'Unknown artist'),p.title,p.directory",
        };
        // Unary + removes the directory column's TEXT affinity so SQLite can
        // seek the directory expression in tracks_album_members.
        let mut statement = self.conn.prepare_cached(&format!(
            "WITH page AS (
                SELECT directory,title,track_count,artist FROM albums AS p
                WHERE {filter} ORDER BY {order} LIMIT ?2 OFFSET ?3
             )
             SELECT p.directory,p.title,p.track_count,p.artist,r.id,r.path,r.fingerprint,
                 EXISTS(SELECT 1 FROM albums AS peer
                        WHERE COALESCE(peer.artist,'Unknown artist')=COALESCE(p.artist,'Unknown artist')
                          AND peer.title=p.title AND peer.artist IS p.artist AND peer.directory<>p.directory)
             FROM page AS p LEFT JOIN tracks AS r ON r.id=(
                SELECT id FROM tracks INDEXED BY tracks_album_members
                WHERE {DIRECTORY}=+p.directory AND {TITLE}=p.title ORDER BY {ORDER} LIMIT 1
             ) ORDER BY {order}"
        ))?;
        let mut rows =
            statement.query(params![query, limit.min(MAX_QUERY_ROWS) as i64, sql_offset])?;
        let mut summaries = Vec::with_capacity(limit.min(MAX_QUERY_ROWS).min(total - offset));
        let mut duplicates = Vec::new();
        while let Some(row) = rows.next()? {
            let directory: String = row.get(0)?;
            let title: String = row.get(1)?;
            let representative = ArtworkSource {
                id: row
                    .get::<_, Option<i64>>(4)?
                    .ok_or(rusqlite::Error::QueryReturnedNoRows)?,
                path: row.get::<_, String>(5)?.into(),
                fingerprint: fingerprint_from_row(row, 6)?,
            };
            let artist: Option<String> = row.get(3)?;
            if row.get(7)? {
                duplicates.push((summaries.len(), 0));
            }
            summaries.push(AlbumSummary {
                representative,
                key: AlbumKey {
                    directory: directory.into(),
                    title,
                },
                track_count: row.get::<_, i64>(2)? as usize,
                artist: artist.unwrap_or_default(),
                source_label: None,
            });
        }
        if !duplicates.is_empty() {
            self.label_album_sources(&mut summaries, &mut duplicates)?;
        }
        Ok(Page {
            total,
            rows: summaries,
        })
    }

    fn label_album_sources(
        &self,
        page: &mut [AlbumSummary],
        duplicates: &mut [(usize, usize)],
    ) -> Result<()> {
        let group = |i: usize| (&page[i].key.title, &page[i].artist);
        let suffix = |i: usize| page[i].key.directory.components().rev();
        duplicates.sort_unstable_by(|&(a, _), &(b, _)| {
            group(a)
                .cmp(&group(b))
                .then_with(|| suffix(a).cmp(suffix(b)))
        });
        let mut peers = self.conn.prepare_cached(
            "SELECT directory FROM albums WHERE title=?1 AND artist IS ?2
             AND COALESCE(artist,'Unknown artist')=COALESCE(?2,'Unknown artist')",
        )?;
        for entries in duplicates.chunk_by_mut(|a, b| group(a.0) == group(b.0)) {
            let (title, artist) = group(entries[0].0);
            let mut rows = peers.query(params![title, (!artist.is_empty()).then_some(artist)])?;
            while let Some(row) = rows.next()? {
                let path = Path::new(row.get_ref(0)?.as_str()?);
                // In reverse-component order only the two neighboring page entries
                // can gain a longer shared suffix. Stream off-page peers too.
                let (left, right) = match entries
                    .binary_search_by(|&(i, _)| suffix(i).cmp(path.components().rev()))
                {
                    Ok(i) => (i, i + 1),
                    Err(i) => (i, i),
                };
                for index in [
                    left.checked_sub(1),
                    (right < entries.len()).then_some(right),
                ]
                .into_iter()
                .flatten()
                {
                    let (i, shared) = &mut entries[index];
                    let count = suffix(*i)
                        .zip(path.components().rev())
                        .take_while(|(a, b)| a == b)
                        .count();
                    *shared = (*shared).max(count);
                }
            }
        }
        for &(i, shared) in duplicates.iter() {
            let directory = page[i]
                .key
                .directory
                .to_str()
                .context("Album directory is not UTF-8")?;
            let label = directory
                .rmatch_indices('/')
                .nth(shared)
                .and_then(|(pos, _)| directory.get(pos + 1..).filter(|s| !s.is_empty()))
                .unwrap_or(directory);
            page[i].source_label = Some(label.to_owned());
        }
        Ok(())
    }

    pub fn album_tracks_page(
        &self,
        key: &AlbumKey,
        query: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Page<LibraryRow>> {
        let directory = key
            .directory
            .to_str()
            .context("Album directory is not UTF-8")?;
        let query = search_query(query);
        let member_filter = || format!("{} AND {}", album_filter(), search_filter!("tracks", "?3"));
        let mut filter = None;
        let total = if let Some(query) = &query {
            self.cached_count(
                super::CountDomain::AlbumTracks,
                &[directory, &key.title, query],
                || {
                    let filter = filter.get_or_insert_with(member_filter);
                    Ok(self.conn.prepare_cached(&format!(
                        "SELECT COUNT(*) FROM tracks INDEXED BY tracks_album_members WHERE {filter}"
                    ))?.query_row(params![directory, key.title, query], |row| row.get::<_, i64>(0))? as usize)
                },
            )?
        } else {
            self.conn.prepare_cached(
                "SELECT COALESCE((SELECT track_count FROM albums WHERE directory=?1 AND title=?2),0)",
            )?.query_row(params![directory, key.title], |row| row.get::<_, i64>(0))? as usize
        };
        let empty = limit == 0 || offset >= total;
        let offset = i64::try_from(offset)?;
        if empty {
            return Ok(Page {
                total,
                rows: Vec::new(),
            });
        }
        let filter = filter.unwrap_or_else(member_filter);
        let mut statement = self.conn.prepare_cached(&format!("SELECT {LIBRARY_ROW_COLUMNS} FROM tracks INDEXED BY tracks_album_members WHERE {filter} ORDER BY {ORDER} LIMIT ?4 OFFSET ?5"))?;
        let rows = statement
            .query_map(
                params![
                    directory,
                    key.title,
                    query,
                    limit.min(MAX_QUERY_ROWS) as i64,
                    offset
                ],
                library_row_from_row,
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Page { total, rows })
    }

    pub(crate) fn album_track_ids(&self, key: &AlbumKey) -> Result<Vec<i64>> {
        let directory = key
            .directory
            .to_str()
            .context("Album directory is not UTF-8")?;
        let mut statement = self.conn.prepare_cached(&format!(
            "SELECT id FROM tracks INDEXED BY tracks_album_members WHERE {} ORDER BY {ORDER}",
            album_filter(),
        ))?;
        Ok(statement
            .query_map(params![directory, key.title], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn album_has_tracks(&self, key: &AlbumKey) -> Result<bool> {
        let directory = key
            .directory
            .to_str()
            .context("Album directory is not UTF-8")?;
        Ok(self
            .conn
            .prepare_cached(&format!(
                "SELECT EXISTS(SELECT 1 FROM tracks INDEXED BY tracks_album_members WHERE {})",
                album_filter()
            ))?
            .query_row(params![directory, key.title], |row| row.get(0))?)
    }

    pub(crate) fn replace_queue_with_album(&self, key: &AlbumKey) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE rivu_meta SET current_queue_entry_id=NULL WHERE singleton=1",
            [],
        )?;
        super::queue::delete_queue_rows(&tx)?;
        ensure!(insert_album_members(&tx, key, 0, 0)? != 0, "Album is empty");
        tx.commit()?;
        Ok(())
    }
}

pub(super) fn insert_album_members(
    tx: &rusqlite::Transaction<'_>,
    key: &AlbumKey,
    playlist_id: i64,
    start: i64,
) -> Result<usize> {
    let directory = key
        .directory
        .to_str()
        .context("Album directory is not UTF-8")?;
    Ok(tx.execute(
        &format!(
            "INSERT INTO playlist_entries(playlist_id,track_id,position)
            SELECT ?3,id,?4+(row_number() OVER (ORDER BY {ORDER})-1)
            FROM tracks INDEXED BY tracks_album_members WHERE {} ORDER BY {ORDER}",
            album_filter()
        ),
        params![directory, key.title, playlist_id, start],
    )?)
}
