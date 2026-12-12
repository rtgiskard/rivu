use rivu_format::config::ConfigSettings;
use rivu_protocol::model::{
    ClientSnapshot, LibrarySnapshot, MediaTaskOwner, PlaybackState, ProcessingAudition, QueueState,
    SourceTagRecovery, Track,
};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EqualizerFormat {
    pub(crate) track_id: i64,
    pub(crate) generation: u64,
    pub(crate) sample_rate: u32,
    pub(crate) channels: usize,
}

impl EqualizerFormat {
    pub(crate) fn known_sample_rate(self) -> Option<u32> {
        (self.sample_rate > 0).then_some(self.sample_rate)
    }
}

#[derive(Clone, Debug, Default)]
pub struct GuiSnapshot {
    pub library: LibrarySnapshot,
    pub queue: QueueState,
    pub current_track: Option<Arc<Track>>,
    pub playback: PlaybackState,
    pub(crate) source_generation: u64,
    pub system: GuiSystemSnapshot,
    pub revisions: rivu_protocol::response::StateRevisions,
}

#[derive(Clone, Debug, Default)]
pub struct GuiSystemSnapshot {
    pub scanning: bool,
    pub scan_message: String,
    pub scan_progress: Option<rivu_protocol::model::ScanProgress>,
    pub scan_task_id: Option<u64>,
    pub scan_owner: Option<MediaTaskOwner>,
    pub last_error: Option<String>,
    pub devices: Arc<Vec<String>>,
    pub devices_refreshing: bool,
    pub device_refresh_error: Option<String>,
    /// GUI publication/wakeup sequence, independent of query-domain freshness.
    pub revision: u64,
    pub config: Arc<ConfigSettings>,
    pub mpris_status: String,
    pub ffmpeg_status: String,
    pub export_formats: Option<Vec<rivu_protocol::model::AudioExportFormat>>,
    pub shutting_down: bool,
    pub relocation_task: Option<rivu_protocol::model::RelocationTaskStatus>,
    pub(crate) source_tag_recovery: Option<Arc<SourceTagRecovery>>,
    pub processing: Option<Arc<rivu_protocol::model::ProcessingTaskStatus>>,
    pub processing_audition: Option<ProcessingAudition>,
    pub processing_selection: Option<ProcessingAudition>,
}

impl GuiSystemSnapshot {
    pub(crate) fn scan_visible(&self, owner: MediaTaskOwner) -> bool {
        self.scan_owner == Some(owner) && (self.scanning || self.scan_progress.is_some())
    }
}

impl GuiSnapshot {
    pub(crate) fn from_client(
        state: &ClientSnapshot,
        revisions: rivu_protocol::response::StateRevisions,
        publication: u64,
    ) -> Self {
        Self {
            revisions,
            library: state.library.clone(),
            queue: state.queue.clone(),
            current_track: state.current_track.clone(),
            playback: state.playback.clone(),
            source_generation: state.source_generation,
            system: GuiSystemSnapshot {
                scanning: state.system.scanning,
                scan_message: state.system.scan_message.clone(),
                scan_progress: state.system.scan_progress.clone(),
                scan_task_id: state.system.scan_task_id,
                scan_owner: state.system.scan_owner,
                last_error: state.system.last_error.clone(),
                devices: Arc::clone(&state.system.devices),
                devices_refreshing: state.system.devices_refreshing,
                device_refresh_error: state.system.device_refresh_error.clone(),
                revision: publication,
                config: Arc::clone(&state.configuration.config),
                mpris_status: state.system.mpris_status.clone(),
                ffmpeg_status: state.system.ffmpeg_status.clone(),
                export_formats: state.system.export_formats.clone(),
                shutting_down: state.system.shutting_down,
                relocation_task: state.system.relocation_task.clone(),
                source_tag_recovery: state.system.source_tag_recovery.clone(),
                processing: state.processing.clone(),
                processing_audition: state.processing_audition,
                processing_selection: state.processing_selection,
            },
        }
    }
    pub fn current_track(&self) -> Option<&Track> {
        self.current_track.as_deref()
    }

    pub(crate) fn equalizer_format(&self) -> Option<EqualizerFormat> {
        let track = self.current_track()?;
        let (sample_rate, channels) = self
            .playback
            .source_pcm_format(self.source_generation, track);
        Some(EqualizerFormat {
            track_id: track.id,
            generation: self.source_generation,
            sample_rate,
            channels,
        })
    }
}

impl GuiSnapshot {
    pub(crate) fn query_revisions(
        &self,
        playlist_id: Option<i64>,
    ) -> rivu_protocol::response::QueryRevisions {
        self.library.query_revisions(&self.queue, playlist_id)
    }

    pub(crate) fn query_revisions_for(
        &self,
        query: &rivu_protocol::model::Query,
    ) -> rivu_protocol::response::QueryRevisions {
        self.library.query_revisions_for(query, &self.queue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;
    use rivu_protocol::model::{GraphExecutionMode, GraphPort};

    #[test]
    fn retained_selection_is_not_projected_as_actual_audio_during_bypass() {
        let selection = ProcessingAudition {
            id: 42,
            output: Some(GraphPort { node: 7, port: 1 }),
            mode: Some(GraphExecutionMode::Hybrid),
        };
        let mut state = ClientSnapshot {
            processing_selection: Some(selection),
            ..Default::default()
        };
        Arc::make_mut(&mut state.configuration.config).processing_bypassed = true;
        let snapshot = GuiSnapshot::from_client(&state, Default::default(), state.system.revision);
        assert_eq!(snapshot.system.processing_selection, Some(selection));
        assert_eq!(snapshot.system.processing_audition, None);
        assert!(snapshot.system.config.processing_bypassed);

        Arc::make_mut(&mut state.configuration.config).processing_bypassed = false;
        state.processing_audition = Some(selection);
        let snapshot = GuiSnapshot::from_client(&state, Default::default(), state.system.revision);
        assert_eq!(snapshot.system.processing_selection, Some(selection));
        assert_eq!(snapshot.system.processing_audition, Some(selection));
    }
}
