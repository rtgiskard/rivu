//! Window coordination of feature intents; feature models and workers remain owner-local.
pub(super) mod content_menu;
pub(super) mod manual_actions;
pub(super) mod queue_replace;

use crate::gui::window::*;
use manual_actions::ManualAction;

impl WindowView {
    #[cfg(test)]
    pub(in crate::gui) fn material_intent_fenced(
        &mut self,
        intent: appearance::material::MaterialIntent,
        cx: &mut Context<Self>,
    ) {
        self.material_intent(intent, cx);
        // The command worker is FIFO. This ACK follows the real material save,
        // even though its GUI completion cannot run inside this test closure.
        let delivery =
            futures::executor::block_on(self.handle.request_command(Command::DismissError));
        assert!(delivery.observed_result().is_ok(), "{delivery:?}");
        let persisted = appearance::material::MaterialSession::from_preferences(
            &self.handle.config_snapshot().material,
        );
        let preview = appearance::material::MaterialSession::current(cx);
        assert_eq!(persisted.enabled, preview.enabled);
        assert_eq!(
            persisted.default_artwork_fallback,
            preview.default_artwork_fallback
        );
        assert_eq!(
            persisted.interaction_background_strength,
            preview.interaction_background_strength
        );
        assert_eq!(persisted.material, preview.material);
        assert_eq!(persisted.settings, preview.settings);
    }

    pub(in crate::gui) fn material_intent(
        &mut self,
        intent: appearance::material::MaterialIntent,
        cx: &mut Context<Self>,
    ) {
        let previous = appearance::material::MaterialSession::current(cx);
        if !previous.enabled
            && !matches!(intent, appearance::material::MaterialIntent::SetEnabled(_))
        {
            return;
        }
        if !cx
            .default_global::<appearance::material::MaterialSession>()
            .apply(intent)
        {
            return;
        }
        let change = cx
            .global::<appearance::material::MaterialSession>()
            .change(intent);
        match self
            .handle
            .enqueue_config(rivu_protocol::model::ConfigMutation::Material(change))
        {
            Ok(completion) => {
                cx.default_global::<appearance::material::MaterialSession>()
                    .begin_save();
                let handle = self.handle.clone();
                cx.spawn(async move |this, cx| {
                    let delivery = completion.await;
                    let result = delivery.observed_result();
                    let preferences = handle.config_snapshot();
                    let _ = this.update(cx, |this, cx| {
                        let previous = appearance::material::MaterialSession::current(cx);
                        cx.default_global::<appearance::material::MaterialSession>()
                            .finish_save(&preferences.material);
                        if let Err(error) = result {
                            this.error = Some(error);
                        }
                        this.material_changed(previous, cx);
                    });
                })
                .detach();
            }
            Err(error) => {
                cx.default_global::<appearance::material::MaterialSession>()
                    .restore(previous);
                self.error = Some(format!("{error:#}"));
                cx.notify();
                return;
            }
        }
        self.material_changed(previous, cx);
    }

    pub(in crate::gui) fn material_changed(
        &mut self,
        previous: appearance::material::MaterialSnapshot,
        cx: &mut Context<Self>,
    ) {
        let session = appearance::material::MaterialSession::current(cx);
        if !session.enabled {
            self.shell.material_edit = None;
            self.shell.material_choices.close();
        }
        let identity_changed =
            previous.enabled != session.enabled || previous.material != session.material;
        if identity_changed
            || (previous.settings.transition_seconds > 0.)
                != (session.settings.transition_seconds > 0.)
        {
            // Retire/re-enable ownership even when no future frame is sampled.
            // Material actions never reconcile unrelated feature demand.
            self.reconcile_material_demand(cx);
        }
        if identity_changed
            || previous.settings.edge_fade != session.settings.edge_fade
            || previous.interaction_background_strength != session.interaction_background_strength
        {
            // Cached descendants own material-dependent rows and list edge fades.
            cx.refresh_windows();
        } else {
            // Panel/backdrop decoration and controls are composed outside those caches.
            cx.notify();
        }
    }

