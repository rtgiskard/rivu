use super::*;

use rivu_presentation::{
    history::{activity_key, compare_recent, playback_activity, reorder_changed_rows},
    navigation::{QueueLocateMiss, queue_offset},
};

#[derive(Default)]
pub(in crate::terminal) struct RecentTracks {
    pub(in crate::terminal) source: Arc<Vec<HistoryEntry>>,
    pub(in crate::terminal) entries: PagedList<usize>,
    pub(in crate::terminal) playback: Option<(i64, i64)>,
}

impl RecentTracks {
    pub(super) fn selected(&self) -> Option<&HistoryEntry> {
        self.source.get(*self.entries.selected()?)
    }

    pub(in crate::terminal) fn played_at(&self, entry: &HistoryEntry) -> i64 {
        activity_key(entry, self.playback).0
    }

    pub(super) fn sync(&mut self, state: &TuiSnapshot, query: &str) {
        let source = &state.library.history;
        let playback = playback_activity(
            state.playback.status,
            state.current_track().map(|track| track.id),
            state.playback.last_heard_at,
        );
        let rebuild = !self.entries.loaded || !Arc::ptr_eq(&self.source, source);
        let previous_playback = self.playback;
        if !rebuild && previous_playback == playback {
            return;
        }
        let selected_id = self.selected().map(|entry| entry.track_id);
        let old_position = self.entries.selection.selected().unwrap_or(0);
        self.playback = playback;
        let compare = |a, b| compare_recent(source, playback, true, a, b);
        if rebuild {
            let mut indices = self.entries.pages.remove(&0).unwrap_or_default();
            indices.clear();
            let normalized_query = query.to_lowercase();
            indices.extend((0..source.len().min(256)).filter(|&index| {
                normalized_query.is_empty()
                    || source[index]
                        .title
                        .to_lowercase()
                        .contains(&normalized_query)
            }));
            indices.sort_unstable_by(|&a, &b| compare(a, b));
            self.source = Arc::clone(source);
            let total = indices.len();
            self.entries.clear();
            self.entries.insert(0, total.max(1), total, indices);
        } else if let Some(indices) = self.entries.pages.get_mut(&0) {
            let affected = [previous_playback, playback].map(|current| {
                current.and_then(|(id, _)| {
                    indices
                        .iter()
                        .position(|&index| source[index].track_id == id)
                })
            });
            if reorder_changed_rows(indices, affected, compare).is_none() {
                return;
            }
        }
        self.entries.columns = None;
        let indices = &self.entries.pages[&0];
        let selected = selected_id
            .and_then(|id| {
                indices
                    .iter()
                    .position(|&index| source[index].track_id == id)
            })
            .unwrap_or(old_position.min(indices.len().saturating_sub(1)));
        self.entries
            .selection
            .select((!indices.is_empty()).then_some(selected));
        self.entries.set_viewport(self.entries.viewport_rows);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum QueueLocator {
    RestoreSelection(u64),
    LocateNow(u64),
}

#[derive(Default)]
pub(in crate::terminal) struct QueuePage {
    pub(super) rows: PagedList<QueueRow>,
    pub(super) locator: Option<QueueLocator>,
    pub(super) selected_id: Option<u64>,
}

impl std::ops::Deref for QueuePage {
    type Target = PagedList<QueueRow>;
    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

impl std::ops::DerefMut for QueuePage {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.rows
    }
}

impl QueuePage {
    pub(super) fn sync_snapshot(
        &mut self,
        previous: &TuiSnapshot,
        next: &TuiSnapshot,
        filter: &str,
        page_size_changed: bool,
        retain_display: bool,
    ) {
        if page_size_changed {
            self.rows.clear_pages();
            self.rows.fetch_size = 0;
        }
        let changes = ReadKind::Queue.changes(previous, next, filter);
        if !changes.rows_changed {
            return;
        }
        if !changes.coordinates_changed {
            self.rows.invalidate_pages(retain_display);
            return;
        }
        self.preserve_selection();
        let selected = self.rows.selection.selected().unwrap_or(0);
        let filtered_total = self.rows.total;
        self.rows.invalidate(retain_display);
        if filter.is_empty() {
            self.rows.total = next.queue.total;
            self.rows.loaded = true;
            self.rows
                .selection
                .select((next.queue.total != 0).then(|| selected.min(next.queue.total - 1)));
        } else {
            self.rows.total = filtered_total;
            // An old empty match set cannot suppress the refreshed first page.
            self.rows.loaded = filtered_total != 0;
        }
        if next.queue.total == 0 {
            self.rows.discard_refresh();
            self.rows.total = 0;
            self.rows.loaded = true;
            self.rows.selection.select(None);
            self.locator = None;
            self.selected_id = None;
        }
        self.rows.set_viewport(self.rows.viewport_rows);
    }

    pub(super) fn demand(
        &self,
        state: &TuiSnapshot,
        limit: usize,
    ) -> Option<(ReadKind<'_>, usize)> {
        if state.queue.total == 0 {
            return None;
        }
        Some(match self.locator {
            Some(QueueLocator::RestoreSelection(id) | QueueLocator::LocateNow(id)) => {
                (ReadKind::QueueSelection(id), 0)
            }
            None => (ReadKind::Queue, self.rows.next_offset(limit)?),
        })
    }

    pub(super) fn refilter(&mut self, state: &TuiSnapshot) {
        self.cancel_locate_now();
        self.preserve_selection();
        self.rows.clear();
        self.rows.selection.select(Some(0));
        if state.queue.total == 0 {
            self.rows.loaded = true;
            self.rows.selection.select(None);
            self.locator = None;
            self.selected_id = None;
        }
    }

    fn cancel_locate_now(&mut self) {
        if matches!(self.locator, Some(QueueLocator::LocateNow(_))) {
            self.locator = None;
        }
    }

    fn preserve_selection(&mut self) {
        if self.locator.is_none() {
            self.locator = self
                .rows
                .selected()
                .map(|row| row.id)
                .or(self.selected_id)
                .map(QueueLocator::RestoreSelection);
        }
    }

    pub(super) fn accept_page(
        &mut self,
        request: &ReadSpec,
        page: rivu_protocol::model::Page<QueueRow>,
    ) {
        self.rows
            .insert(request.offset, request.limit, page.total, page.rows);
        if self.rows.total == 0 {
            self.selected_id = None;
        } else if let Some(row) = self.rows.selected() {
            self.selected_id = Some(row.id);
        }
    }

    // A failed selection recovery is silent. Only an explicit :now reports a miss.
    pub(super) fn locate(
        &mut self,
        queue_id: u64,
        rows: &[QueueIdentity],
        filtered: bool,
    ) -> Option<QueueLocateMiss> {
        let explicit = matches!(self.locator.take(), Some(QueueLocator::LocateNow(_)));
        match queue_offset(rows, queue_id, filtered) {
            Ok(offset) => {
                self.rows.selection.select(Some(offset));
                self.rows.set_viewport(self.rows.viewport_rows);
                self.selected_id = Some(queue_id);
                None
            }
            Err(miss) => {
                self.selected_id = None;
                explicit.then_some(miss)
            }
        }
    }
}

#[derive(Default)]
pub(in crate::terminal) struct LibraryPage {
    pub(super) rows: PagedList<LibraryRow>,
    pub(super) anchor: Option<i64>,
    pub(super) selected_id: Option<i64>,
}

impl From<PagedList<LibraryRow>> for LibraryPage {
    fn from(rows: PagedList<LibraryRow>) -> Self {
        Self {
            rows,
            ..Self::default()
        }
    }
}

impl std::ops::Deref for LibraryPage {
    type Target = PagedList<LibraryRow>;
    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

impl std::ops::DerefMut for LibraryPage {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.rows
    }
}

impl LibraryPage {
    fn selected_identity(&self) -> Option<i64> {
        self.rows.selected().map(|row| row.id).or(self.selected_id)
    }

    pub(super) fn invalidate(&mut self, coordinates_changed: bool, retain_display: bool) {
        if coordinates_changed {
            self.anchor = self.anchor.or_else(|| self.selected_identity());
        }
        self.rows.invalidate(retain_display);
    }

    pub(super) fn refilter(&mut self) {
        self.invalidate(true, false);
        self.rows.selection.select(Some(0));
    }

    pub(super) fn demand<'a>(
        &'a self,
        query: &'a str,
        limit: usize,
    ) -> Option<(ReadKind<'a>, usize)> {
        Some(match self.anchor {
            Some(track_id) => (ReadKind::LibrarySelection(track_id), 0),
            None => (ReadKind::Search(query), self.rows.next_offset(limit)?),
        })
    }

    pub(super) fn locate(&mut self, location: rivu_protocol::model::LibraryLocateResult) {
        self.selected_id = None;
        if let rivu_protocol::model::LibraryLocateResult::Located(location) = location {
            self.selected_id = self.anchor;
            self.rows.total = location.total;
            self.rows.loaded = true;
            self.rows.selection.select(Some(location.offset));
            self.rows.set_viewport(self.rows.viewport_rows);
        }
        self.anchor = None;
    }

    pub(super) fn accept_page(
        &mut self,
        request: &ReadSpec,
        page: rivu_protocol::model::Page<LibraryRow>,
    ) {
        self.rows
            .insert(request.offset, request.limit, page.total, page.rows);
        if let Some(row) = self.rows.selected() {
            self.selected_id = Some(row.id);
        } else if self.rows.total == 0 {
            self.selected_id = None;
        }
    }

    pub(super) fn navigate(&mut self, action: Action, page_size: usize) -> bool {
        let changed = self.rows.navigate_action(action, page_size);
        if changed {
            self.anchor = None;
            self.selected_id = self.rows.selected().map(|row| row.id);
        }
        changed
    }
}

pub(in crate::terminal) struct PlaylistDetail {
    pub(in crate::terminal) playlist_id: i64,
    pub(in crate::terminal) name: String,
    pub(in crate::terminal) summary_dirty: bool,
    pub(in crate::terminal) failed_summary: Option<Arc<ReadSpec>>,
    pub(in crate::terminal) entries: PagedList<PlaylistEntryRow>,
    pub(in crate::terminal) entry_anchor: Option<i64>,
    pub(in crate::terminal) selected_entry_id: Option<i64>,
}

/// Only the active directory's bounded pages are retained. Ancestors store
/// navigation coordinates, not directory contents.
#[derive(Default)]
pub(in crate::terminal) struct LibraryTree {
    pub(in crate::terminal) directory: PathBuf,
    pub(in crate::terminal) roots: Vec<PathBuf>,
    pub(in crate::terminal) ancestors: Vec<(PathBuf, ListState, usize)>,
    pub(in crate::terminal) entries: PagedList<DirectoryRow>,
    pub(in crate::terminal) other_tracks: bool,
    pub(super) other_present: Option<bool>,
    pub(in crate::terminal) favorite: Option<bool>,
    pub(in crate::terminal) missing: Option<bool>,
    pub(in crate::terminal) sort: rivu_protocol::model::LibrarySort,
    pub(in crate::terminal) anchor: Option<i64>,
    pub(in crate::terminal) selected_track_id: Option<i64>,
}

impl LibraryTree {
    pub(super) fn other_query(&self) -> ReadKind<'_> {
        ReadKind::OtherTracks {
            favorite: self.favorite,
            missing: self.missing,
            sort: self.sort,
            anchor: self.anchor,
        }
    }

