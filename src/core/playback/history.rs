use super::*;

#[derive(Default)]
pub(super) struct HistoryWrites {
    pending: Vec<(i64, i64)>, // (track_id, played_at)
    error: Option<String>,
}

impl Core {
    pub(super) fn record_started_history(&mut self, track_id: i64, played_at: i64, can_save: bool) {
        let can_project = can_save
            && !self.transport.history_pending
            && self.transport.history_writes.pending.is_empty();
        self.queue_history_time(track_id, played_at);
        let entry = match self
            .state
            .current_track()
            .filter(|track| track.id == track_id && !self.projections.current_track)
        {
            Some(track) => Ok(Some(history_entry(track, played_at))),
            None => self
                .store
                .track(track_id)
                .map(|track| track.map(|track| history_entry(&track, played_at))),
        };
        let projected = match entry {
            Ok(Some(entry)) => {
                let history = &mut self.state.library.history;
                let index = history.iter().position(|row| row.track_id == track_id);
                // A visible entry moving back can expose a row beyond a full page.
                let projected = can_project
                    && (history.len() < MAX_QUERY_ROWS
                        || index.is_none()
                        || history.last().is_some_and(|last| {
                            (played_at, track_id) >= (last.played_at, last.track_id)
                        }));
                insert_history_entry(history, index, entry);
                self.publish();
                projected
            }
            Ok(None) => false,
            Err(error) => {
                self.transport.history_pending = true;
                self.state.system.last_error = Some(format!(
                    "Reading playback history metadata failed: {error:#}"
                ));
                false
            }
        };
        if can_save {
            self.flush_pending_history(Some((track_id, projected)));
        }
    }

    pub(in crate::core) fn forget_pending_history(&mut self, ids: &[i64]) -> bool {
        self.forget_history_where(|id| ids.contains(&id))
    }

    pub(in crate::core) fn forget_history_where(&mut self, removed: impl Fn(i64) -> bool) -> bool {
        self.transport
            .history_writes
            .pending
            .retain(|&(id, _)| !removed(id));
        self.clear_resolved_history_error();
        if self
            .state
            .library
            .history
            .iter()
            .any(|entry| removed(entry.track_id))
        {
            Arc::make_mut(&mut self.state.library.history).retain(|entry| !removed(entry.track_id));
            return true;
        }
        false
    }

    pub(super) fn update_stopped_history_time(&mut self, id: i64, at: i64) {
        let history = &mut self.state.library.history;
        if let Some(index) = history
            .iter()
            .position(|row| row.track_id == id && row.played_at != at)
        {
            let history = Arc::make_mut(history);
            let mut entry = history.remove(index);
            entry.played_at = at;
            insert_ordered_history(history, entry);
        }
    }

    pub(in crate::core) fn queue_history_time(&mut self, id: i64, at: i64) {
        let pending = &mut self.transport.history_writes.pending;
        if let Some((last_id, played_at)) = pending.last_mut()
            && *last_id == id
        {
            *played_at = at;
            return;
        }
        pending.retain(|&(track, _)| track != id);
        if pending.len() == MAX_QUERY_ROWS {
            pending.remove(0);
        }
        pending.push((id, at));
    }

    pub(super) fn flush_pending_history(&mut self, started: Option<(i64, bool)>) {
        // A fresh start attempts only its own row. A later drain retries all rows.
        let projected = started.is_some_and(|(_, projected)| projected);
        let mut i = 0;
        while i < self.transport.history_writes.pending.len() {
            let (id, played_at) = self.transport.history_writes.pending[i];
            if started.is_some_and(|(track, _)| track != id) {
                i += 1;
                continue;
            }
            match self.store.mark_played(id, played_at) {
                Ok(stats) => {
                    self.transport.history_writes.pending.remove(i);
                    if let Some(stats) = stats {
                        self.transport.history_pending |= stats.changed && !projected;
                        self.update_track_stats(id, stats);
                    } else {
                        self.forget_pending_history(&[id]);
                        self.transport.history_pending = true;
                    }
                }
                Err(error) => {
                    self.report_activity_error(&error);
                    if matches!(
                        error
                            .downcast_ref::<rusqlite::Error>()
                            .and_then(rusqlite::Error::sqlite_error_code),
                        Some(
                            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                        )
                    ) {
                        break;
                    }
                    i += 1;
                }
            }
            if started.is_some() {
                break;
            }
        }
    }

