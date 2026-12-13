use super::*;
use anyhow::ensure;
use command::CommandExecution;

mod activation;
mod audition;
mod bypass;
mod settings;

pub(super) use activation::{CheckedNeuralActivation, NeuralActivations};
pub(super) use bypass::PendingProcessingResume;

impl Core {
    pub(in crate::core) fn processing_graph_run(
        &mut self,
        track_id: i64,
        target: GraphPort,
        mode: GraphExecutionMode,
    ) -> Result<u64> {
        let track = self.track(track_id)?;
        let request = rivu_processing::GraphRequest {
            target: Some(target),
            mode,
            source_run: None,
            cached_output: None,
            audio_export: None,
        };
        let id =
            self.processing
                .start_graph(track, self.preferences.settings().clone(), request)?;
        if mode != GraphExecutionMode::Offline && !self.preferences.settings().processing_bypassed {
            self.pending_processing_audition = Some((id, self.transport.generation));
        }
        Ok(id)
    }

    pub(in crate::core) fn audio_export(&mut self, request: AudioExportRequest) -> Result<u64> {
        request.encoding.validate()?;
        ensure!(
            request.encoding.format.matches_path(&request.path),
            "Export filename must end in .{}",
            request.encoding.format.extension()
        );
        if let Some(eq) = &request.monitor_eq {
            eq.validate()?;
        }
        let mut config = self.preferences.checkpoint();
        let (track, target, source_run, cached_output) = match request.source {
            AudioExportSource::Original { track_id } => {
                config.processing_graph = ProcessingGraph::default();
                (
                    self.track(track_id)?,
                    Some(GraphPort { node: 1, port: 0 }),
                    None,
                    None,
                )
            }
            AudioExportSource::Graph {
                track_id,
                target,
                revision,
            } => {
                ensure!(
                    config.processing_graph.revision == revision,
                    "Processing graph changed before export admission"
                );
                (self.track(track_id)?, Some(target), None, None)
            }
            AudioExportSource::Frozen { id, target } => {
                let result = self
                    .processing
                    .results()
                    .iter()
                    .find(|r| r.id == id)
                    .context("Graph run is no longer retained")?;
                config.processing_graph = self
                    .processing
                    .status(id)
                    .context("Graph run status is no longer retained")?
                    .settings
                    .graph
                    .clone()
                    .context("Not a graph run")?;
                let track = self.processing_source(&result.track, result.stamp)?;
                let cached = result.graph_outputs.get(&target).map(|output| {
                    rivu_processing::CachedGraphOutput {
                        pcm: output.pcm.clone(),
                        stamp: result.stamp,
                    }
                });
                (track, Some(target), Some(id), cached)
            }
            AudioExportSource::Result { id, output } => {
                use rivu_protocol::model::ProcessingExportOutput;
                let result = self
                    .processing
                    .results()
                    .iter()
                    .find(|r| r.id == id)
                    .context("Processing result is no longer retained; run processing again")?;
                let pcm = match output {
                    ProcessingExportOutput::Processed => &result.outputs.denoised,
                    ProcessingExportOutput::Vocals => &result.outputs.vocals,
                    ProcessingExportOutput::Accompaniment => &result.outputs.accompaniment,
                }
                .clone()
                .context("Requested processing output is unavailable")?;
                let track = self.processing_source(&result.track, result.stamp)?;
                config.processing_graph = ProcessingGraph::default();
                (
                    track,
                    None,
                    None,
                    Some(rivu_processing::CachedGraphOutput {
                        pcm,
                        stamp: result.stamp,
                    }),
                )
            }
        };
        let graph_request = rivu_processing::GraphRequest {
            target,
            mode: GraphExecutionMode::Offline,
            source_run,
            cached_output,
            audio_export: Some(request),
        };
        self.processing
            .start_graph(track, Arc::new(config), graph_request)
    }

