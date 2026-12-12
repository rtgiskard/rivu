use rivu_protocol::model::{MediaTaskOwner, ProcessingAudition, ProcessingTaskStatus};

use super::{
    Arc, ConfigurationState, LibrarySnapshot, PlaybackState, Query, QueryRevisions, QueueState,
    StateRevisions, StateSections, SystemState, Track,
};

#[derive(Clone, Debug, Default)]
pub(crate) struct CoreState {
    pub(crate) library: LibrarySnapshot,
    pub(crate) queue: QueueState,
    pub(crate) current_track: Option<Arc<Track>>,
    pub(crate) playback: PlaybackState,
    /// Audio source ownership, independent of metadata and transport state.
    pub(crate) source_generation: u64,
    pub(crate) processing_audition: Option<ProcessingAudition>,
    pub(crate) processing_selection: Option<ProcessingAudition>,
    pub(crate) processing: Option<Arc<ProcessingTaskStatus>>,
    pub(crate) system: SystemState,
    pub(crate) configuration: ConfigurationState,
    /// Runtime-only identity of the latest explicit MPRIS enable transition.
    pub(crate) mpris_enable_generation: u64,
    pub(crate) scan_owner: Option<MediaTaskOwner>,
    pub(crate) revisions: StateRevisions,
}

impl CoreState {
    #[cfg(test)]
    pub(crate) fn scan_visible(&self, owner: MediaTaskOwner) -> bool {
        self.scan_owner == Some(owner)
            && (self.system.scanning || self.system.scan_progress.is_some())
    }

    pub(crate) fn current_track(&self) -> Option<&Track> {
        self.current_track.as_deref()
    }
    pub(crate) fn query_revisions(&self) -> QueryRevisions {
        self.library.query_revisions(&self.queue, None)
    }

    #[cfg(test)]
    pub(crate) fn playlist_query_revisions(&self, playlist_id: i64) -> QueryRevisions {
        self.library.query_revisions(&self.queue, Some(playlist_id))
    }

    pub(crate) fn query_revisions_for(&self, query: &Query) -> QueryRevisions {
        self.library.query_revisions_for(query, &self.queue)
    }

    /// Queue state is constant-size; Arc identity avoids traversing history/config.
    /// Replacing an Arc conservatively invalidates its section even if values match.
    pub(super) fn changed_sections(&self, previous: &Self) -> StateSections {
        let current_track_changed = match (&self.current_track, &previous.current_track) {
            (Some(current), Some(previous)) => !Arc::ptr_eq(current, previous),
            (None, None) => false,
            _ => true,
        };
        let system = &self.system;
        let old = &previous.system;
        let processing_changed = match (&self.processing, &previous.processing) {
            (Some(current), Some(previous)) => {
                !Arc::ptr_eq(current, previous) && current != previous
            }
            (None, None) => false,
            _ => true,
        };
        StateSections {
            playback: self.playback != previous.playback
                || self.processing_audition != previous.processing_audition
                || self.processing_selection != previous.processing_selection,
            current_track: current_track_changed
                || self.source_generation != previous.source_generation,
            queue: self.queue != previous.queue,
            library: self.library.revision != previous.library.revision
                || self.library.count_revision != previous.library.count_revision
                || self.library.structure_revision != previous.library.structure_revision
                || self.library.playlist_revision != previous.library.playlist_revision
                || self.library.album_revision != previous.library.album_revision
                || self.library.bitrate_revision != previous.library.bitrate_revision
                || self.library.duplicate_groups_revision
                    != previous.library.duplicate_groups_revision
                || self.library.duplicate_members_revision
                    != previous.library.duplicate_members_revision
                || !Arc::ptr_eq(
                    &self.library.playlist_entry_revisions,
                    &previous.library.playlist_entry_revisions,
                )
                || self.library.track_total != previous.library.track_total
                || self.library.playlist_total != previous.library.playlist_total
                || !Arc::ptr_eq(&self.library.history, &previous.library.history),
            system: system.scanning != old.scanning
                || system.scan_message != old.scan_message
                || system.scan_progress != old.scan_progress
                || system.scan_task_id != old.scan_task_id
                || self.scan_owner != previous.scan_owner
                || system.relocation_task != old.relocation_task
                || system.source_tag_recovery.as_ref().map(Arc::as_ptr)
                    != old.source_tag_recovery.as_ref().map(Arc::as_ptr)
                || system.last_error != old.last_error
                || !Arc::ptr_eq(&system.devices, &old.devices)
                || system.devices_refreshing != old.devices_refreshing
                || system.device_refresh_error != old.device_refresh_error
                || system.selected_device != old.selected_device
                || system.mpris_status != old.mpris_status
                || system.ffmpeg_status != old.ffmpeg_status
                || system.export_formats != old.export_formats
                || system.database_optimization != old.database_optimization
                || system.shutting_down != old.shutting_down,
            configuration: !Arc::ptr_eq(&self.configuration.config, &previous.configuration.config)
                || self.configuration.config_path != previous.configuration.config_path,
            processing: processing_changed,
        }
    }
}