    fn report_activity_error(&mut self, error: &anyhow::Error) {
        let message = format!("Saving recent playback failed: {error:#}");
        self.state.system.last_error = Some(message.clone());
        self.transport.history_writes.error = Some(message);
    }

    pub(in crate::core) fn has_pending_history_writes(&self) -> bool {
        !self.transport.history_writes.pending.is_empty()
    }

    pub(in crate::core) fn prune_removed_history(&mut self) -> Result<()> {
        let mut ids: Vec<_> = self
            .transport
            .history_writes
            .pending
            .iter()
            .map(|&(id, _)| id)
            .chain(
                self.state
                    .library
                    .history
                    .iter()
                    .map(|entry| entry.track_id),
            )
            .collect();
        if !ids.is_empty() {
            ids.sort_unstable();
            ids.dedup();
            let removed = self.store.absent_track_ids(&ids)?;
            self.transport.history_pending |= self.forget_pending_history(&removed);
        }
        Ok(())
    }

    pub(in crate::core) fn history_save_error_visible(&self) -> bool {
        !self.transport.history_writes.pending.is_empty()
            && self
                .transport
                .history_writes
                .error
                .as_ref()
                .is_some_and(|error| self.state.system.last_error.as_ref() == Some(error))
    }

    pub(in crate::core) fn replace_history(
        &mut self,
        mut history: Vec<HistoryEntry>,
    ) -> Result<()> {
        self.transport.history_pending = true;
        for &(id, played_at) in &self.transport.history_writes.pending {
            merge_history_time(&self.store, &mut history, id, played_at)?;
        }
        self.state.library.history = Arc::new(history);
        self.transport.history_pending = false;
        Ok(())
    }

    pub(super) fn recover_playback_history(&mut self) {
        if self.transport.history_pending {
            if let Some(attempted) = &mut self.projections.request_attempts {
                attempted.history = true;
            }
            match self
                .store
                .history(MAX_QUERY_ROWS)
                .and_then(|rows| self.replace_history(rows))
            {
                Ok(()) => {}
                Err(error) => {
                    self.state.system.last_error = Some(format!(
                        "Refreshing playback history failed; previous history retained: {error:#}"
                    ));
                }
            }
        }
        self.clear_resolved_history_error();
    }

    fn clear_resolved_history_error(&mut self) {
        if self.transport.history_writes.pending.is_empty()
            && let Some(error) = self.transport.history_writes.error.take()
            && self.state.system.last_error.as_ref() == Some(&error)
        {
            self.state.system.last_error = None;
        }
    }

    pub(in crate::core) fn check_history_saved(&self) -> Result<()> {
        if !self.transport.history_writes.pending.is_empty() {
            anyhow::bail!(
                "{}",
                self.transport
                    .history_writes
                    .error
                    .as_deref()
                    .unwrap_or("Recent playback could not be saved")
            );
        }
        Ok(())
    }
}

fn merge_history_time(
    store: &Store,
    history: &mut Vec<HistoryEntry>,
    track_id: i64,
    played_at: i64,
) -> Result<()> {
    let entry = if let Some(index) = history.iter().position(|entry| entry.track_id == track_id) {
        if history[index].played_at == played_at {
            return Ok(());
        }
        let mut entry = history.remove(index);
        entry.played_at = played_at;
        entry
    } else if let Some(track) = store.track(track_id)? {
        history_entry(&track, played_at)
    } else {
        return Ok(());
    };
    insert_ordered_history(history, entry);
    Ok(())
}

fn history_entry(track: &Track, played_at: i64) -> HistoryEntry {
    HistoryEntry {
        track_id: track.id,
        title: track.title.clone(),
        play_count: track.play_count,
        played_at,
        favorite: track.favorite,
    }
}

fn insert_history_entry(
    history: &mut Arc<Vec<HistoryEntry>>,
    index: Option<usize>,
    entry: HistoryEntry,
) {
    if let Some(index) = index {
        if history[index] == entry {
            return;
        }
        Arc::make_mut(history).remove(index);
    }
    insert_ordered_history(Arc::make_mut(history), entry);
}

fn insert_ordered_history(history: &mut Vec<HistoryEntry>, entry: HistoryEntry) {
    let key = (entry.played_at, entry.track_id);
    let index = history.partition_point(|existing| (existing.played_at, existing.track_id) > key);
    if index < MAX_QUERY_ROWS {
        if history.len() == MAX_QUERY_ROWS {
            history.pop();
        }
        history.insert(index, entry);
    }
}
