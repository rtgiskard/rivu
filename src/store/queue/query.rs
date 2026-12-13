use super::{QUEUE_LENGTH_SQL, integer};
use crate::store::positions::collection_entry_locations;
use crate::store::rows::{LIBRARY_ROW_COLUMNS_QUALIFIED, library_row_at};
use crate::store::tracks::{search_filter, search_query};
use crate::store::{CountDomain, Store, batch_limit};
use anyhow::{Context, Result, ensure};
use rivu_protocol::model::{
    Batch, BatchContinuation, MAX_QUERY_ROWS, Page, QueryStamp, QueueCursor, QueueIdentity,
    QueueIdentityPage, QueueRow,
};
use rusqlite::{Row, params};

trait QueueProjection: Sized {
    const TRACK_COLUMNS: &'static str;
    const IDENTITY_ONLY: bool;

    fn tracks_join(filtered: bool) -> &'static str {
        if filtered || !Self::IDENTITY_ONLY {
            "JOIN tracks t ON t.id=q.track_id"
        } else {
            ""
        }
    }

    fn decode(row: &Row<'_>, cursor: QueueCursor, offset: usize) -> rusqlite::Result<Self>;
}

impl QueueProjection for QueueRow {
    const TRACK_COLUMNS: &'static str = LIBRARY_ROW_COLUMNS_QUALIFIED;
    const IDENTITY_ONLY: bool = false;

    fn decode(row: &Row<'_>, cursor: QueueCursor, offset: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            id: cursor.id,
            position: cursor.position,
            offset,
            track: library_row_at(row, 2)?,
        })
    }
}

impl QueueProjection for QueueIdentity {
    const TRACK_COLUMNS: &'static str = "q.track_id";
    const IDENTITY_ONLY: bool = true;

    fn decode(row: &Row<'_>, cursor: QueueCursor, offset: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            id: cursor.id,
            track_id: row.get(2)?,
            position: cursor.position,
            offset,
        })
    }
}

fn queue_cursor(row: &Row<'_>) -> rusqlite::Result<QueueCursor> {
    Ok(QueueCursor {
        position: integer(row, 1)?,
        id: integer(row, 0)?,
    })
}

impl Store {
    pub(crate) fn queue_page(
        &self,
        query: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Page<QueueRow>> {
        self.queue_page_with(search_query(query).as_deref(), offset, limit)
    }

    pub(crate) fn queue_identity_page(
        &self,
        query: Option<&str>,
        offset: usize,
        limit: usize,
        revisions: QueryStamp,
    ) -> Result<QueueIdentityPage> {
        let query = search_query(query);
        let Page { rows, total } =
            self.queue_page_with::<QueueIdentity>(query.as_deref(), offset, limit)?;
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
        self.cached_count(CountDomain::Queue, &[query.unwrap_or("")], || {
            if query.is_some() {
                let mut statement = self.conn.prepare_cached(concat!(
                    "SELECT COUNT(*) FROM playlist_entries q JOIN tracks t ON t.id=q.track_id ",
                    "WHERE q.playlist_id=0 AND ",
                    search_filter!("t", "?1"),
                ))?;
                Ok(statement.query_row([query], |row| integer(row, 0))?)
            } else {
                Ok(self
                    .conn
                    .prepare_cached(QUEUE_LENGTH_SQL)?
                    .query_row([], |row| integer(row, 0))?)
            }
        })
    }

    fn queue_page_with<T: QueueProjection>(
        &self,
        query: Option<&str>,
        offset: usize,
        limit: usize,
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
        let columns = T::TRACK_COLUMNS;
        let join = T::tracks_join(filtered);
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
            let cursor = queue_cursor(row)?;
            let rank = if filtered {
                offset + result.len()
            } else {
                cursor.position
            };
            result.push(T::decode(row, cursor, rank)?);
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
        self.queue_batch_with(query, after, limit, revisions)
    }

    pub(crate) fn queue_identity_batch(
        &self,
        query: Option<&str>,
        after: BatchContinuation<QueueCursor>,
        limit: usize,
        revisions: QueryStamp,
    ) -> Result<Batch<QueueIdentity, BatchContinuation<QueueCursor>>> {
        self.queue_batch_with(query, Some(after), limit, revisions)
    }

    fn queue_batch_with<T: QueueProjection>(
        &self,
        query: Option<&str>,
        after: Option<BatchContinuation<QueueCursor>>,
        limit: usize,
        revisions: QueryStamp,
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
        let columns = T::TRACK_COLUMNS;
        let join = T::tracks_join(filtered);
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
        // Identity pages already know the match count. Stop at the requested row
        // even when finding one more match would scan the rest of the queue.
        let sql_limit = if T::IDENTITY_ONLY {
            let remaining = self
                .queue_match_count(query.as_deref())?
                .saturating_sub(start);
            let size = remaining.min(limit as usize);
            rows.reserve_exact(size);
            has_more = remaining > size;
            size as i64
        } else {
            limit + 1
        };
        let mut result = statement.query(params![position, id, sql_limit, query])?;
        let mut next = None;
        while let Some(row) = result.next()? {
            let cursor = queue_cursor(row)?;
            let rank = if filtered {
                start
                    .checked_add(rows.len())
                    .context("Queue matching offset overflow")?
            } else {
                cursor.position
            };
            rows.push(T::decode(row, cursor, rank)?);
            if rows.len() == limit as usize {
                if !T::IDENTITY_ONLY {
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
        let decode =
            |row: &Row<'_>| QueueIdentity::decode(row, queue_cursor(row)?, integer(row, 3)?);
        if let [id] = ids {
            let Ok(id) = i64::try_from(*id) else {
                return Ok(Vec::new());
            };
            return collection_entry_locations(&self.conn, 0, query.as_deref(), &[id], decode);
        }
        let valid_ids: Vec<i64> = ids
            .iter()
            .filter_map(|&id| i64::try_from(id).ok())
            .collect();
        collection_entry_locations(&self.conn, 0, query.as_deref(), &valid_ids, decode)
    }
}