    pub(in crate::core) fn cancel_processing(&mut self, id: u64) -> Result<()> {
        let active = self.processing.active_id() == Some(id);
        let selected = self
            .processing
            .audition_selected(id, self.transport.generation);
        ensure!(
            active || selected,
            "No matching active processing task or live audition"
        );
        if active {
            self.processing.cancel(id)?;
        }
        self.take_pending_processing_audition(id);
        if selected {
            if let Err(error) = self.restore_original_processing_source(id) {
                self.stop()?;
                return Err(error);
            }
            self.processing.stop_live_audition(id);
            if !active {
                self.task_completed(TaskTarget::Processing { id });
            }
        }
        Ok(())
    }
    pub(in crate::core) fn start_processing(
        &mut self,
        track_id: i64,
        operation: ProcessingOperation,
        profile: Option<NoiseSelection>,
    ) -> Result<u64> {
        let track = self.track(track_id)?;
        self.processing.start(
            track,
            self.preferences.settings().clone(),
            operation,
            profile,
        )
    }
    pub(in crate::core) fn processing_status(&self, id: u64) -> Option<ProcessingTaskStatus> {
        self.processing.status(id).cloned()
    }

    fn take_pending_processing_audition(&mut self, id: u64) -> Option<u64> {
        let (pending_id, generation) = self.pending_processing_audition?;
        if pending_id != id {
            return None;
        }
        self.pending_processing_audition = None;
        Some(generation)
    }

    fn complete_processing_task(&mut self, id: u64) {
        self.processing.retain_terminal(id);
        self.task_completed(TaskTarget::Processing { id });
    }

    pub(in crate::core) fn shutdown_processing(&mut self) {
        self.cancel_pending_processing_resume("Audition resume cancelled during shutdown");
        let active = self.processing.active_id();
        self.processing.shutdown();
        if let Some(id) = active {
            self.complete_processing_task(id);
        }
    }

    fn processing_source(
        &self,
        source: &Track,
        stamp: rivu_processing::SourceStamp,
    ) -> Result<Track> {
        ensure!(
            !self.database_unavailable,
            "Database outcome is uncertain; restart Rivu before publishing processing results"
        );
        let track = self.track(source.id)?;
        ensure!(
            track.path == source.path
                && track.cue == source.cue
                && track.decoder_hint == source.decoder_hint
                && track.fingerprint == source.fingerprint,
            "Processing result is stale: source identity changed before publication"
        );
        ensure!(
            rivu_processing::SourceStamp::read(&track.path)? == stamp,
            "Processing result is stale: source file changed before publication"
        );
        Ok(track)
    }

    fn publish_processing_result(
        &self,
        result: &mut rivu_processing::ProcessingResult,
        cancelled: bool,
    ) -> Result<()> {
        ensure!(!cancelled, "Processing cancelled");
        self.processing_source(&result.track, result.stamp)?;
        if let Some((_, destination)) = &result.pending_export {
            ensure!(
                rivu_processing::export_destination(destination)? == *destination,
                "Export destination parent changed after admission"
            );
        }
        if let Some((temporary, destination)) = result.pending_export.take() {
            if let Err(error) = temporary.persist_noclobber(&destination) {
                result.pending_export = Some((error.file, destination));
                return Err(error.error.into());
            }
            result.status.graph_exported_path = Some(destination);
        }
        Ok(())
    }

