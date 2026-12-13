use rivu_protocol::model::{
    MediaTaskOwner, ProcessingAudition, ProcessingTaskStatus, ScanTaskStatus,
};

use super::{
    Arc, ConfigurationState, LibrarySnapshot, PlaybackState, Query, QueryRevisions, QueueState,
    RevisionInterest, StateRevisions, StateSections, SystemState, Track,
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
    pub(crate) revisions: StateRevisions,
}

pub(super) struct PublicationChanges {
    pub(super) sections: StateSections,
    mpris_service: bool,
    mpris: bool,
    #[cfg(feature = "gui")]
    tray: bool,
}

impl PublicationChanges {
    pub(super) fn includes(&self, interest: RevisionInterest) -> bool {
        match interest {
            RevisionInterest::Sections(sections) => {
                !self.sections.intersection(sections).is_empty()
            }
            RevisionInterest::MprisService => self.mpris_service,
            RevisionInterest::Mpris => self.mpris,
            #[cfg(feature = "gui")]
            RevisionInterest::Tray => self.tray,
        }
    }
}

impl CoreState {
    pub(super) fn show_scan(
        &mut self,
        owner: MediaTaskOwner,
        status: &ScanTaskStatus,
        running: bool,
    ) {
        self.system.scanning = running;
        self.system.scan_owner = Some(owner);
        self.system.scan_task_id = Some(status.id);
        self.system.scan_progress = Some(status.progress.clone());
        self.system.scan_message.clone_from(&status.message);
    }

    #[cfg(test)]
    pub(crate) fn scan_visible(&self, owner: MediaTaskOwner) -> bool {
        self.system.scan_owner == Some(owner)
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

    /// Compute subscription changes against the same snapshot as section revisions.
    pub(super) fn publish_to(&mut self, previous: &mut Self) -> PublicationChanges {
        let track_changed = self.current_track.as_ref().map(Arc::as_ptr)
            != previous.current_track.as_ref().map(Arc::as_ptr);
        let queue_changed = self.queue != previous.queue;
        let shutdown_changed = self.system.shutting_down != previous.system.shutting_down;
        let enabled = self.configuration.config.mpris_enabled;
        let enable_changed = enabled != previous.configuration.config.mpris_enabled;
        let transport_changed = track_changed
            || self.playback.status != previous.playback.status
            || self.playback.shuffle != previous.playback.shuffle
            || self.playback.repeat != previous.playback.repeat
            || shutdown_changed;
        let mpris = transport_changed
            || queue_changed
            || self.playback.volume != previous.playback.volume
            || self.playback.speed != previous.playback.speed
            || self.playback.duration != previous.playback.duration
            || self.playback.seek_revision != previous.playback.seek_revision;
        #[cfg(feature = "gui")]
        let tray = transport_changed
            || (queue_changed && {
                use rivu_presentation::navigation::Navigation;
                Navigation::availability(&self.queue, &self.playback)
                    != Navigation::availability(&previous.queue, &previous.playback)
            });

        let revisions = &mut self.revisions;
        let mut sections = StateSections::default();
        if self.playback != previous.playback
            || self.processing_audition != previous.processing_audition
            || self.processing_selection != previous.processing_selection
        {
            sections.playback = true;
            revisions.playback = revisions.playback.wrapping_add(1);
            previous.playback = self.playback.clone();
            previous.processing_audition = self.processing_audition;
            previous.processing_selection = self.processing_selection;
        }
        if track_changed || self.source_generation != previous.source_generation {
            sections.current_track = true;
            revisions.current_track = revisions.current_track.wrapping_add(1);
            previous.source_generation = self.source_generation;
            previous.current_track.clone_from(&self.current_track);
        }
        if queue_changed {
            sections.queue = true;
            revisions.queue = revisions.queue.wrapping_add(1);
            previous.queue = self.queue.clone();
        }
        if library_changed(&self.library, &previous.library) {
            sections.library = true;
            revisions.library = revisions.library.wrapping_add(1);
            previous.library = self.library.clone();
        }
        // The publication sequence advances even when no section changed.
        self.system.revision = self.system.revision.wrapping_add(1);
        if shutdown_changed || system_changed(&self.system, &previous.system) {
            sections.system = true;
            revisions.system = revisions.system.wrapping_add(1);
            previous.system = self.system.clone();
        } else {
            previous.system.revision = self.system.revision;
        }
        if !Arc::ptr_eq(&self.configuration.config, &previous.configuration.config)
            || self.configuration.config_path != previous.configuration.config_path
        {
            sections.configuration = true;
            revisions.configuration = revisions.configuration.wrapping_add(1);
            if enable_changed && enabled {
                self.mpris_enable_generation = self.mpris_enable_generation.wrapping_add(1);
                previous.mpris_enable_generation = self.mpris_enable_generation;
            }
            previous.configuration = self.configuration.clone();
        }
        if self.processing.as_ref().map(Arc::as_ptr)
            != previous.processing.as_ref().map(Arc::as_ptr)
            && self.processing != previous.processing
        {
            sections.processing = true;
            revisions.processing = revisions.processing.wrapping_add(1);
            previous.processing.clone_from(&self.processing);
        }
        previous.revisions = *revisions;
        PublicationChanges {
            sections,
            mpris_service: enable_changed || shutdown_changed,
            mpris,
            #[cfg(feature = "gui")]
            tray,
        }
    }
}

// History and playlist tokens are immutable snapshots. Never walk their contents here.
fn library_changed(current: &LibrarySnapshot, old: &LibrarySnapshot) -> bool {
    current.revision != old.revision
        || current.count_revision != old.count_revision
        || current.structure_revision != old.structure_revision
        || current.playlist_revision != old.playlist_revision
        || current.album_revision != old.album_revision
        || current.bitrate_revision != old.bitrate_revision
        || current.duplicate_groups_revision != old.duplicate_groups_revision
        || current.duplicate_members_revision != old.duplicate_members_revision
        || !Arc::ptr_eq(
            &current.playlist_entry_revisions,
            &old.playlist_entry_revisions,
        )
        || current.track_total != old.track_total
        || current.playlist_total != old.playlist_total
        || !Arc::ptr_eq(&current.history, &old.history)
}

fn system_changed(system: &SystemState, old: &SystemState) -> bool {
    system.scanning != old.scanning
        || system.scan_message != old.scan_message
        || system.scan_progress != old.scan_progress
        || system.scan_task_id != old.scan_task_id
        || system.scan_owner != old.scan_owner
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
}
