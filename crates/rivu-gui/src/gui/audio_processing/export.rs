//! Export drafts bind a source explicitly; playback changes never retarget a draft.
use super::*;
use rivu_dsp::equalizer::config::EqualizerConfig;
use rivu_format::config::processing_graph::{GraphNodeKind, GraphPort};
use rivu_protocol::model::{
    AudioExportEncoding, AudioExportFormat, AudioExportRequest, AudioExportSource,
    ProcessingExportOutput,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Source {
    #[default]
    Original,
    Graph(GraphPort),
    Frozen {
        id: u64,
        target: GraphPort,
    },
    Result {
        id: u64,
        output: ProcessingExportOutput,
    },
}

#[derive(Default)]
enum Feedback {
    #[default]
    Idle,
    Submitting,
    Task(u64),
    Error(String),
    Unknown,
    Extension,
}

#[derive(Default)]
pub(super) struct ExportState {
    initialized: bool,
    source: Source,
    track: Option<Track>,
    frozen_path: Option<PathBuf>,
    generation: u64,
    monitor_eq: Option<EqualizerConfig>,
    encoding: AudioExportEncoding,
    advanced: bool,
    feedback: Feedback,
    terminal: Option<Arc<rivu_protocol::model::ProcessingTaskStatus>>,
    cancel_error: Option<String>,
    chooser_error: Option<String>,
}

fn format_name(format: AudioExportFormat) -> &'static str {
    format.extension()
}

fn export_source(
    source: Source,
    track: Option<&Track>,
    revision: u64,
) -> Option<AudioExportSource> {
    Some(match source {
        Source::Original => AudioExportSource::Original {
            track_id: track?.id,
        },
        Source::Graph(target) => AudioExportSource::Graph {
            track_id: track?.id,
            target,
            revision,
        },
        Source::Frozen { id, target } => AudioExportSource::Frozen { id, target },
        Source::Result { id, output } => AudioExportSource::Result { id, output },
    })
}

pub(super) fn result_export_key(output: ProcessingExportOutput) -> &'static str {
    match output {
        ProcessingExportOutput::Processed => "processing-export-processed",
        ProcessingExportOutput::Vocals => "processing-export-vocals",
        ProcessingExportOutput::Accompaniment => "processing-export-accompaniment",
    }
}

impl AudioProcessing {
    pub(super) fn probe_export_formats(&mut self, cx: &mut Context<Self>) {
        if self.state.system.export_formats.is_none() {
            self.send(Command::ProbeAudioExportFormats, cx);
        }
    }

    fn export_format_available(&self, format: AudioExportFormat) -> bool {
        self.state
            .system
            .export_formats
            .as_ref()
            .is_some_and(|formats| formats.contains(&format))
    }

    pub(super) fn initialize_export(&mut self, cx: &mut Context<Self>) {
        if self.export.initialized {
            return;
        }
        self.export.initialized = true;
        self.export.track = self.input_track().cloned();
        for (key, label, value) in [
            (
                FieldKey::ExportPath,
                "processing-export-path",
                String::new(),
            ),
            (
                FieldKey::ExportRate,
                "processing-export-rate",
                String::new(),
            ),
            (
                FieldKey::ExportBitrate,
                "processing-export-bitrate",
                self.export.encoding.bitrate_kbps.to_string(),
            ),
            (
                FieldKey::ExportCompression,
                "processing-export-compression",
                self.export.encoding.compression.to_string(),
            ),
        ] {
            self.field(key, &self.tr(label), value, cx);
        }
    }

    fn show_export(&mut self, cx: &mut Context<Self>) {
        self.initialize_export(cx);
        self.probe_export_formats(cx);
        self.cancel_pointer(cx);
        self.close_workbench_controls();
        let _ = self.set_preset_popup(None, cx);
        self.export.generation = self.export.generation.wrapping_add(1);
        self.page = Page::Export;
        cx.notify();
    }

    fn export_monitor_snapshot(&self) -> EqualizerConfig {
        let mut snapshot = self.state.system.config.equalizer.clone();
        snapshot.enabled = true;
        snapshot
    }

    pub(super) fn open_frozen_export(
        &mut self,
        id: u64,
        target: GraphPort,
        cx: &mut Context<Self>,
    ) {
        self.initialize_export(cx);
        self.export.source = Source::Frozen { id, target };
        self.export.frozen_path = self
            .state
            .system
            .processing
            .as_ref()
            .filter(|task| task.id == id || task.graph_run_id == Some(id))
            .or_else(|| {
                self.results
                    .before_export
                    .as_ref()
                    .filter(|task| task.id == id)
            })
            .map(|task| task.source_path.clone());
        self.export.monitor_eq = None;
        self.show_export(cx);
    }

    pub(super) fn open_result_export(
        &mut self,
        id: u64,
        output: ProcessingExportOutput,
        cx: &mut Context<Self>,
    ) {
        self.initialize_export(cx);
        self.export.source = Source::Result { id, output };
        self.export.frozen_path = self
            .state
            .system
            .processing
            .as_ref()
            .filter(|task| task.id == id)
            .or_else(|| {
                self.results
                    .before_export
                    .as_ref()
                    .filter(|task| task.id == id)
            })
            .map(|task| task.source_path.clone());
        self.export.monitor_eq = None;
        self.show_export(cx);
    }