    pub(super) fn selected_track(&self) -> Option<i64> {
        match self.entries.selected()? {
            DirectoryRow::Track(track) => Some(track.id),
            _ => None,
        }
    }

    pub(super) fn preserve_track(&mut self) {
        self.anchor = self
            .anchor
            .or_else(|| self.selected_track())
            .or(self.selected_track_id);
    }

    pub(super) fn roots(configured: &[PathBuf]) -> Vec<PathBuf> {
        let mut roots: Vec<_> = configured
            .iter()
            .filter(|path| !path.as_os_str().is_empty())
            .cloned()
            .collect();
        roots.sort();
        roots.dedup();
        roots
    }

    pub(super) fn new(configured: &[PathBuf]) -> Self {
        Self {
            roots: Self::roots(configured),
            ..Self::default()
        }
    }

    pub(super) fn activate(&mut self) -> Option<Command> {
        match self.entries.selected()? {
            DirectoryRow::OtherTracks => {
                self.other_tracks = true;
                self.anchor = None;
                self.selected_track_id = None;
                self.ancestors.push((
                    PathBuf::new(),
                    std::mem::take(&mut self.entries.selection),
                    self.entries.viewport_rows,
                ));
                self.entries = PagedList::default();
                None
            }
            DirectoryRow::Directory { path } => {
                let path = path.clone();
                self.anchor = None;
                self.selected_track_id = None;
                self.ancestors.push((
                    std::mem::replace(&mut self.directory, path),
                    std::mem::take(&mut self.entries.selection),
                    self.entries.viewport_rows,
                ));
                self.entries = PagedList::default();
                None
            }
            DirectoryRow::Track(track) => Some(Command::Play { track_id: track.id }),
        }
    }

    pub(super) fn parent(&mut self) -> bool {
        let Some((directory, selection, viewport_rows)) = self.ancestors.pop() else {
            return false;
        };
        self.directory = directory;
        self.other_tracks = false;
        self.anchor = None;
        self.selected_track_id = None;
        self.entries = PagedList {
            selection,
            viewport_rows,
            ..PagedList::default()
        };
        true
    }
}