    pub(in crate::core) fn processing_event(&mut self, event: rivu_processing::Event) {
        use rivu_processing::Event;
        match event {
            Event::GraphPrepared {
                id,
                mode,
                boundary,
                plan,
            } => self.processing.graph_prepared(id, mode, boundary, plan),
            Event::Model { id, provenance } => self.processing.model_provenance(id, provenance),
            Event::GraphNode { id, status } => self.processing.node_status(id, status),
            Event::Progress {
                id,
                completed,
                total,
                phase,
            } => self.processing.progress(id, completed, total, phase),
            Event::ResumePrepared {
                id,
                generation,
                result,
            } => return self.processing_resume_prepared(id, generation, result),
            Event::Finished { id, result } => {
                let Some(cancelled) = self.processing.finish_task(id) else {
                    if let Ok(result) = result {
                        self.processing.retire(result);
                    }
                    return;
                };
                let abort_phase = if cancelled {
                    ProcessingPhase::Cancelled
                } else {
                    ProcessingPhase::Failed
                };
                let published = match result {
                    Ok(mut result) => {
                        match self.publish_processing_result(&mut result, cancelled) {
                            Ok(()) => {
                                self.processing.accept_result(result);
                                true
                            }
                            Err(error) => {
                                self.processing
                                    .reject_publication(result, abort_phase, error);
                                false
                            }
                        }
                    }
                    Err(error) => {
                        self.processing
                            .outcome(id, abort_phase, Some(format!("{error:#}")));
                        false
                    }
                };
                let audition_generation = self.take_pending_processing_audition(id);
                if published
                    && !self.preferences.settings().processing_bypassed
                    && audition_generation == Some(self.transport.generation)
                {
                    let outcome = if let Some(runner) = self.processing.take_graph_runner(id) {
                        self.processing_graph_audition_prepared(id, runner)
                    } else {
                        let target = self
                            .processing
                            .status(id)
                            .and_then(|status| status.settings.graph_target);
                        target.map_or(Ok(()), |target| {
                            self.processing_graph_audition(id, target).map(|_| ())
                        })
                    };
                    if let Err(error) = outcome {
                        let error = format!("{error:#}");
                        self.state.system.last_error = Some(error.clone());
                        self.processing
                            .outcome(id, ProcessingPhase::Failed, Some(error));
                    }
                }
                self.complete_processing_task(id);
            }
            Event::MixFinished {
                id,
                generation,
                result,
            } => {
                let Some(cancelled) = self.processing.finish_task(id) else {
                    if let Ok(pcm) = result {
                        self.processing.retire_pcm(pcm);
                    }
                    return;
                };
                let audition_generation = self.take_pending_processing_audition(id);
                let requested = !self.preferences.settings().processing_bypassed
                    && audition_generation == Some(generation);
                let outcome = match result {
                    Ok(pcm)
                        if !cancelled
                            && (!requested || generation == self.transport.generation) =>
                    {
                        let outcome = (|| -> Result<()> {
                            let source = self
                                .processing
                                .results()
                                .iter()
                                .find(|r| r.id == id)
                                .context("Processing result is no longer retained")?;
                            let track = self.processing_source(&source.track, source.stamp)?;
                            if requested {
                                self.establish_processing_source_context(&track)?;
                            }
                            Ok(())
                        })();
                        match outcome {
                            Ok(()) if requested => self
                                .select_cached_processing_audition(id, pcm, None)
                                .map_err(|(pcm, error)| {
                                    self.processing.retire_pcm(pcm);
                                    error
                                }),
                            outcome => {
                                self.processing.retire_pcm(pcm);
                                outcome
                            }
                        }
                    }
                    Ok(pcm) => {
                        self.processing.retire_pcm(pcm);
                        Err(anyhow::anyhow!(
                            "Mix audition cancelled or source playback changed"
                        ))
                    }
                    Err(error) => Err(error),
                };
                self.processing.outcome(
                    id,
                    if outcome.is_ok() {
                        ProcessingPhase::Complete
                    } else if cancelled {
                        ProcessingPhase::Cancelled
                    } else {
                        ProcessingPhase::Failed
                    },
                    outcome.as_ref().err().map(|error| format!("{error:#}")),
                );
                if let Err(error) = outcome
                    && !cancelled
                {
                    self.state.system.last_error = Some(format!("{error:#}"));
                }
                self.complete_processing_task(id);
            }
        }
        self.publish();
    }
}