    pub(super) fn retire_export_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut blur = false;
        for (key, field) in &mut self.fields {
            let visible = match key {
                FieldKey::ExportPath => self.page == Page::Export,
                FieldKey::ExportRate => self.page == Page::Export && self.export.advanced,
                FieldKey::ExportBitrate => {
                    self.page == Page::Export
                        && matches!(
                            self.export.encoding.format,
                            AudioExportFormat::Opus | AudioExportFormat::Mp3
                        )
                }
                FieldKey::ExportCompression => {
                    self.page == Page::Export
                        && self.export.encoding.format == AudioExportFormat::Flac
                }
                _ => continue,
            };
            if !visible {
                blur |= field.input.read(cx).is_focused(window);
                field.retire(cx);
            }
        }
        if blur {
            window.blur(cx);
        }
    }

    fn choose_export_path(&mut self, panel: u64, cx: &mut Context<Self>) {
        if self.choosing_path.is_some() {
            return;
        }
        let field = &self.fields[&FieldKey::ExportPath];
        let original = field.input.read(cx).text().to_owned();
        let generation = field.generation;
        let source_generation = self.export.generation;
        let request = self.begin_path_request(panel, FieldKey::ExportPath);
        self.export.chooser_error = None;
        let suggested = PathBuf::from(&original)
            .file_name()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("audio"))
            .with_extension(self.export.encoding.format.extension());
        let i18n = Arc::clone(&self.context.i18n);
        cx.spawn(async move |this, cx| {
            let result = ashpd::desktop::file_chooser::SelectedFiles::save_file()
                .title(i18n.text("processing-result-choose-path"))
                .accept_label(i18n.text("processing-result-choose-path"))
                .current_name(suggested.to_string_lossy().as_ref())
                .modal(true)
                .send()
                .await
                .and_then(|request| request.response());
            let _ = this.update(cx, |this, cx| {
                if !retire_path_request(&mut this.choosing_path, request) {
                    return;
                }
                cx.notify();
                if this.page != Page::Export
                    || this.panel != Some(panel)
                    || this.export.generation != source_generation
                    || !this.fields.get(&FieldKey::ExportPath).is_some_and(|field| {
                        submitted_text_current(
                            field.generation,
                            generation,
                            field.input.read(cx).text(),
                            &original,
                        )
                    })
                {
                    return;
                }
                match crate::gui::chooser_result(result) {
                    Ok(Some(files)) => {
                        if let Some(path) = crate::gui::chooser_path(&files) {
                            match path.into_os_string().into_string() {
                                Ok(path) => this.stage_graph_text(FieldKey::ExportPath, path, cx),
                                Err(_) => {
                                    this.export.chooser_error = Some(
                                        this.tr("processing-result-path-encoding").to_string(),
                                    );
                                }
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error) => this.export.chooser_error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn export_request(&self, cx: &App) -> Result<AudioExportRequest, String> {
        let source = export_source(
            self.export.source,
            self.export.track.as_ref(),
            self.state.system.config.processing_graph.revision,
        )
        .ok_or_else(|| self.tr("processing-source-required").to_string())?;
        let path = self.text(FieldKey::ExportPath, cx);
        if path.is_empty() {
            return Err(self.tr("processing-graph-export-required").to_string());
        }
        let invalid = || self.tr("processing-export-invalid-options").to_string();
        let mut encoding = self.export.encoding.clone();
        let rate = self.text(FieldKey::ExportRate, cx);
        encoding.sample_rate = if rate.is_empty() {
            None
        } else {
            Some(rate.parse().map_err(|_| invalid())?)
        };
        if matches!(
            encoding.format,
            AudioExportFormat::Opus | AudioExportFormat::Mp3
        ) {
            encoding.bitrate_kbps = self
                .text(FieldKey::ExportBitrate, cx)
                .parse()
                .map_err(|_| invalid())?;
        }
        if encoding.format == AudioExportFormat::Flac {
            encoding.compression = self
                .text(FieldKey::ExportCompression, cx)
                .parse()
                .map_err(|_| invalid())?;
        }
        encoding.validate().map_err(|error| error.to_string())?;
        Ok(AudioExportRequest {
            source,
            path: path.into(),
            encoding,
            monitor_eq: self.export.monitor_eq.clone(),
        })
    }

    fn start_export(&mut self, cx: &mut Context<Self>) {
        if self.export_busy() || !self.export_format_available(self.export.encoding.format) {
            return;
        }
        if self.fields.iter().any(|(key, field)| {
            matches!(
                key,
                FieldKey::ExportPath
                    | FieldKey::ExportRate
                    | FieldKey::ExportBitrate
                    | FieldKey::ExportCompression
            ) && field.input.read(cx).is_composing()
        }) {
            return;
        }
        self.export.terminal = None;
        self.export.cancel_error = None;
        self.export.chooser_error = None;
        self.export.feedback = match self.export_request(cx) {
            Ok(mut request) => {
                if request.path.file_name().is_some() && request.path.extension().is_none() {
                    request
                        .path
                        .set_extension(request.encoding.format.extension());
                    self.stage_graph_text(
                        FieldKey::ExportPath,
                        request.path.to_string_lossy().into_owned(),
                        cx,
                    );
                }
                if request.encoding.format.matches_path(&request.path) {
                    self.send(Command::AudioExport { request }, cx);
                    Feedback::Submitting
                } else {
                    Feedback::Extension
                }
            }
            Err(error) => Feedback::Error(error),
        };
        cx.notify();
    }

    pub(super) fn finish_export_submission(&mut self, ack: &crate::frontend::CommandDelivery) {
        use rivu_protocol::{response::AckStatus, wire::CommandOutput};
        self.export.feedback = match ack.reply().and_then(|reply| reply.receipt()?.output()) {
            Some(CommandOutput::Processing(id)) => Feedback::Task(*id),
            _ if ack.status() == AckStatus::Unknown => Feedback::Unknown,
            _ => Feedback::Error(ack.error().unwrap_or("Export submission failed").into()),
        };
    }

    pub(super) fn tracks_export(&self, id: u64) -> bool {
        matches!(self.export.feedback, Feedback::Task(task) if task == id)
    }

    pub(super) fn remember_export_terminal(
        &mut self,
        task: Option<Arc<rivu_protocol::model::ProcessingTaskStatus>>,
    ) {
        if let Some(task) = task.filter(|task| self.tracks_export(task.id)) {
            self.export.terminal = Some(task);
        }
    }

    pub(super) fn finish_export_cancel(&mut self, id: u64, ack: &crate::frontend::CommandDelivery) {
        if self.tracks_export(id) {
            self.export.cancel_error = ack.error().map(str::to_owned);
        }
    }

    fn export_busy(&self) -> bool {
        self.pending > 0
            || self
                .state
                .system
                .processing
                .as_ref()
                .is_some_and(|task| !task.phase.is_terminal())
    }

    pub(super) fn export_controls(&mut self, panel: u64, cx: &mut Context<Self>) -> Div {
        let theme = rivu_ui::theme::palette(cx);
        let unavailable = !self.export_format_available(self.export.encoding.format);
        let missing_source = export_source(
            self.export.source,
            self.export.track.as_ref(),
            self.state.system.config.processing_graph.revision,
        )
        .is_none();
        row()
            .items_center()
            .gap_3()
            .child(disabled_control(
                theme,
                crate::gui::appearance::material::button(
                    ("audio-export-start", panel),
                    self.tr("processing-export-start"),
                    cx,
                    |this, _, cx| this.start_export(cx),
                )
                .debug_selector(move || format!("audio-export-start-{panel}")),
                self.export_busy() || unavailable || missing_source,
            ))
            .child(self.export_feedback(panel, cx))
    }

    fn export_feedback(&self, panel: u64, cx: &mut Context<Self>) -> Div {
        let theme = rivu_ui::theme::palette(cx);
        let mut feedback = column().min_w_0().flex_1().gap_1();
        if let Some(error) = &self.export.chooser_error {
            feedback = feedback.child(caption(theme, error.clone()).text_color(rgb(theme.error)));
        }
        let (message, error) = match &self.export.feedback {
            Feedback::Idle => return feedback,
            Feedback::Submitting => (self.tr("processing-export-submitting"), false),
            Feedback::Unknown => (self.tr("processing-export-unknown"), true),
            Feedback::Error(error) => (error.clone().into(), true),
            Feedback::Extension => {
                let format = self.export.encoding.format;
                let path = PathBuf::from(self.text(FieldKey::ExportPath, cx));
                if path.file_name().is_none() || format.matches_path(&path) {
                    return feedback;
                }
                let extension = format.extension();
                return feedback
                    .child(
                        caption(
                            theme,
                            format!("{} .{extension}", self.tr("processing-export-extension")),
                        )
                        .text_color(rgb(theme.error)),
                    )
                    .child(
                        crate::gui::appearance::material::button(
                            ("audio-export-fix-extension", panel),
                            format!(
                                "{} .{extension}",
                                self.tr("processing-export-fix-extension")
                            ),
                            cx,
                            |this, _, cx| {
                                let mut path = PathBuf::from(this.text(FieldKey::ExportPath, cx));
                                if path.set_extension(this.export.encoding.format.extension()) {
                                    this.stage_graph_text(
                                        FieldKey::ExportPath,
                                        path.to_string_lossy().into_owned(),
                                        cx,
                                    );
                                    this.export.feedback = Feedback::Idle;
                                    cx.notify();
                                }
                            },
                        )
                        .debug_selector(move || format!("audio-export-fix-extension-{panel}"))
                        .self_start(),
                    );
            }
            Feedback::Task(id) => {
                let id = *id;
                let Some(task) = self
                    .state
                    .system
                    .processing
                    .as_ref()
                    .filter(|task| task.id == id)
                    .or(self.export.terminal.as_ref())
                else {
                    return feedback.child(caption(
                        theme,
                        self.tr("processing-export-status-unavailable"),
                    ));
                };
                if let Some(path) = &task.graph_exported_path {
                    (
                        format!(
                            "{}: {}",
                            self.tr("processing-graph-exported"),
                            path.display()
                        )
                        .into(),
                        false,
                    )
                } else if let Some(error) = &task.error {
                    (error.clone().into(), true)
                } else {
                    let phase = self.tr(rivu_presentation::processing::phase_key(task.phase));
                    if !task.phase.is_terminal() {
                        if let Some(total) = task.total.filter(|total| *total > 0) {
                            feedback = feedback.child(
                                rivu_ui::ProgressBar::new(
                                    ("audio-export-progress", panel),
                                    (task.completed as f64 / total as f64) as f32,
                                    phase.clone(),
                                )
                                .render(cx),
                            );
                        }
                        feedback = feedback.child(disabled_control(
                            theme,
                            crate::gui::appearance::material::button(
                                ("audio-export-cancel", panel),
                                self.tr("processing-cancel"),
                                cx,
                                move |this, _, cx| this.send(Command::CancelProcessing { id }, cx),
                            ),
                            self.pending > 0,
                        ));
                        if let Some(error) = &self.export.cancel_error {
                            feedback = feedback
                                .child(caption(theme, error.clone()).text_color(rgb(theme.error)));
                        }
                    }
                    (phase, false)
                }
            }
        };
        feedback.child(caption(theme, message).text_color(rgb(if error {
            theme.error
        } else {
            theme.text
        })))
    }

    pub(super) fn export_receipt_settings(&self, request: &AudioExportRequest, cx: &App) -> Div {
        let theme = rivu_ui::theme::palette(cx);
        let source = match &request.source {
            AudioExportSource::Original { track_id } => {
                format!("{} · #{track_id}", self.tr("processing-export-original"))
            }
            AudioExportSource::Graph {
                track_id,
                target,
                revision,
            } => format!(
                "{} · #{track_id} · #{}:{} · {} {revision}",
                self.tr("processing-export-graph"),
                target.node,
                target.port,
                self.tr("processing-export-revision")
            ),
            AudioExportSource::Frozen { id, target } => format!(
                "{} #{id} · #{}:{}",
                self.tr("processing-export-frozen"),
                target.node,
                target.port
            ),
            AudioExportSource::Result { id, output } => format!(
                "{} #{id} · {}",
                self.tr("processing-task"),
                self.tr(result_export_key(*output)),
            ),
        };
        let encoding = &request.encoding;
        let quality = match encoding.format {
            AudioExportFormat::Wav if encoding.pcm_bits == 32 => {
                self.tr("processing-export-float32").to_string()
            }
            AudioExportFormat::Wav => format!("{}-bit", encoding.pcm_bits),
            AudioExportFormat::Flac => format!(
                "{}-bit · {}: {}",
                encoding.pcm_bits,
                self.tr("processing-export-compression"),
                encoding.compression
            ),
            AudioExportFormat::Opus | AudioExportFormat::Mp3 => {
                format!("{} kb/s", encoding.bitrate_kbps)
            }
        };
        let rate = encoding
            .sample_rate
            .map(|rate| format!("{rate} Hz"))
            .unwrap_or_else(|| self.tr("processing-export-keep-source").to_string());
        let channels = encoding
            .channels
            .map(|channels| channels.to_string())
            .unwrap_or_else(|| self.tr("processing-export-keep-source").to_string());
        column()
            .gap_1()
            .child(caption(theme, source))
            .child(caption(
                theme,
                format!("{} · {quality}", format_name(encoding.format)),
            ))
            .child(caption(
                theme,
                format!(
                    "{}: {rate} · {}: {channels}",
                    self.tr("processing-export-rate"),
                    self.tr("processing-export-channels")
                ),
            ))
            .child(caption(
                theme,
                format!(
                    "{}: {}",
                    self.tr("processing-export-monitor"),
                    self.tr(
                        if request.monitor_eq.as_ref().is_some_and(|eq| eq.enabled) {
                            "processing-enabled"
                        } else {
                            "processing-off"
                        }
                    )
                ),
            ))
    }

    pub(super) fn export_view(&mut self, panel: u64, cx: &mut Context<Self>) -> Div {
        self.initialize_export(cx);
        let theme = rivu_ui::theme::palette(cx);
        let mut sources = row().flex_wrap().gap_1();
        let graph = &self.state.system.config.processing_graph;
        let selected_port = self.graph_editor.selected_output().filter(|port| {
            graph
                .node(port.node)
                .is_ok_and(|node| usize::from(port.port) < node.kind.outputs())
        });
        let initial_target = graph
            .nodes
            .iter()
            .find(|node| matches!(node.kind, GraphNodeKind::Output))
            .map(|node| GraphPort {
                node: node.id,
                port: 0,
            })
            .or(selected_port);
        for (graph, label) in [
            (false, "processing-export-original"),
            (true, "processing-export-graph"),
        ] {
            let selected = if graph {
                matches!(self.export.source, Source::Graph(_))
            } else {
                self.export.source == Source::Original
            };
            let source = if graph {
                initial_target.map(Source::Graph)
            } else {
                Some(Source::Original)
            };
            sources = sources.child(disabled_control(
                theme,
                crate::gui::appearance::material::button(
                    SharedString::from(format!("audio-export-source-{panel}-{graph}")),
                    self.tr(label),
                    cx,
                    move |this, _, cx| {
                        let Some(source) = source.filter(|_| !selected) else {
                            return;
                        };
                        this.export.source = source;
                        this.export.generation = this.export.generation.wrapping_add(1);
                        cx.notify();
                    },
                )
                .debug_selector(move || format!("audio-export-source-{panel}-{graph}"))
                .map(|view| {
                    rivu_ui::active_control(
                        theme,
                        view,
                        selected,
                        crate::gui::appearance::material::surface(cx),
                    )
                }),
                source.is_none() && !selected,
            ));
        }
        let mut source = column().min_w_0().gap_2().child(sources);
        match self.export.source {
            Source::Frozen { id, target } => {
                source = source.child(
                    caption(
                        theme,
                        format!(
                            "{} #{id} · #{}:{}",
                            self.tr("processing-export-frozen"),
                            target.node,
                            target.port
                        ),
                    )
                    .text_color(rgb(theme.text)),
                );
                if let Some(path) = &self.export.frozen_path {
                    source = source
                        .child(caption(theme, path.display().to_string()).overflow_x_hidden());
                }
                source = source.child(caption(theme, self.tr("processing-export-frozen-help")));
            }
            Source::Result { id, output } => {
                source = source.child(caption(
                    theme,
                    format!(
                        "{} #{id} · {}",
                        self.tr("processing-task"),
                        self.tr(result_export_key(output)),
                    ),
                ));
                if let Some(path) = &self.export.frozen_path {
                    source = source
                        .child(caption(theme, path.display().to_string()).overflow_x_hidden());
                }
            }
            Source::Original | Source::Graph(_) => {
                if let Some(track) = &self.export.track {
                    source = source
                        .child(
                            caption(
                                theme,
                                format!(
                                    "{}: {} · #{}",
                                    self.tr("processing-export-pinned"),
                                    track.title,
                                    track.id
                                ),
                            )
                            .text_color(rgb(theme.text)),
                        )
                        .child(
                            caption(theme, track.path.display().to_string()).overflow_x_hidden(),
                        );
                } else {
                    source = source.child(caption(theme, self.tr("processing-source-required")));
                }
                if self.input_track().map(|track| track.id)
                    != self.export.track.as_ref().map(|track| track.id)
                {
                    source = source.child(disabled_control(
                        theme,
                        crate::gui::appearance::material::button(
                            ("audio-export-pin", panel),
                            self.tr("processing-export-pin-current"),
                            cx,
                            |this, _, cx| {
                                this.export.track = this.input_track().cloned();
                                this.export.generation = this.export.generation.wrapping_add(1);
                                cx.notify();
                            },
                        )
                        .debug_selector(move || format!("audio-export-pin-{panel}"))
                        .self_start(),
                        self.input_track().is_none(),
                    ));
                }
                if let Source::Graph(target) = self.export.source {
                    source = source.child(caption(
                        theme,
                        format!(
                            "{} #{}:{} · {} {}",
                            self.tr("processing-result-target"),
                            target.node,
                            target.port,
                            self.tr("processing-export-revision"),
                            graph.revision
                        ),
                    ));
                    source = source.child(disabled_control(
                        theme,
                        crate::gui::appearance::material::button(
                            ("audio-export-use-port", panel),
                            self.tr("processing-export-use-port"),
                            cx,
                            move |this, _, cx| {
                                if let Some(target) = selected_port {
                                    this.export.source = Source::Graph(target);
                                    this.export.generation = this.export.generation.wrapping_add(1);
                                    cx.notify();
                                }
                            },
                        )
                        .self_start(),
                        selected_port.is_none(),
                    ));
                    source = source.child(caption(
                        theme,
                        self.tr("processing-workspace-run-committed"),
                    ));
                }
            }
        }
        let has_eq = self.export.monitor_eq.is_some();
        let mut eq_actions = row().items_center().gap_1().child(
            crate::gui::appearance::material::button(
                ("audio-export-eq", panel),
                self.tr(if has_eq {
                    "processing-export-eq-on"
                } else {
                    "processing-export-eq-off"
                }),
                cx,
                |this, _, cx| {
                    this.export.monitor_eq = if this.export.monitor_eq.is_some() {
                        None
                    } else {
                        Some(this.export_monitor_snapshot())
                    };
                    cx.notify();
                },
            )
            .debug_selector(move || format!("audio-export-eq-{panel}"))
            .map(|view| {
                rivu_ui::active_control(
                    theme,
                    view,
                    has_eq,
                    crate::gui::appearance::material::surface(cx),
                )
            }),
        );
        if has_eq {
            eq_actions = eq_actions.child(
                IconButton::new(
                    ("audio-export-refresh-eq", panel),
                    "󰑐",
                    self.tr("processing-export-refresh-eq"),
                )
                .surface(crate::gui::appearance::material::surface(cx))
                .build(
                    IconButtonStyle::Quiet,
                    IconButtonDensity::Compact,
                    cx,
                    |this, _, cx| {
                        this.export.monitor_eq = Some(this.export_monitor_snapshot());
                        cx.notify();
                    },
                )
                .debug_selector(move || format!("audio-export-refresh-eq-{panel}"))
                .flex_shrink_0(),
            );
        }
        let eq = column()
            .gap_1()
            .child(eq_actions)
            .child(caption(theme, self.tr("processing-export-eq-help")));
        let mut formats = row().flex_wrap().gap_1();
        for format in [
            AudioExportFormat::Wav,
            AudioExportFormat::Flac,
            AudioExportFormat::Opus,
            AudioExportFormat::Mp3,
        ] {
            let available = self.export_format_available(format);
            let name = format_name(format);
            formats = formats.child(disabled_control(
                theme,
                crate::gui::appearance::material::button(
                    SharedString::from(format!("audio-export-format-{panel}-{name}")),
                    name,
                    cx,
                    move |this, _, cx| {
                        this.export.encoding.format = format;
                        if format == AudioExportFormat::Flac && this.export.encoding.pcm_bits == 32
                        {
                            this.export.encoding.pcm_bits = 24;
                        }
                        cx.notify();
                    },
                )
                .debug_selector(move || format!("audio-export-format-{panel}-{name}"))
                .map(|view| {
                    rivu_ui::active_control(
                        theme,
                        view,
                        self.export.encoding.format == format,
                        crate::gui::appearance::material::surface(cx),
                    )
                }),
                !available,
            ));
        }
        let mut encoding = column().gap_2().child(formats);
        if self.state.system.export_formats.is_none() {
            encoding = encoding.child(caption(theme, self.tr("processing-export-codec-checking")));
        } else if self
            .state
            .system
            .export_formats
            .as_ref()
            .is_some_and(|formats| formats.len() < 4)
        {
            encoding = encoding.child(caption(
                theme,
                self.tr("processing-export-codec-unavailable"),
            ));
        }
        match self.export.encoding.format {
            AudioExportFormat::Wav | AudioExportFormat::Flac => {
                let mut bits = row().flex_wrap().gap_1();
                for value in [16, 24, 32] {
                    if value == 32 && self.export.encoding.format == AudioExportFormat::Flac {
                        continue;
                    }
                    bits = bits.child(
                        crate::gui::appearance::material::button(
                            SharedString::from(format!("audio-export-bits-{panel}-{value}")),
                            if value == 32 {
                                self.tr("processing-export-float32")
                            } else {
                                format!("{value}-bit").into()
                            },
                            cx,
                            move |this, _, cx| {
                                this.export.encoding.pcm_bits = value;
                                cx.notify();
                            },
                        )
                        .debug_selector(move || format!("audio-export-bits-{panel}-{value}"))
                        .map(|view| {
                            rivu_ui::active_control(
                                theme,
                                view,
                                self.export.encoding.pcm_bits == value,
                                crate::gui::appearance::material::surface(cx),
                            )
                        }),
                    );
                }
                encoding = encoding.child(self.parameter_row(
                    theme,
                    "export-depth-label",
                    self.tr("processing-export-depth"),
                    bits,
                ));
                if self.export.encoding.format == AudioExportFormat::Flac {
                    encoding = encoding.child(
                        self.field_view(
                            panel,
                            FieldKey::ExportCompression,
                            "processing-export-compression",
                            cx,
                        )
                        .id(("audio-export-compression", panel))
                        .debug_selector(move || format!("audio-export-compression-{panel}")),
                    );
                }
            }
            AudioExportFormat::Opus | AudioExportFormat::Mp3 => {
                encoding = encoding.child(
                    self.field_view(
                        panel,
                        FieldKey::ExportBitrate,
                        "processing-export-bitrate",
                        cx,
                    )
                    .id(("audio-export-bitrate", panel))
                    .debug_selector(move || format!("audio-export-bitrate-{panel}")),
                );
                encoding = encoding.child(caption(
                    theme,
                    self.tr(if self.export.encoding.format == AudioExportFormat::Opus {
                        "processing-export-opus-rate"
                    } else {
                        "processing-export-mp3-rate"
                    }),
                ));
            }
        }
        let path_label = self.tr("processing-export-path");
        let path_input = self.field_input(panel, FieldKey::ExportPath, &path_label, cx);
        let choose_path = IconButton::new(
            ("audio-export-choose", panel),
            "",
            self.tr("processing-result-choose-path"),
        )
        .surface(crate::gui::appearance::material::surface(cx))
        .build(
            IconButtonStyle::Quiet,
            IconButtonDensity::Compact,
            cx,
            move |this, _, cx| this.choose_export_path(panel, cx),
        )
        .debug_selector(move || format!("audio-export-choose-{panel}"))
        .flex_shrink_0();
        let destination = row()
            .min_w_0()
            .items_center()
            .gap_1()
            .id(("audio-export-path", panel))
            .debug_selector(move || format!("audio-export-path-{panel}"))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .id(("audio-export-path-input", panel))
                    .tooltip(rivu_ui::text_tooltip(
                        self.tr("processing-export-destination-help"),
                    ))
                    .child(path_input),
            )
            .child(choose_path);
        let mut advanced = column().gap_2().child(
            activate_control(
                dropdown_trigger(
                    theme,
                    ("audio-export-advanced", panel),
                    self.tr("processing-export-advanced"),
                    self.export.advanced,
                    crate::gui::appearance::material::surface(cx),
                    cx,
                ),
                cx,
                |this, _, cx| {
                    this.export.advanced = !this.export.advanced;
                    cx.notify();
                },
            )
            .debug_selector(move || format!("audio-export-advanced-{panel}")),
        );
        if self.export.advanced {
            let mut channels = row().flex_wrap().gap_1();
            for (value, label) in [
                (None, "processing-export-keep-source"),
                (Some(1), "processing-export-mono"),
                (Some(2), "processing-export-stereo"),
            ] {
                channels = channels.child(
                    crate::gui::appearance::material::button(
                        SharedString::from(format!("audio-export-channels-{panel}-{value:?}")),
                        self.tr(label),
                        cx,
                        move |this, _, cx| {
                            this.export.encoding.channels = value;
                            cx.notify();
                        },
                    )
                    .debug_selector(move || format!("audio-export-channels-{panel}-{value:?}"))
                    .map(|view| {
                        rivu_ui::active_control(
                            theme,
                            view,
                            self.export.encoding.channels == value,
                            crate::gui::appearance::material::surface(cx),
                        )
                    }),
                );
            }
            advanced = advanced
                .child(
                    self.field_view(panel, FieldKey::ExportRate, "processing-export-rate", cx)
                        .id(("audio-export-rate", panel))
                        .debug_selector(move || format!("audio-export-rate-{panel}")),
                )
                .child(self.parameter_row(
                    theme,
                    "export-channels-label",
                    self.tr("processing-export-channels"),
                    channels,
                ));
        }
        let heading = |key| {
            div()
                .text_sm()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(rgb(theme.text))
                .child(self.tr(key))
        };
        column()
            .min_w_0()
            .gap_3()
            .child(rivu_ui::section_group(
                theme,
                heading("processing-export-source"),
                source,
            ))
            .child(rivu_ui::section_group(
                theme,
                heading("processing-export-monitor"),
                eq,
            ))
            .child(rivu_ui::section_group(
                theme,
                heading("processing-export-encoding"),
                encoding,
            ))
            .child(rivu_ui::section_group(
                theme,
                heading("processing-export-destination"),
                destination,
            ))
            .child(advanced)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{click, draw};
    use super::*;
    use core::prelude::v1::test;

    #[gpui::test]
    fn export_pins_track_and_explicit_eq_without_following_playback(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(Input::init);
        let (_directory, _runtime, owner) = test_support::owner(cx, test_support::config());
        owner.update(cx, |this, cx| {
            this.command_active = true;
            let mut track = rivu_protocol::test_support::artwork_track("source.wav".into());
            track.id = 41;
            Rc::make_mut(&mut this.state).current_track = Some(Arc::new(track.clone()));
            Rc::make_mut(&mut this.state).system.export_formats =
                Some(vec![AudioExportFormat::Wav]);
            this.show_export(cx);
            this.export.monitor_eq = Some(this.export_monitor_snapshot());
            this.stage_graph_text(FieldKey::ExportPath, " result.wav".into(), cx);
            let captured_eq = this.export.monitor_eq.clone();
            track.id = 42;
            Rc::make_mut(&mut this.state).current_track = Some(Arc::new(track));
            Arc::make_mut(&mut Rc::make_mut(&mut this.state).system.config)
                .equalizer
                .enabled = false;
            let request = this.export_request(cx).unwrap();
            assert_eq!(request.source, AudioExportSource::Original { track_id: 41 });
            assert_eq!(request.path, PathBuf::from(" result.wav"));
            assert_eq!(request.monitor_eq, captured_eq);
            assert!(request.monitor_eq.as_ref().unwrap().enabled);
            assert!(request.encoding.sample_rate.is_none());
            assert!(request.encoding.channels.is_none());
            this.start_export(cx);
            let Command::AudioExport { request } = this.commands.pop_front().unwrap().command
            else {
                panic!("expected an export request");
            };
            assert_eq!(request.source, AudioExportSource::Original { track_id: 41 });
        });
    }

    #[gpui::test]
    fn graph_export_captures_port_revision_and_does_not_add_monitor_eq(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(Input::init);
        let (_directory, _runtime, owner) = test_support::owner(cx, test_support::config());
        owner.update(cx, |this, cx| {
            this.command_active = true;
            let mut track = rivu_protocol::test_support::artwork_track("source.wav".into());
            track.id = 7;
            Rc::make_mut(&mut this.state).current_track = Some(Arc::new(track));
            Rc::make_mut(&mut this.state).system.export_formats =
                Some(vec![AudioExportFormat::Wav]);
            let target = GraphPort { node: 3, port: 1 };
            this.show_export(cx);
            this.export.source = Source::Graph(target);
            this.stage_graph_text(FieldKey::ExportPath, "out.wav".into(), cx);
            this.stage_graph_text(FieldKey::ExportBitrate, "irrelevant".into(), cx);
            this.stage_graph_text(FieldKey::ExportCompression, "irrelevant".into(), cx);
            Arc::make_mut(&mut Rc::make_mut(&mut this.state).system.config)
                .processing_graph
                .revision = 9;
            let request = this.export_request(cx).unwrap();
            assert_eq!(
                request.source,
                AudioExportSource::Graph {
                    track_id: 7,
                    target,
                    revision: 9
                }
            );
            assert!(request.monitor_eq.is_none());
            this.stage_graph_text(FieldKey::ExportRate, "44100".into(), cx);
            this.export.encoding.channels = Some(1);
            let request = this.export_request(cx).unwrap();
            assert_eq!(request.encoding.sample_rate, Some(44_100));
            assert_eq!(request.encoding.channels, Some(1));
            this.export.encoding.format = AudioExportFormat::Mp3;
            assert!(this.export_request(cx).is_err());
            this.stage_graph_text(FieldKey::ExportBitrate, "192".into(), cx);
            assert_eq!(this.export_request(cx).unwrap().encoding.bitrate_kbps, 192);
        });
    }

    #[gpui::test]
    fn encoder_discovery_recovers_after_queue_rejection(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(Input::init);
        let (_directory, _runtime, owner) = test_support::owner(cx, test_support::config());
        owner.update(cx, |this, cx| {
            this.command_active = true;
            Rc::make_mut(&mut this.state).current_track = Some(Arc::new(
                rivu_protocol::test_support::artwork_track("source.wav".into()),
            ));
            this.initialize_export(cx);
            assert!(
                this.commands.is_empty(),
                "draft setup/render does not load encoders"
            );
            this.pending = 64;
            this.probe_export_formats(cx);
            assert!(this.commands.is_empty());
            this.pending = 0;
            this.probe_export_formats(cx);
            assert_eq!(this.commands.len(), 1);
            assert!(matches!(
                this.commands.pop_front().unwrap().command,
                Command::ProbeAudioExportFormats
            ));
            this.pending = 0;
            assert!(!this.export_format_available(AudioExportFormat::Mp3));
            Rc::make_mut(&mut this.state).system.export_formats =
                Some(vec![AudioExportFormat::Wav]);
            assert!(this.export_format_available(AudioExportFormat::Wav));
            assert!(!this.export_format_available(AudioExportFormat::Mp3));
            this.export.encoding.format = AudioExportFormat::Mp3;
            this.stage_graph_text(FieldKey::ExportPath, "result.mp3".into(), cx);
            let draft = this.export_request(cx).unwrap();
            this.start_export(cx);
            assert!(
                this.commands.is_empty(),
                "unavailable codec cannot enqueue work"
            );
            Rc::make_mut(&mut this.state).system.export_formats =
                Some(vec![AudioExportFormat::Wav, AudioExportFormat::Mp3]);
            this.start_export(cx);
            assert_eq!(this.commands.len(), 1);
            let Command::AudioExport { request } = this.commands.pop_front().unwrap().command
            else {
                panic!("publishing MP3 support should admit the same draft");
            };
            assert_eq!(request, draft);
        });
    }

    struct ExportWindow(Entity<AudioProcessing>);

    impl Render for ExportWindow {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.0
                .update(cx, |this, cx| this.render_panel(7, window, cx))
        }
    }

    #[gpui::test]
    fn graph_export_accepts_selected_port_without_output_node(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(Input::init);
        let (_directory, _runtime, owner) = test_support::owner(cx, test_support::config());
        let target = GraphPort { node: 2, port: 1 };
        owner.update(cx, |this, cx| {
            let state = Rc::make_mut(&mut this.state);
            let mut track = rivu_protocol::test_support::artwork_track("source.wav".into());
            track.id = 7;
            state.current_track = Some(Arc::new(track));
            state.system.export_formats = Some(vec![AudioExportFormat::Wav]);
            let graph = &mut Arc::make_mut(&mut state.system.config).processing_graph;
            graph.revision = 9;
            graph.nodes[1].kind = GraphNodeKind::Separate {
                config: Default::default(),
            };
            graph.validate().unwrap();
            this.reconcile_graph(cx);
        });
        let window = cx.open_window(size(px(1200.), px(1000.)), {
            let owner = owner.clone();
            move |_, _| ExportWindow(owner)
        });
        let handle = window.into();
        draw(cx, handle);
        click(cx, handle, "graph-port-7-2-true-1");
        click(cx, handle, "processing-page-7-processing-tab-export");
        owner.update(cx, |this, cx| {
            this.stage_graph_text(FieldKey::ExportPath, "out.wav".into(), cx);
        });
        draw(cx, handle);
        click(cx, handle, "audio-export-source-7-true");
        owner.read_with(cx, |this, cx| {
            assert_eq!(
                this.export_request(cx).unwrap().source,
                AudioExportSource::Graph {
                    track_id: 7,
                    target,
                    revision: 9
                }
            );
        });
    }

    #[gpui::test]
    fn native_export_controls_preserve_drafts_and_submit_selected_format(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(Input::init);
        let (_directory, _runtime, owner) = test_support::owner(cx, test_support::config());
        owner.update(cx, |this, cx| {
            this.command_active = true;
            Rc::make_mut(&mut this.state).current_track = Some(Arc::new(
                rivu_protocol::test_support::artwork_track("source.wav".into()),
            ));
            Rc::make_mut(&mut this.state).system.export_formats =
                Some(vec![AudioExportFormat::Wav, AudioExportFormat::Mp3]);
            this.show_export(cx);
        });
        let window = cx.open_window(size(px(1200.), px(1000.)), {
            let owner = owner.clone();
            move |_, _| ExportWindow(owner)
        });
        let handle = window.into();
        draw(cx, handle);
        let input = owner.read_with(cx, |this, _| {
            this.fields[&FieldKey::ExportPath].input.clone()
        });
        cx.update_window(handle, |_, window, cx| {
            input.read(cx).focus_handle(cx).focus(window, cx)
        })
        .unwrap();
        for key in ["o", "u", "t", ".", "m", "p", "3"] {
            cx.update_window(handle, |_, window, cx| {
                window.dispatch_keystroke(Keystroke::parse(key).unwrap(), cx)
            })
            .unwrap();
        }
        draw(cx, handle);
        click(cx, handle, "audio-export-start-7");
        owner.read_with(cx, |this, _| assert!(this.commands.is_empty()));
        click(cx, handle, "audio-export-fix-extension-7");
        owner.read_with(cx, |this, cx| {
            assert_eq!(this.text(FieldKey::ExportPath, cx), "out.wav");
        });
        owner.update(cx, |this, cx| {
            this.stage_graph_text(FieldKey::ExportPath, "out.mp3".into(), cx);
        });
        click(cx, handle, "audio-export-format-7-mp3");
        assert!(
            VisualTestContext::from_window(handle, cx)
                .debug_bounds("audio-export-bitrate-7")
                .is_some()
        );
        assert!(
            VisualTestContext::from_window(handle, cx)
                .debug_bounds("audio-export-compression-7")
                .is_none()
        );
        owner.read_with(cx, |this, cx| {
            assert_eq!(this.text(FieldKey::ExportPath, cx), "out.mp3")
        });
        click(cx, handle, "audio-export-format-7-flac");
        owner.read_with(cx, |this, _| {
            assert_eq!(this.export.encoding.format, AudioExportFormat::Mp3)
        });
        click(cx, handle, "audio-export-eq-7");
        click(cx, handle, "audio-export-start-7");
        owner.update(cx, |this, _| {
            let Command::AudioExport { request } = this.commands.pop_front().unwrap().command
            else {
                panic!("expected native Start to enqueue export");
            };
            assert_eq!(request.path, PathBuf::from("out.mp3"));
            assert_eq!(request.encoding.format, AudioExportFormat::Mp3);
            assert!(request.monitor_eq.as_ref().unwrap().enabled);
            assert_eq!(this.pending, 1);
        });
        click(cx, handle, "audio-export-start-7");
        owner.read_with(cx, |this, _| {
            assert!(
                this.commands.is_empty(),
                "pending export disables duplicate submission"
            )
        });
        click(cx, handle, "processing-page-7-processing-tab-results");
        cx.update_window(handle, |_, window, cx| {
            assert!(!input.read(cx).is_focused(window))
        })
        .unwrap();
    }
}
