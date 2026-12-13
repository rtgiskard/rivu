use super::*;

impl PlaylistDrag {
    pub(in crate::gui) fn targets_source(&self, destination: crate::gui::DragDestination) -> bool {
        destination.playlist_id() == Some(self.playlist_id)
    }

    fn accepts(&self, target: Option<i64>) -> bool {
        self.entry_ids
            .get()
            .is_some_and(|ids| !ids.is_empty() && target.is_none_or(|id| !ids.contains(&id)))
    }

    pub(in crate::gui::playlists) fn command(
        &self,
        target: Option<i64>,
        after: bool,
    ) -> Option<Command> {
        if !self.accepts(target) {
            return None;
        }
        let entry_ids = self.entry_ids.get()?;
        Some(Command::MovePlaylistEntries {
            playlist_id: self.playlist_id,
            entry_ids: entry_ids.clone(),
            before_entry_id: target,
            after,
            expected_revision: self.revision,
        })
    }
}

impl Playlists {
    pub(super) fn resolve_library_drag(
        &mut self,
        drag: &LibraryDrag,
        destination: crate::gui::DragDestination,
        cx: &mut Context<Self>,
    ) {
        self.refresh(cx);
        if self.can_transfer_content(drag, destination) {
            cx.emit(PlaylistEvent::ResolveLibrary(
                RefCell::new(Some(drag.nodes().to_vec())),
                destination,
            ));
        }
    }
    pub(super) fn drop_content(
        &mut self,
        drag: &crate::gui::ContentDrag,
        destination: crate::gui::DragDestination,
        cx: &mut Context<Self>,
    ) {
        self.refresh(cx);
        if self.can_transfer_content(drag, destination)
            && let Some(source) = drag.source()
        {
            cx.emit(PlaylistEvent::Transfer(
                RefCell::new(Some(source.clone())),
                destination,
            ));
        }
    }
    pub(super) fn transfer_list_drag(
        &mut self,
        drag: &ListDrag,
        destination: crate::gui::DragDestination,
        cx: &mut Context<Self>,
    ) {
        self.refresh(cx);
        if !self.can_transfer_content(drag, destination) {
            self.report_error(self.i18n.text("li-source-changed").to_owned(), cx);
            return;
        }
        if let Some(source) = drag
            .playlist()
            .filter(|source| source.targets_source(destination))
        {
            if matches!(destination, crate::gui::DragDestination::Playlist(_)) {
                self.move_playlist_entries(source, None, false, cx);
            }
        } else {
            cx.emit(PlaylistEvent::Transfer(
                RefCell::new(Some(TrackSource::Tracks(drag.track_ids()))),
                destination,
            ));
        }
    }
    pub(super) fn can_transfer_content(
        &self,
        value: &dyn std::any::Any,
        destination: crate::gui::DragDestination,
    ) -> bool {
        if let Some(source) = value
            .downcast_ref::<ListDrag>()
            .and_then(ListDrag::playlist)
            .filter(|source| source.targets_source(destination))
        {
            return destination.current(&self.state)
                && self.can_drop_playlist_entries(source, None);
        }
        crate::gui::list_interaction::can_transfer(
            value,
            &self.state,
            destination,
            self.library_selection_pending,
        )
    }
    pub(super) fn can_drop_playlist_row(
        &self,
        value: &dyn std::any::Any,
        destination: crate::gui::DragDestination,
        anchor: i64,
    ) -> bool {
        self.browser.playlists().selected() == destination.playlist_id()
            && self.browser.playlists().entries().playlist_id == destination.playlist_id()
            && self.browser.playlists().entries().query.is_none()
            && self.browser.playlists().track_selection.ready()
            && self
                .browser
                .playlists()
                .entries()
                .rows
                .iter()
                .any(|row| row.id == anchor)
            && self.can_transfer_content(value, destination)
            && value
                .downcast_ref::<ListDrag>()
                .and_then(ListDrag::playlist)
                .is_none_or(|drag| {
                    !drag.targets_source(destination)
                        || self.can_drop_playlist_entries(drag, Some(anchor))
                })
    }

    pub(super) fn drop_playlist_row(
        &mut self,
        value: &dyn std::any::Any,
        destination: crate::gui::DragDestination,
        anchor: i64,
        after: bool,
        cx: &mut Context<Self>,
    ) {
        self.refresh(cx);
        if !self.can_drop_playlist_row(value, destination, anchor) {
            if !self.can_transfer_content(value, destination) {
                self.report_error(self.i18n.text("li-source-changed").to_owned(), cx);
            }
            return;
        }
        if let Some(drag) = value.downcast_ref::<LibraryDrag>() {
            self.resolve_library_drag(drag, destination, cx);
        } else if let Some(drag) = value.downcast_ref::<crate::gui::ContentDrag>() {
            self.drop_content(drag, destination, cx);
        } else if let Some(drag) = value.downcast_ref::<ListDrag>() {
            if let Some(source) = drag
                .playlist()
                .filter(|source| source.targets_source(destination))
            {
                self.move_playlist_entries(source, Some(anchor), after, cx);
            } else {
                self.transfer_list_drag(drag, destination, cx);
            }
        }
    }
}

impl Playlists {
    pub(in crate::gui) fn can_drop_playlist_entries(
        &self,
        drag: &PlaylistDrag,
        target: Option<i64>,
    ) -> bool {
        self.browser.playlists().selected() == Some(drag.playlist_id)
            && self.browser.playlists().entries().query.is_none()
            && self.browser.playlists().entries().playlist_id == Some(drag.playlist_id)
            && self.browser.playlists().entry_generation() == drag.entry_generation
            && self.playlist_occurrence_stamp(drag.playlist_id) == drag.stamp
            && self.playlist_revision(drag.playlist_id) == drag.revision
            && drag.accepts(target)
            && target.is_none_or(|id| {
                self.browser
                    .playlists()
                    .entries()
                    .rows
                    .iter()
                    .any(|row| row.id == id)
            })
    }

    pub(in crate::gui) fn move_playlist_entries(
        &mut self,
        drag: &PlaylistDrag,
        target_id: Option<i64>,
        after: bool,
        cx: &mut Context<Self>,
    ) {
        self.refresh(cx);
        if !self.can_drop_playlist_entries(drag, target_id) {
            if self.browser.playlists().selected() != Some(drag.playlist_id)
                || self.browser.playlists().entry_generation() != drag.entry_generation
                || self.playlist_occurrence_stamp(drag.playlist_id) != drag.stamp
                || self.playlist_revision(drag.playlist_id) != drag.revision
            {
                self.report_error(self.i18n.text("li-source-changed").to_owned(), cx);
            }
            return;
        }
        if let Some(command) = drag.command(target_id, after) {
            self.send(command, cx);
        }
    }
}