    pub(super) fn subscribe_features(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Subscription> {
        let mut duplicates_open = self.duplicates.read(cx).is_open();
        let mut playlist_overlay =
            self.playlists.read(cx).editor_open() || self.playlists.read(cx).action().is_some();
        vec![
            cx.subscribe_in(&self.library, window, |this, _, event, window, cx| {
                use library::LibraryEvent;
                match event {
                    LibraryEvent::Select(request) => {
                        let intent = this.begin_manual_intent(cx);
                        let request = request.clone();
                        this.library.update(cx, |owner, cx| {
                            owner.prepare_library_row(intent, request, cx)
                        });
                    }
                    LibraryEvent::Navigate(index) => {
                        let intent = this.begin_manual_intent(cx);
                        this.library
                            .update(cx, |owner, cx| owner.prepare_tree_row(intent, *index, cx));
                    }
                    LibraryEvent::Ready(intent, commit) => {
                        if let Some(commit) = commit.borrow_mut().take() {
                            this.ready_manual_action(*intent, ManualAction::Library(commit), cx);
                        }
                    }
                    LibraryEvent::Failed(intent) => this.settle_manual_intent(*intent),
                    LibraryEvent::SelectionChanged(id) => {
                        this.metadata.update(cx, |owner, cx| {
                            if let Some(id) = id {
                                owner.request_track(*id, cx);
                            } else {
                                owner.clear_selection(cx);
                            }
                        });
                        this.sync_waveform(cx);
                    }
                    LibraryEvent::SearchChanged => this.search_changed(cx),
                    LibraryEvent::Focus => {
                        this.set_browser_focus(Some(BrowserFocus::List(ListFocus::Library)), cx);
                        this.focus_layout(window, cx);
                    }
                    LibraryEvent::Reveal => this.activate_library(window, cx, false),
                    LibraryEvent::ContentMenu(payload) => {
                        if let Some(menu) = payload.borrow_mut().take() {
                            this.open_object_menu(
                                menu.request,
                                menu.guard,
                                menu.remove,
                                menu.nodes,
                                menu.root,
                                cx,
                            );
                        }
                    }
                    LibraryEvent::Error(error) => this.feature_error(error, cx),
                }
            }),
            cx.subscribe_in(&self.queue, window, |this, _, event, window, cx| {
                use queue::QueueEvent;
                match event {
                    QueueEvent::SelectionRequested(request) => {
                        let intent = this.begin_manual_intent(cx);
                        this.queue.update(cx, |owner, cx| {
                            owner.prepare_selection(*request, intent, cx)
                        });
                    }
                    QueueEvent::SelectionReady { intent, commit } => {
                        if let Some(commit) = commit.borrow_mut().take() {
                            this.ready_manual_action(*intent, ManualAction::Queue(commit), cx);
                        }
                    }
                    QueueEvent::SelectionFailed(intent) => this.settle_manual_intent(*intent),
                    QueueEvent::SelectionCommitted { track_id } => {
                        this.selected_track(*track_id, cx)
                    }
                    QueueEvent::SearchChanged => this.search_changed(cx),
                    QueueEvent::FocusRequested => {
                        this.set_browser_focus(Some(BrowserFocus::List(ListFocus::Queue)), cx);
                        this.focus_layout(window, cx);
                    }
                    QueueEvent::ContentMenu {
                        request,
                        structure_revision,
                        remove,
                    } => {
                        if let Some(request) = request.borrow_mut().take() {
                            this.open_object_menu(
                                request,
                                list_interaction::ContentGuard::Queue {
                                    structure_revision: *structure_revision,
                                },
                                remove.borrow_mut().take(),
                                None,
                                None,
                                cx,
                            );
                        }
                    }
                    QueueEvent::DropLibrary(nodes, destination) => {
                        if let Some(nodes) = nodes.borrow_mut().take() {
                            this.library.update(cx, |owner, cx| {
                                owner.resolve_library_drag(&nodes, *destination, cx)
                            });
                        }
                    }
                    QueueEvent::DropContent(source, destination) => {
                        if let Some(source) = source.borrow_mut().take() {
                            this.drop_content(source, *destination, cx);
                        }
                    }
                    QueueEvent::DropPlaylist(ids, destination) => {
                        if let Some(ids) = ids.borrow_mut().take() {
                            this.send_content_tracks(ids, *destination, cx);
                        }
                    }
                    QueueEvent::Error(error) => this.feature_error(error, cx),
                }
            }),
            cx.subscribe_in(&self.playlists, window, |this, _, event, window, cx| {
                use playlists::PlaylistEvent;
                match event {
                    PlaylistEvent::Selection(request) => {
                        // Resolve while the feature's previous desired cursor still exists.
                        // Root cancellation retires it; the prepared target and scope survive.
                        let prepared = this.playlists.update(cx, |owner, cx| {
                            owner.prepare_selection_request(*request, cx)
                        });
                        if let Some(prepared) = prepared {
                            let intent = this.begin_manual_intent(cx);
                            this.playlists.update(cx, |owner, cx| {
                                owner.prepare_selection(prepared, intent, cx)
                            });
                        }
                    }
                    PlaylistEvent::Ready(intent, commit) => {
                        if let Some(commit) = commit.borrow_mut().take() {
                            this.ready_manual_action(*intent, ManualAction::Playlist(commit), cx);
                        }
                    }
                    PlaylistEvent::Failed(intent) => this.settle_manual_intent(*intent),
                    PlaylistEvent::InvalidateManualIntent => {
                        this.invalidate_manual_intent(cx);
                    }
                    PlaylistEvent::SearchChanged => this.search_changed(cx),
                    PlaylistEvent::Metadata(id) => this.selected_track(*id, cx),
                    PlaylistEvent::Focus(focus) => {
                        if focus.is_some() {
                            this.set_browser_focus(*focus, cx);
                        }
                        this.focus_layout(window, cx);
                    }
                    PlaylistEvent::FocusName => this
                        .playlists
                        .update(cx, |owner, cx| owner.focus_name(window, cx)),
                    PlaylistEvent::ClearMenus => {
                        this.panel_menu = None;
                        this.replace_content_menu(None, cx);
                        this.queue_replace = None;
                        cx.notify();
                    }
                    PlaylistEvent::CancelInteraction => this.cancel_interaction(window, cx),
                    PlaylistEvent::QueueReplace(payload) => {
                        if let Some(replacement) = payload.borrow_mut().take() {
                            this.request_queue_replace(replacement, cx);
                        }
                    }
                    PlaylistEvent::AppendPlaylist { id, revision } => {
                        this.append_playlist_to_queue(*id, *revision, cx);
                    }
                    PlaylistEvent::ResolveLibrary(nodes, destination) => {
                        if let Some(nodes) = nodes.borrow_mut().take() {
                            this.library.update(cx, |owner, cx| {
                                owner.resolve_library_drag(&nodes, *destination, cx)
                            });
                        }
                    }
                    PlaylistEvent::Transfer(source, destination) => {
                        if let Some(source) = source.borrow_mut().take() {
                            this.drop_content(source, *destination, cx);
                        }
                    }
                    PlaylistEvent::ContentMenu(payload) => {
                        if let Some(menu) = payload.borrow_mut().take() {
                            this.open_object_menu(
                                menu.request,
                                menu.guard,
                                menu.remove,
                                None,
                                None,
                                cx,
                            );
                        }
                    }
                    PlaylistEvent::Error(error) => this.feature_error(error, cx),
                }
            }),
            cx.subscribe_in(&self.history, window, |this, _, event, window, cx| {
                use history::HistoryEvent;
                match event {
                    HistoryEvent::SelectionRequested {
                        id,
                        shift,
                        additive,
                    } => {
                        let intent = this.begin_manual_intent(cx);
                        let prepared = this.history.update(cx, |owner, cx| {
                            owner.prepare_selection(*id, *shift, *additive, intent, cx)
                        });
                        if !prepared {
                            this.settle_manual_intent(intent);
                        }
                    }
                    HistoryEvent::SelectionReady {
                        intent,
                        commit,
                        structure_revision,
                    } => {
                        if let Some(commit) = commit.borrow_mut().take() {
                            this.ready_manual_action(
                                *intent,
                                ManualAction::History {
                                    commit,
                                    structure_revision: *structure_revision,
                                },
                                cx,
                            );
                        }
                    }
                    HistoryEvent::SelectionCommitted { track_id } => {
                        this.selected_track(*track_id, cx)
                    }
                    HistoryEvent::SearchChanged => this.search_changed(cx),
                    HistoryEvent::InvalidateManualIntent => this.invalidate_manual_intent(cx),
                    HistoryEvent::FocusRequested { panel_id } => {
                        this.search_panel = Some(*panel_id);
                        this.set_browser_focus(Some(BrowserFocus::History), cx);
                        this.focus_layout(window, cx);
                    }
                    HistoryEvent::ContentMenu(payload) => {
                        if let Some(request) = payload.borrow_mut().take() {
                            let remove = match &request.source {
                                crate::gui::list_interaction::TrackSource::Tracks(track_ids) => {
                                    Some(rivu_protocol::model::Command::RemoveHistory {
                                        track_ids: track_ids.clone(),
                                    })
                                }
                                crate::gui::list_interaction::TrackSource::Album { .. } => None,
                            };
                            this.open_object_menu(
                                request,
                                crate::gui::list_interaction::ContentGuard::None,
                                remove,
                                None,
                                None,
                                cx,
                            );
                        }
                    }
                    HistoryEvent::Error(error) => this.feature_error(error, cx),
                }
            }),
            cx.subscribe(&self.metadata, |this, _, event, cx| {
                use metadata::MetadataEvent;
                match event {
                    MetadataEvent::ReloadPlaybackRequested => {
                        let intent = this.begin_manual_intent(cx);
                        this.ready_manual_action(intent, ManualAction::ReloadPlayback, cx);
                    }
                    MetadataEvent::TrackChanged => this.sync_waveform(cx),
                    MetadataEvent::Error(error) => this.feature_error(error, cx),
                }
            }),
            cx.subscribe_in(&self.duplicates, window, |this, _, _, window, cx| {
                if this.shell.is_open(shell::Surface::Settings) {
                    this.settings.read(cx).focus_handle(cx).focus(window, cx);
                } else {
                    this.focus_layout(window, cx);
                }
                cx.notify();
            }),
            cx.subscribe_in(&self.playback, window, |this, _, event, window, cx| {
                use playback::PlaybackEvent;
                let slider = match event {
                    PlaybackEvent::SliderDown {
                        dragging, queue_id, ..
                    } => Some((*dragging, *queue_id)),
                    PlaybackEvent::SliderKey {
                        slider, queue_id, ..
                    } => Some((*slider, *queue_id)),
                    _ => None,
                };
                if let Some((slider, queue_id)) = slider {
                    let panel = match slider {
                        Dragging::Seek(panel) | Dragging::Volume(panel) => panel,
                        Dragging::Split(_) => return,
                    };
                    if !this.panel_demand(shell::panels::PanelKind::Transport.key())
                        || !this.workspace.panels.is_panel_active(panel)
                        || !this.workspace.panels.panel(panel).is_some_and(|panel| {
                            panel.kind == shell::panels::PanelKind::Transport.key()
                        })
                        || matches!(slider, Dragging::Seek(_))
                            && (queue_id.is_none() || queue_id != this.state.queue.current_id)
                    {
                        return;
                    }
                }
                match event {
                    PlaybackEvent::LocateQueue => {
                        if this.reveal_queue_panel(window, cx) {
                            this.queue
                                .update(cx, |owner, cx| owner.locate_playing_queue(window, cx));
                        }
                    }
                    PlaybackEvent::SliderDown {
                        dragging,
                        position,
                        alt,
                        queue_id,
                    } => {
                        this.synchronize_interaction(window, cx);
                        let cancellation = this.workspace.interaction.begin_slider(
                            *dragging,
                            *queue_id,
                            crate::gui::playback::seekable_duration(&this.state.playback),
                        );
                        if cancellation.docking {
                            cx.stop_active_drag(window);
                        }
                        this.apply_interaction_cancellation(cancellation, cx);
                        this.drag_position(*position, *alt, cx);
                    }
                    PlaybackEvent::SliderKey {
                        slider,
                        key,
                        queue_id,
                    } => {
                        // A later pointer release must not overwrite the keyboard command.
                        if matches!(slider, Dragging::Volume(_))
                            && matches!(
                                this.workspace.interaction.dragging(),
                                Some(Dragging::Volume(_))
                            )
                        {
                            this.cancel_volume_drag(cx);
                        } else {
                            this.cancel_interaction(window, cx);
                        }
                        this.playback.update(cx, |playback, cx| {
                            playback.slider_key(*slider, *key, *queue_id, cx);
                        });
                    }
                    PlaybackEvent::Error(error) => this.feature_error(error, cx),
                }
            }),
            cx.observe(&self.library, |this, _, cx| this.sync_transfer_state(cx)),
            cx.observe(&self.duplicates, move |_, owner, cx| {
                let open = owner.read(cx).is_open();
                if open || duplicates_open {
                    cx.notify();
                }
                duplicates_open = open;
            }),
            cx.observe(&self.playlists, move |this, owner, cx| {
                let open = owner.read(cx).editor_open() || owner.read(cx).action().is_some();
                if open
                    || playlist_overlay
                    || this
                        .content_menu
                        .as_ref()
                        .is_some_and(content_menu::ContentMenu::playlist_picker_open)
                {
                    cx.notify();
                }
                playlist_overlay = open;
            }),
        ]
    }

    fn feature_error(&mut self, error: &str, cx: &mut Context<Self>) {
        self.error = Some(error.to_owned());
        cx.notify();
    }

    fn selected_track(&mut self, id: i64, cx: &mut Context<Self>) {
        self.metadata
            .update(cx, |owner, cx| owner.request_track(id, cx));
        self.sync_waveform(cx);
    }

    fn search_changed(&mut self, cx: &mut Context<Self>) {
        let intent = self.begin_manual_intent(cx);
        self.metadata
            .update(cx, |owner, cx| owner.clear_selection(cx));
        self.settle_manual_intent(intent);
        self.sync_waveform(cx);
    }

    pub(super) fn set_browser_focus(
        &mut self,
        focus: Option<BrowserFocus>,
        cx: &mut Context<Self>,
    ) {
        let changed = self.focus != focus;
        self.focus = focus;
        self.library.update(cx, |owner, cx| {
            owner.set_focused(focus == Some(BrowserFocus::List(ListFocus::Library)), cx)
        });
        self.queue.update(cx, |owner, cx| {
            owner.set_focused(focus == Some(BrowserFocus::List(ListFocus::Queue)), cx)
        });
        self.playlists.update(cx, |owner, cx| {
            owner.set_focused(
                matches!(
                    focus,
                    Some(BrowserFocus::Playlists | BrowserFocus::List(ListFocus::PlaylistTracks))
                ),
                cx,
            )
        });
        if changed {
            cx.notify();
        }
    }

    pub(super) fn sync_transfer_state(&self, cx: &mut Context<Self>) {
        let pending = self.library.read(cx).library_range_pending();
        self.queue
            .update(cx, |owner, cx| owner.set_transfer_state(pending, cx));
        self.playlists
            .update(cx, |owner, cx| owner.set_transfer_state(pending, cx));
    }

    pub(super) fn reconcile_features(&mut self, cx: &mut Context<Self>) {
        self.library
            .update(cx, |owner, cx| owner.reconcile(Rc::clone(&self.state), cx));
        self.queue
            .update(cx, |owner, cx| owner.reconcile(Rc::clone(&self.state), cx));
        self.playlists
            .update(cx, |owner, cx| owner.reconcile(Rc::clone(&self.state), cx));
        self.history.update(cx, |owner, cx| {
            owner.reconcile(Rc::clone(&self.state), cx);
            owner.set_ui_font(self.ui_font.clone(), cx);
        });
        self.metadata.update(cx, |owner, cx| {
            owner.reconcile(Rc::clone(&self.state), cx);
            owner.set_ui_font(self.ui_font.clone(), cx);
        });
        self.duplicates
            .update(cx, |owner, cx| owner.reconcile(Rc::clone(&self.state), cx));
        self.playback
            .update(cx, |owner, cx| owner.reconcile(Rc::clone(&self.state), cx));
        self.audio_processing
            .update(cx, |owner, cx| owner.reconcile(Rc::clone(&self.state), cx));
        self.reconcile_feature_demand(cx);
    }

    pub(super) fn reconcile_material_demand(&self, cx: &mut Context<Self>) {
        let material = appearance::material::MaterialSession::current(cx);
        self.atmosphere.update(cx, |atmosphere, cx| {
            atmosphere.sync(
                self.state.current_track(),
                material.material,
                material.settings.transition_seconds,
                material.enabled && self.window_visible && !self.state.system.shutting_down,
                self.panel_demand(crate::gui::shell::panels::PanelKind::Transport.key())
                    || self.panel_demand(crate::gui::shell::panels::PanelKind::Artwork.key()),
                cx,
            );
        });
    }

    pub(super) fn reconcile_feature_demand(&self, cx: &mut Context<Self>) {
        self.audio_processing.update(cx, |owner, cx| {
            owner.sync_panels(
                &self.workspace.panels,
                self.window_visible && !self.state.system.shutting_down,
                cx,
            )
        });
        self.reconcile_material_demand(cx);
        let library_visible = self.panel_demand("library");
        let available = !self.workspace.layouts.current().locked
            || self.workspace.panels.contains_kind("library");
        self.library.update(cx, |owner, cx| {
            owner.set_available(available);
            owner.set_visible(library_visible, cx);
        });
        self.queue.update(cx, |owner, cx| {
            owner.set_visible(self.panel_demand("queue"), cx)
        });
        self.playlists.update(cx, |owner, cx| {
            owner.set_visibility(
                self.window_visible,
                self.panel_demand("playlists"),
                self.content_menu
                    .as_ref()
                    .is_some_and(content_menu::ContentMenu::playlist_picker_open),
                cx,
            )
        });
        let artwork_consumers = if self.window_visible && !self.state.system.shutting_down {
            self.workspace.panels.metadata_consumers()
        } else {
            &[]
        };
        let metadata_visible = self.panel_demand("metadata");
        self.metadata.update(cx, |owner, cx| {
            owner.set_visible(
                metadata_visible || self.panel_demand("audio_processing"),
                cx,
            );
            owner.set_source_peak_demand(metadata_visible, cx);
            owner.set_preview_demand(
                self.window_visible
                    && !self.state.system.shutting_down
                    && self.state.current_track().is_none()
                    && self.state.system.config.visualization_enabled
                    && self.workspace.panels.panels().any(|panel| {
                        panel.kind == "audio_visualizer"
                            && panel
                                .audio_visualizer
                                .unwrap_or_else(|| self.state.system.config.as_ref().into())
                                .style
                                == rivu_format::config::AudioVisualizerStyle::Waveform
                    }),
                cx,
            );
            owner.retain_artwork_consumers(artwork_consumers);
        });
    }

    pub(super) fn cancel_window_reads(&self, cx: &mut Context<Self>) {
        self.library.update(cx, |owner, _| owner.cancel_reads());
        self.queue
            .update(cx, |owner, cx| owner.cancel_window_reads(cx));
        self.playlists
            .update(cx, |owner, cx| owner.cancel_window_reads(cx));
        self.metadata.update(cx, |owner, _| owner.cancel_read());
    }

    pub(super) fn sync_playback_interaction(&self, cx: &mut Context<Self>) {
        self.playback.update(cx, |owner, cx| {
            owner.set_interaction(
                self.workspace.interaction.seek_preview(),
                self.workspace.interaction.dragging(),
                cx,
            )
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        gui::layout::persistence::{LayoutPersistence, LoadedLayouts},
        test_support::{ConfigFixture, CoreRuntime},
    };
    use core::prelude::v1::test;

    #[gpui::test]
    fn stale_or_hidden_playback_controls_cannot_change_volume(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(rivu_ui::input::Input::init);
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.toml");
        rivu_format::config::Config {
            volume: 0.3,
            ffmpeg_enabled: false,
            mpris_enabled: false,
            ..Default::default()
        }
        .save_fixture(&config)
        .unwrap();
        let runtime = CoreRuntime::start(directory.path(), &config).unwrap();
        let save =
            LayoutPersistence::new(LoadedLayouts::load(directory.path().join("layout.json")));
        let handle = runtime.handle.clone();
        let save_handle = save.handle();
        let artwork = std::sync::Arc::new(rivu_metadata::artwork::ArtworkManager::new(
            directory.path(),
        ));
        let window = cx.add_window(move |window, cx| {
            let mut app = WindowView::new(
                handle,
                save_handle,
                artwork,
                Default::default(),
                std::sync::Arc::new(Localizer::new("en")),
                window,
                cx,
            );
            app.handle.set_wakeup(|| {});
            app.window_visible = false;
            app.reconcile_feature_demand(cx);
            app
        });
        let app = window.root(cx).unwrap();
        let (playback, panel) = app.update(cx, |app, _| {
            let panel = app
                .workspace
                .panels
                .active_panels()
                .find(|panel| panel.kind == shell::panels::PanelKind::Transport.key())
                .unwrap()
                .id;
            (app.playback.clone(), panel)
        });
        let emit = |cx: &mut TestAppContext, panel| {
            playback.update(cx, |_, cx| {
                cx.emit(playback::PlaybackEvent::SliderKey {
                    slider: Dragging::Volume(panel),
                    key: rivu_ui::SliderKey::End,
                    queue_id: None,
                })
            });
            cx.run_until_parked();
            let ack =
                futures::executor::block_on(runtime.handle.request_command(Command::DismissError));
            assert!(ack.observed_result().is_ok(), "{ack:?}");
            runtime.handle.gui_snapshot().playback.volume
        };
        assert_eq!(emit(cx, panel), 0.3);
        app.update(cx, |app, _| app.window_visible = true);
        assert_eq!(emit(cx, u64::MAX), 0.3);
        assert_eq!(emit(cx, panel), 1.);
    }
}
