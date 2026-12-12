use super::test_support::draw;
use super::*;
use crate::test_support::CoreRuntime;
use core::prelude::v1::test;

const PANEL: u64 = 7;

struct GraphWindow {
    processing: Entity<AudioProcessing>,
    input: Entity<Input>,
}

impl Render for GraphWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = self.processing.read(cx).panel.unwrap_or(PANEL);
        column().size_full().child(self.input.clone()).child(
            div().w_full().h(px(500.)).child(
                self.processing
                    .update(cx, |this, cx| this.routing_canvas(panel, window, cx)),
            ),
        )
    }
}

fn owner_fixture(
    cx: &mut TestAppContext,
) -> (tempfile::TempDir, CoreRuntime, Entity<AudioProcessing>) {
    cx.executor().allow_parking();
    let mut config = crate::gui::audio_processing::test_support::config();
    config.processing_graph.nodes.push(GraphNode {
        id: 3,
        position: [360., 240.],
        kind: GraphNodeKind::Separate {
            config: Default::default(),
        },
    });
    config.processing_graph.next_id = 4;
    crate::gui::audio_processing::test_support::owner(cx, config)
}

fn fixture(
    cx: &mut TestAppContext,
) -> (
    tempfile::TempDir,
    CoreRuntime,
    Entity<AudioProcessing>,
    AnyWindowHandle,
) {
    let (directory, runtime, processing) = owner_fixture(cx);
    let input = cx.new(|cx| Input::new("Editor", "12", "", cx));
    let window = cx.add_window({
        let processing = processing.clone();
        let input = input.clone();
        move |_, _| GraphWindow { processing, input }
    });
    let handle = window.into();
    draw(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        input.read(cx).focus_handle(cx).focus(window, cx);
    })
    .unwrap();
    (directory, runtime, processing, handle)
}

async fn wait_for_commands(
    cx: &mut TestAppContext,
    processing: &Entity<AudioProcessing>,
    handle: AnyWindowHandle,
) {
    cx.condition(processing, |this, _| this.pending == 0).await;
    draw(cx, handle);
}

fn node_point(processing: &Entity<AudioProcessing>, id: u64, cx: &TestAppContext) -> Point<Pixels> {
    processing.read_with(cx, |this, _| {
        let bounds = this.graph_editor.bounds.get().unwrap().0;
        let node = this
            .state
            .system
            .config
            .processing_graph
            .nodes
            .iter()
            .find(|n| n.id == id)
            .unwrap();
        bounds.origin
            + point(
                px(24. + node.position[0] + 80.),
                px(24. + node.position[1] + 16.),
            )
    })
}

fn press(cx: &mut TestAppContext, handle: AnyWindowHandle, position: Point<Pixels>) {
    cx.update_window(handle, |_, window, cx| {
        test_support::press_left(window, cx, position)
    })
    .unwrap();
}

fn release(cx: &mut TestAppContext, handle: AnyWindowHandle, position: Point<Pixels>) {
    cx.update_window(handle, |_, window, cx| {
        test_support::release_left(window, cx, position)
    })
    .unwrap();
    draw(cx, handle);
}

fn key(cx: &mut TestAppContext, handle: AnyWindowHandle, key: &str) {
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_keystroke(Keystroke::parse(key).unwrap(), cx);
    })
    .unwrap();
    draw(cx, handle);
}
fn replace_parameter_text(
    cx: &mut TestAppContext,
    processing: &Entity<AudioProcessing>,
    handle: AnyWindowHandle,
    key: FieldKey,
    text: &str,
) {
    cx.update_window(handle, |_, window, cx| {
        use gpui::EntityInputHandler as _;
        let input = processing.read(cx).fields[&key].input.clone();
        let length = input.read(cx).text().encode_utf16().count();
        input.update(cx, |input, cx| {
            input.replace_text_in_range(Some(0..length), text, window, cx)
        });
    })
    .unwrap();
    draw(cx, handle);
}

fn replace_backend_node(runtime: &CoreRuntime, kind: GraphNodeKind) {
    let revision = runtime.handle.config_snapshot().processing_graph.revision;
    let ack = futures::executor::block_on(runtime.handle.request_command(
        Command::ProcessingGraphEdit {
            expected_revision: revision,
            edit: Box::new(GraphEdit::Replace { id: 3, kind }),
        },
    ));
    assert!(ack.is_success(), "{:?}", ack.error());
}

#[gpui::test]
fn accepted_graph_ack_without_fresh_read_cannot_settle_undo(cx: &mut TestAppContext) {
    let (_directory, _runtime, processing, _window) = fixture(cx);
    processing.update(cx, |this, cx| {
        stage_pending_draft(this, cx);
        // A previously seen publication is not a post-command observation.
        let mut state = (*this.state).clone();
        Arc::make_mut(&mut state.system.config)
            .processing_graph
            .revision += 1;
        this.state = Rc::new(state);
        this.graph_ack(rivu_protocol::response::AckStatus::Succeeded, false, cx);
        this.reconcile_graph(cx);
        let pending = this.graph_editor.pending.as_ref().unwrap();
        assert!(pending.accepted);
        assert!(!pending.observed);
        assert_eq!(this.graph_editor.undo.len(), 1);
        assert_eq!(this.graph_editor.redo.len(), 1);
    });
}

fn stage_pending_draft(this: &mut AudioProcessing, cx: &mut Context<AudioProcessing>) -> FieldKey {
    let before = this.state.system.config.processing_graph.clone();
    let key = FieldKey::Graph(NodeField::new(
        before.node(3).unwrap(),
        GraphField::Neural(NeuralField::Threads),
    ));
    this.graph_editor.selected = Some(3);
    this.field(key, "Threads", "7".into(), cx);
    this.fields.get_mut(&key).unwrap().dirty = true;
    this.graph_editor.draft_stamps.insert(
        key,
        DraftStamp {
            revision: before.revision,
            generation: 1,
        },
    );
    this.graph_editor.undo.push_back(before.clone());
    this.graph_editor.redo.push_back(before.clone());
    this.graph_editor.pending = Some(PendingEdit {
        before,
        action: HistoryAction::Undo,
        submitted: vec![SubmittedField {
            key,
            text: "7".into(),
            generation: 1,
        }],
        equalizer_submitted: None,
        equalizer_target: None,
        accepted: false,
        observed: false,
        observation_after: None,
        select_after: None,
    });
    key
}

#[gpui::test]
fn failed_graph_ack_without_refresh_retires_pending_and_preserves_draft(cx: &mut TestAppContext) {
    use rivu_protocol::response::AckStatus;
    let (_directory, runtime, processing, _window) = fixture(cx);
    let core_revision = runtime.handle.config_snapshot().processing_graph.revision;
    for status in [AckStatus::NotAdmitted, AckStatus::Failed] {
        processing.update(cx, |this, cx| {
            let key = stage_pending_draft(this, cx);
            this.graph_ack(status, false, cx);
            assert!(!this.graph_busy());
            assert!(this.fields[&key].dirty);
            assert_eq!(this.fields[&key].input.read(cx).text(), "7");
            assert!(this.graph_editor.draft_stamps.contains_key(&key));
            assert!(this.graph_editor.field_errors.contains_key(&key));
            if status == AckStatus::Failed {
                assert!(this.graph_editor.undo.is_empty());
                assert!(this.graph_editor.redo.is_empty());
            }
        });
    }
    assert_eq!(
        runtime.handle.config_snapshot().processing_graph.revision,
        core_revision
    );
}

#[gpui::test]
fn unobserved_graph_ack_settles_on_later_snapshot_without_replaying_or_claiming_undo(
    cx: &mut TestAppContext,
) {
    use rivu_protocol::response::AckStatus;
    let (_directory, runtime, processing, _window) = fixture(cx);
    let core_revision = runtime.handle.config_snapshot().processing_graph.revision;
    for status in [AckStatus::Succeeded, AckStatus::Unknown] {
        for advance in [0, 1, 2] {
            processing.update(cx, |this, cx| {
                this.state = this.context.snapshot();
                let key = stage_pending_draft(this, cx);
                this.graph_ack(status, false, cx);
                this.reconcile_graph(cx);
                assert!(this.graph_busy());
                let mut state = (*this.state).clone();
                state.system.revision += 1;
                Arc::make_mut(&mut state.system.config)
                    .processing_graph
                    .revision += advance;
                this.reconcile(Rc::new(state), cx);
                assert!(!this.graph_busy());
                assert!(this.graph_editor.undo.is_empty());
                assert!(this.graph_editor.redo.is_empty());
                assert!(this.fields[&key].dirty);
                assert_eq!(this.fields[&key].input.read(cx).text(), "7");
                assert!(this.graph_editor.draft_stamps.contains_key(&key));
            });
        }
    }
    assert_eq!(
        runtime.handle.config_snapshot().processing_graph.revision,
        core_revision
    );
}

#[gpui::test]
async fn current_profile_action_adds_default_selection_without_changing_denoise_config(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, processing, handle) = fixture(cx);
    let config = rivu_dsp::denoise::DenoiseConfig {
        spectral_gain_floor_db: -18.5,
        ..Default::default()
    };
    replace_backend_node(
        &runtime,
        GraphNodeKind::Denoise {
            config: config.clone(),
            profile: None,
        },
    );
    let revision = runtime.handle.config_snapshot().processing_graph.revision;
    processing.update(cx, |this, cx| {
        this.reconcile(this.context.snapshot(), cx);
        let rendered = Rc::clone(&this.state);
        this.activate_graph_profile(3, &rendered, cx);
    });
    wait_for_commands(cx, &processing, handle).await;
    let committed = runtime.handle.config_snapshot();
    assert_eq!(
        committed.processing_graph.node(3).unwrap().kind,
        GraphNodeKind::Denoise {
            config,
            profile: Some(rivu_format::config::processing_graph::NoiseSelection {
                start_seconds: 0.,
                end_seconds: 1.,
            }),
        },
    );
    assert_eq!(committed.processing_graph.revision, revision + 1);
}

fn publish_after_profile_render(
    runtime: &CoreRuntime,
    processing: &Entity<AudioProcessing>,
    latest: GraphNodeKind,
    cx: &mut TestAppContext,
) -> Rc<GuiSnapshot> {
    replace_backend_node(
        runtime,
        GraphNodeKind::Denoise {
            config: Default::default(),
            profile: None,
        },
    );
    let rendered = processing.update(cx, |this, cx| {
        this.reconcile(this.context.snapshot(), cx);
        Rc::clone(&this.state)
    });
    replace_backend_node(runtime, latest);
    rendered
}

#[gpui::test]
async fn stale_rendered_profile_action_cannot_revert_newer_denoise_config_or_profile(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, processing, handle) = fixture(cx);
    for profile in [
        None,
        Some(rivu_format::config::processing_graph::NoiseSelection {
            start_seconds: 2.,
            end_seconds: 4.,
        }),
    ] {
        let config = rivu_dsp::denoise::DenoiseConfig {
            spectral_gain_floor_db: -18.5,
            ..Default::default()
        };
        let latest = GraphNodeKind::Denoise { config, profile };
        let rendered = publish_after_profile_render(&runtime, &processing, latest.clone(), cx);
        let revision = runtime.handle.config_snapshot().processing_graph.revision;
        processing.update(cx, |this, cx| {
            // Snapshot delivery can advance state before an old frame's callback fires.
            this.reconcile(this.context.snapshot(), cx);
            this.activate_graph_profile(3, &rendered, cx);
            assert_eq!(this.pending, 0, "a stale callback must not submit");
        });
        wait_for_commands(cx, &processing, handle).await;
        let committed = runtime.handle.config_snapshot();
        assert_eq!(committed.processing_graph.node(3).unwrap().kind, latest);
        assert_eq!(committed.processing_graph.revision, revision);
    }
}

#[gpui::test]
fn profile_action_reconciles_newer_context_before_submitting(cx: &mut TestAppContext) {
    let (_directory, runtime, processing, _handle) = fixture(cx);
    let rendered = publish_after_profile_render(
        &runtime,
        &processing,
        GraphNodeKind::Denoise {
            config: Default::default(),
            profile: Some(rivu_format::config::processing_graph::NoiseSelection {
                start_seconds: 3.,
                end_seconds: 5.,
            }),
        },
        cx,
    );
    let revision = runtime.handle.config_snapshot().processing_graph.revision;
    processing.update(cx, |this, cx| {
        this.activate_graph_profile(3, &rendered, cx);
        assert_eq!(this.state.system.config.processing_graph.revision, revision);
        assert!(this.graph_editor.pending.is_none());
    });
}

#[gpui::test]
fn profile_action_preserves_drafts_added_after_render(cx: &mut TestAppContext) {
    let (_directory, runtime, processing, _handle) = fixture(cx);
    replace_backend_node(
        &runtime,
        GraphNodeKind::Denoise {
            config: Default::default(),
            profile: None,
        },
    );
    processing.update(cx, |this, cx| {
        this.reconcile(this.context.snapshot(), cx);
        this.graph_select(3, cx);
        let rendered = Rc::clone(&this.state);
        let key = *this
            .fields
            .keys()
            .find(|key| {
                matches!(
                    key,
                    FieldKey::Graph(NodeField {
                        node: 3,
                        field: GraphField::Denoise(DenoiseField::Strength),
                        ..
                    })
                )
            })
            .unwrap();
        this.stage_graph_text(key, "0.25".into(), cx);
        this.activate_graph_profile(3, &rendered, cx);
        assert!(this.graph_editor.pending.is_none());
        assert!(this.fields[&key].dirty);
        assert_eq!(this.fields[&key].input.read(cx).text(), "0.25");
    });
}

#[gpui::test]
fn panel_removal_retires_the_painted_workbench(cx: &mut TestAppContext) {
    struct WorkbenchWindow(Entity<AudioProcessing>);
    impl Render for WorkbenchWindow {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.0
                .update(cx, |this, cx| this.graph_workspace(PANEL, window, cx))
        }
    }

    let (_directory, _runtime, processing) = owner_fixture(cx);
    let workbench = cx.add_window({
        let processing = processing.clone();
        move |_, _| WorkbenchWindow(processing)
    });
    let handle = workbench.into();
    draw(cx, handle);
    processing.update(cx, |this, cx| {
        assert_eq!(this.graph_editor.workbench.panel, Some(PANEL));
        this.sync_panels(&Default::default(), true, cx);
        assert!(this.graph_editor.workbench.panel.is_none());
    });
}

#[gpui::test]
fn ordinary_ack_keeps_retyped_draft_and_ignores_programmatic_sync(cx: &mut TestAppContext) {
    let (_directory, _runtime, processing, handle) = fixture(cx);
    let key = FieldKey::Neural(NeuralField::Threads);
    processing.update(cx, |this, _| this.command_active = true);
    let initial = processing.update(cx, |this, cx| this.field_input(PANEL, key, "Threads", cx));
    replace_parameter_text(cx, &processing, handle, key, "4");
    let submitted = processing.update(cx, |this, cx| {
        this.apply_field(key, cx);
        this.commands.pop_front().unwrap().field.unwrap()
    });
    processing.update(cx, |this, cx| {
        let rebound = this.field_input(PANEL + 1, key, "Threads", cx);
        assert_ne!(initial.entity_id(), rebound.entity_id());
    });
    replace_parameter_text(cx, &processing, handle, key, "5");
    replace_parameter_text(cx, &processing, handle, key, "4");
    let generation = processing.update(cx, |this, cx| {
        this.finish_parameter_fields(submitted, cx);
        assert!(this.fields[&key].dirty);
        assert_eq!(this.fields[&key].input.read(cx).text(), "4");
        this.apply_field(key, cx);
        let submitted = this.commands.pop_front().unwrap().field.unwrap();
        this.field_input(PANEL + 2, key, "Threads", cx);
        this.finish_parameter_fields(submitted, cx);
        assert!(!this.fields[&key].dirty);
        let generation = this.fields[&key].generation;
        this.fields[&key]
            .input
            .update(cx, |input, cx| input.set_text("6", cx));
        generation
    });
    cx.run_until_parked();
    processing.read_with(cx, |this, _| {
        assert!(!this.fields[&key].dirty);
        assert_eq!(this.fields[&key].generation, generation);
    });
    // Tentative IME text is a newer draft even when it equals the issued value.
    replace_parameter_text(cx, &processing, handle, key, "7");
    let submitted = processing.update(cx, |this, cx| {
        this.apply_field(key, cx);
        this.commands.pop_front().unwrap().field.unwrap()
    });
    let input = processing.read_with(cx, |this, _| this.fields[&key].input.clone());
    cx.update_window(handle, |_, window, cx| {
        use gpui::EntityInputHandler as _;
        input.update(cx, |input, cx| {
            input.focus_and_select_all(window, cx);
            input.replace_and_mark_text_in_range(None, "7", None, window, cx);
        });
    })
    .unwrap();
    cx.run_until_parked();
    processing.update(cx, |this, cx| {
        this.finish_parameter_fields(submitted, cx);
        assert!(this.fields[&key].dirty);
        assert!(this.fields[&key].input.read(cx).is_composing());
        this.apply_field(key, cx);
        assert!(this.commands.is_empty(), "preedit is not submitted");
    });
}

#[gpui::test]
fn stale_chooser_failure_cannot_pollute_new_draft_or_release_new_request(cx: &mut TestAppContext) {
    let (_directory, _runtime, processing, _handle) = fixture(cx);
    processing.update(cx, |this, cx| {
        this.graph_select(3, cx);
        let key = *this
            .fields
            .keys()
            .find(|key| {
                matches!(
                    key,
                    FieldKey::Graph(NodeField {
                        node: 3,
                        field: GraphField::Neural(NeuralField::Worker),
                        ..
                    })
                )
            })
            .unwrap();
        this.stage_graph_text(key, "python".into(), cx);
        let revision = this.state.system.config.processing_graph.revision;
        let generation = this.graph_editor.draft_stamps[&key].generation;
        let old = this.begin_path_request(PANEL, key);
        this.stage_graph_text(key, "new-worker.py".into(), cx);
        this.finish_graph_path_request(
            old,
            (revision, generation, "python"),
            Err::<_, &str>("old chooser failure"),
            cx,
        );
        assert!(
            this.choosing_path.is_none(),
            "the completed request retires its own busy state"
        );
        assert!(!this.graph_editor.field_errors.contains_key(&key));
        assert_eq!(this.text(key, cx), "new-worker.py");

        let generation = this.graph_editor.draft_stamps[&key].generation;
        let old = this.begin_path_request(PANEL, key);
        this.discard_graph_node(3, cx);
        this.stage_graph_text(key, "latest-worker.py".into(), cx);
        let current = this.begin_path_request(PANEL, key);
        this.finish_graph_path_request(
            old,
            (revision, generation, "new-worker.py"),
            Err::<_, &str>("obsolete failure"),
            cx,
        );
        assert_eq!(this.choosing_path, Some(current));
        assert_eq!(this.text(key, cx), "latest-worker.py");
        assert!(!this.graph_editor.field_errors.contains_key(&key));

        let generation = this.graph_editor.draft_stamps[&key].generation;
        this.finish_graph_path_request(
            current,
            (revision, generation, "latest-worker.py"),
            Err::<_, &str>("current failure"),
            cx,
        );
        assert!(this.choosing_path.is_none());
        assert_eq!(this.graph_editor.field_errors[&key], "current failure");
    });
}

#[gpui::test]
async fn replacing_node_outputs_retires_invalid_targets_without_losing_valid_connections(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, processing, handle) = fixture(cx);
    processing.update(cx, |this, cx| {
        this.graph_connect(GraphPort { node: 3, port: 1 }, true, cx);
        assert_eq!(this.graph_editor.target_port, 1);
        this.graph_editor.highlight_connection = Some(GraphPort { node: 2, port: 0 });
    });
    replace_backend_node(
        &runtime,
        GraphNodeKind::Speech {
            config: Default::default(),
        },
    );
    processing.update(cx, |this, cx| {
        this.reconcile(this.context.snapshot(), cx);
        assert_eq!(this.graph_editor.selected, Some(3));
        assert_eq!(this.graph_editor.target_port, 0);
        assert!(this.graph_editor.connecting.is_none());
        assert_eq!(
            this.graph_editor.highlight_connection,
            Some(GraphPort { node: 2, port: 0 }),
        );
        this.graph_connect(GraphPort { node: 2, port: 0 }, false, cx);
        assert!(this.graph_editor.pending.is_none());
        this.graph_connect(GraphPort { node: 3, port: 0 }, true, cx);
    });
    replace_backend_node(
        &runtime,
        GraphNodeKind::Speech {
            config: rivu_format::config::NeuralConfig {
                threads: 2,
                ..Default::default()
            },
        },
    );
    let revision = runtime.handle.config_snapshot().processing_graph.revision;
    let ack = futures::executor::block_on(runtime.handle.request_command(
        Command::ProcessingGraphEdit {
            expected_revision: revision,
            edit: Box::new(GraphEdit::Disconnect {
                to: GraphPort { node: 2, port: 0 },
            }),
        },
    ));
    assert!(ack.is_success(), "{:?}", ack.error());
    processing.update(cx, |this, cx| {
        this.reconcile(this.context.snapshot(), cx);
        assert!(this.graph_editor.highlight_connection.is_none());
        assert_eq!(
            this.graph_editor.connecting,
            Some(GraphPort { node: 3, port: 0 }),
        );
        this.graph_connect(GraphPort { node: 2, port: 0 }, false, cx);
    });
    wait_for_commands(cx, &processing, handle).await;
    assert!(
        runtime
            .handle
            .config_snapshot()
            .processing_graph
            .edges
            .iter()
            .any(|edge| {
                edge.from == GraphPort { node: 3, port: 0 }
                    && edge.to == GraphPort { node: 2, port: 0 }
            })
    );
}

#[gpui::test]
async fn replacing_node_kind_drops_obsolete_drafts_before_new_edits(cx: &mut TestAppContext) {
    let (_directory, runtime, processing, handle) = fixture(cx);
    processing.update(cx, |this, cx| this.graph_select(3, cx));
    for (kind, threads) in [
        (
            GraphNodeKind::Speech {
                config: rivu_format::config::NeuralConfig {
                    threads: 2,
                    ..Default::default()
                },
            },
            2,
        ),
        (
            GraphNodeKind::Separate {
                config: rivu_format::config::NeuralConfig {
                    threads: 3,
                    ..Default::default()
                },
            },
            3,
        ),
    ] {
        processing.update(cx, |this, cx| {
            let key = *this
                .fields
                .keys()
                .find(|key| {
                    matches!(
                        key,
                        FieldKey::Graph(NodeField {
                            node: 3,
                            field: GraphField::Neural(NeuralField::Threads),
                            ..
                        })
                    )
                })
                .unwrap();
            this.stage_graph_text(key, "8".into(), cx);
        });
        let revision = runtime.handle.config_snapshot().processing_graph.revision;
        let ack = futures::executor::block_on(runtime.handle.request_command(
            Command::ProcessingGraphEdit {
                expected_revision: revision,
                edit: Box::new(GraphEdit::Replace { id: 3, kind }),
            },
        ));
        assert!(ack.is_success(), "{:?}", ack.error());
        processing.update(cx, |this, cx| {
            this.reconcile(this.context.snapshot(), cx);
            let key = *this
                .fields
                .keys()
                .find(|key| {
                    matches!(
                        key,
                        FieldKey::Graph(NodeField {
                            node: 3,
                            field: GraphField::Neural(NeuralField::Threads),
                            ..
                        })
                    )
                })
                .unwrap();
            assert_eq!(this.fields[&key].input.read(cx).text(), threads.to_string());
            assert!(!this.fields[&key].dirty);
            this.stage_graph_text(key, "4".into(), cx);
            this.apply_graph_field(key, cx);
        });
        wait_for_commands(cx, &processing, handle).await;
        let snapshot = runtime.handle.config_snapshot();
        let node = snapshot.processing_graph.node(3).unwrap();
        let (GraphNodeKind::Speech { config } | GraphNodeKind::Separate { config }) = &node.kind
        else {
            panic!("neural node");
        };
        assert_eq!(config.threads, 4);
    }
}

#[gpui::test]
async fn clicking_nodes_moves_keyboard_ownership_and_delete_respects_source_protection(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, processing, handle) = fixture(cx);
    let original = runtime.handle.config_snapshot().processing_graph.clone();
    let output = node_point(&processing, 2, cx);
    press(cx, handle, output);
    release(cx, handle, output);
    cx.update_window(handle, |root, window, cx| {
        let root = root.downcast::<GraphWindow>().unwrap();
        assert!(!root.read(cx).input.read(cx).is_focused(window));
    })
    .unwrap();
    // A different card must replace the previous card's keyboard target.
    let source = node_point(&processing, 1, cx);
    press(cx, handle, source);
    release(cx, handle, source);
    key(cx, handle, "delete");
    wait_for_commands(cx, &processing, handle).await;
    assert_eq!(runtime.handle.config_snapshot().processing_graph, original);
    press(cx, handle, output);
    release(cx, handle, output);
    key(cx, handle, "delete");
    wait_for_commands(cx, &processing, handle).await;
    let graph = &runtime.handle.config_snapshot().processing_graph;
    assert_eq!(graph.nodes.iter().map(|n| n.id).collect::<Vec<_>>(), [1, 3]);
    assert!(graph.edges.is_empty());
    assert_eq!(graph.revision, 1);
    key(cx, handle, "ctrl-z");
    wait_for_commands(cx, &processing, handle).await;
    let restored = &runtime.handle.config_snapshot().processing_graph;
    assert_eq!(restored.nodes, original.nodes);
    assert_eq!(restored.edges, original.edges);
    key(cx, handle, "ctrl-y");
    wait_for_commands(cx, &processing, handle).await;
    assert_eq!(
        runtime
            .handle
            .config_snapshot()
            .processing_graph
            .nodes
            .iter()
            .map(|n| n.id)
            .collect::<Vec<_>>(),
        [1, 3]
    );
    key(cx, handle, "ctrl-z");
    wait_for_commands(cx, &processing, handle).await;
    press(cx, handle, output);
    release(cx, handle, output);
    key(cx, handle, "ctrl-d");
    wait_for_commands(cx, &processing, handle).await;
    processing.read_with(cx, |this, _| {
        assert_eq!(this.graph_editor.selected, Some(4))
    });
    assert!(
        runtime
            .handle
            .config_snapshot()
            .processing_graph
            .nodes
            .iter()
            .any(|n| n.id == 4)
    );
    key(cx, handle, "delete");
    wait_for_commands(cx, &processing, handle).await;
    let after_duplicate_delete = &runtime.handle.config_snapshot().processing_graph;
    assert_eq!(after_duplicate_delete.nodes, original.nodes);
    assert_eq!(after_duplicate_delete.edges, original.edges);
}

#[gpui::test]
async fn port_press_keeps_drag_idle_and_escape_preserves_the_selected_output(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, processing, handle) = fixture(cx);
    let original = runtime.handle.config_snapshot().processing_graph.clone();
    let port = node_point(&processing, 3, cx)
        + point(px(NODE_WIDTH - 92.), px(HEADER + PORT_ROW * 1.5 - 16.));
    press(cx, handle, port);
    processing.read_with(cx, |this, _| assert!(this.graph_editor.pointer.is_none()));
    release(cx, handle, port);
    processing.read_with(cx, |this, _| {
        assert_eq!(
            this.graph_editor.connecting,
            Some(GraphPort { node: 3, port: 1 })
        );
        assert_eq!(this.graph_editor.target_port, 1);
    });
    key(cx, handle, "escape");
    processing.read_with(cx, |this, _| {
        assert_eq!(this.graph_editor.selected, Some(3));
        assert!(this.graph_editor.connecting.is_none());
        assert_eq!(this.graph_editor.target_port, 1);
    });
    assert_eq!(runtime.handle.config_snapshot().processing_graph, original);
    // An input port also owns selection, even without a pending connection.
    let input = node_point(&processing, 2, cx) + point(px(-68.), px(HEADER + PORT_ROW * 0.5 - 16.));
    press(cx, handle, input);
    processing.read_with(cx, |this, _| assert!(this.graph_editor.pointer.is_none()));
    release(cx, handle, input);
    processing.read_with(cx, |this, _| {
        assert_eq!(this.graph_editor.selected, Some(2))
    });
    let output = node_point(&processing, 2, cx)
        + point(px(NODE_WIDTH - 92.), px(HEADER + PORT_ROW * 0.5 - 16.));
    let free_input =
        node_point(&processing, 3, cx) + point(px(-68.), px(HEADER + PORT_ROW * 0.5 - 16.));
    press(cx, handle, output);
    release(cx, handle, output);
    press(cx, handle, free_input);
    release(cx, handle, free_input);
    wait_for_commands(cx, &processing, handle).await;
    let graph = &runtime.handle.config_snapshot().processing_graph;
    assert_eq!(graph.nodes, original.nodes);
    assert_eq!(
        graph.edges,
        [
            rivu_format::config::processing_graph::GraphEdge {
                from: GraphPort { node: 1, port: 0 },
                to: GraphPort { node: 2, port: 0 },
            },
            rivu_format::config::processing_graph::GraphEdge {
                from: GraphPort { node: 2, port: 0 },
                to: GraphPort { node: 3, port: 0 },
            },
        ]
    );
    processing.read_with(cx, |this, _| {
        assert_eq!(this.graph_editor.selected, Some(3))
    });
}
struct WorkbenchWindow(Entity<AudioProcessing>);

impl Render for WorkbenchWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.0
            .update(cx, |this, cx| this.render_panel(PANEL, window, cx))
    }
}

#[gpui::test]
fn master_switch_queues_relative_intents_independently_of_eq(cx: &mut TestAppContext) {
    cx.update(Input::init);
    let (_directory, _runtime, processing) = owner_fixture(cx);
    processing.update(cx, |this, _| this.command_active = true);
    let window = cx.open_window(size(px(900.), px(700.)), {
        let processing = processing.clone();
        move |_, _| WorkbenchWindow(processing)
    });
    let handle = window.into();
    for (eq_enabled, bypassed) in [(false, false), (true, false), (false, true), (true, true)] {
        processing.update(cx, |this, cx| {
            let config = Arc::make_mut(&mut Rc::make_mut(&mut this.state).system.config);
            config.equalizer.enabled = eq_enabled;
            config.processing_bypassed = bypassed;
            cx.notify();
        });
        draw(cx, handle);
        let position = gpui::VisualTestContext::from_window(handle, cx)
            .debug_bounds("processing-bypass-7")
            .unwrap()
            .center();
        for _ in 0..2 {
            press(cx, handle, position);
            release(cx, handle, position);
        }
        processing.update(cx, |this, _| {
            assert_eq!(this.commands.len(), 2);
            for queued in this.commands.drain(..) {
                assert!(matches!(
                    queued.command,
                    Command::ToggleProcessing {
                        target: ProcessingToggle::Bypass
                    }
                ));
            }
            assert_eq!(this.state.system.config.processing_bypassed, bypassed);
            assert_eq!(this.state.system.config.equalizer.enabled, eq_enabled);
            this.pending = 0;
        });
    }
}

#[gpui::test]
fn effect_switches_queue_relative_intents_from_one_projection(cx: &mut TestAppContext) {
    cx.update(Input::init);
    let (_directory, _runtime, processing, _) = fixture(cx);
    processing.update(cx, |this, _| {
        this.command_active = true;
        let config = Arc::make_mut(&mut Rc::make_mut(&mut this.state).system.config);
        config.denoise.hum.enabled = false;
        config.denoise.impulse.enabled = false;
        config.neural.speech_post_filter = false;
    });
    let window = cx.open_window(size(px(1000.), px(1400.)), {
        let processing = processing.clone();
        move |_, _| WorkbenchWindow(processing)
    });
    let handle = window.into();
    for (page, selector, target) in [
        (
            Page::Restoration,
            "restoration-enable-processing-hum-7",
            ProcessingToggle::Hum,
        ),
        (
            Page::Restoration,
            "restoration-enable-processing-impulse-7",
            ProcessingToggle::Impulse,
        ),
        (
            Page::Speech,
            "speech-post-filter",
            ProcessingToggle::SpeechPostFilter,
        ),
    ] {
        processing.update(cx, |this, cx| {
            this.page = page;
            cx.notify();
        });
        draw(cx, handle);
        let position = gpui::VisualTestContext::from_window(handle, cx)
            .debug_bounds(selector)
            .unwrap()
            .center();
        for _ in 0..2 {
            press(cx, handle, position);
            release(cx, handle, position);
        }
        processing.update(cx, |this, _| {
            assert_eq!(this.commands.len(), 2);
            for queued in this.commands.drain(..) {
                assert!(matches!(queued.command,
                    Command::ToggleProcessing { target: actual } if actual == target));
            }
            assert!(!this.state.system.config.denoise.hum.enabled);
            assert!(!this.state.system.config.denoise.impulse.enabled);
            assert!(!this.state.system.config.neural.speech_post_filter);
            this.pending = 0;
        });
    }
}

#[gpui::test]
fn mode_and_device_choices_preserve_queued_return_to_published_selection(cx: &mut TestAppContext) {
    cx.update(Input::init);
    let (_directory, _runtime, processing, _) = fixture(cx);
    processing.update(cx, |this, _| {
        // Hold dispatch so every click sees the same published configuration.
        this.command_active = true;
        this.speech_advanced = true;
        this.separation_advanced = true;
        let config = Arc::make_mut(&mut Rc::make_mut(&mut this.state).system.config);
        DenoiseField::Mode
            .apply(&mut config.denoise, "off")
            .unwrap();
        NeuralField::Device
            .apply(&mut config.neural, "cpu")
            .unwrap();
    });
    let window = cx.open_window(size(px(1000.), px(1400.)), {
        let processing = processing.clone();
        move |_, _| WorkbenchWindow(processing)
    });
    let handle = window.into();
    let mode_choices = [
        ("off", "denoise-mode-off"),
        ("stationary", "denoise-mode-stationary"),
        ("off", "denoise-mode-off"),
    ];
    let device_choices = [
        ("cpu", "neural-device-cpu"),
        ("cuda", "neural-device-cuda"),
        ("cpu", "neural-device-cpu"),
    ];
    for (page, choices) in [
        (Page::Restoration, mode_choices),
        (Page::Speech, device_choices),
        (Page::Separation, device_choices),
    ] {
        processing.update(cx, |this, cx| {
            this.page = page;
            cx.notify();
        });
        draw(cx, handle);
        for (_, selector) in choices {
            let position = gpui::VisualTestContext::from_window(handle, cx)
                .debug_bounds(selector)
                .unwrap()
                .center();
            press(cx, handle, position);
            release(cx, handle, position);
        }
        processing.update(cx, |this, _| {
            assert_eq!(this.commands.len(), 3, "every absolute selection is queued");
            for (queued, (choice, _)) in this.commands.drain(..).zip(choices) {
                match queued.command {
                    Command::DenoiseEdit { patch } if page == Page::Restoration => {
                        assert_eq!(patch.mode, DenoiseField::Mode.patch(choice).unwrap().mode);
                    }
                    Command::NeuralEdit { patch } if page != Page::Restoration => {
                        assert_eq!(
                            patch.device,
                            NeuralField::Device.patch(choice).unwrap().device
                        );
                    }
                    command => panic!("unexpected selection command: {command:?}"),
                }
            }
            assert_eq!(
                DenoiseField::Mode.text(&this.state.system.config.denoise),
                "off"
            );
            assert_eq!(
                NeuralField::Device.text(&this.state.system.config.neural),
                "cpu"
            );
            this.pending = 0;
        });
    }
}

#[gpui::test]
fn bypass_blocks_auditions_but_keeps_calculation_and_export(cx: &mut TestAppContext) {
    cx.update(Input::init);
    let (_directory, _runtime, processing, _) = fixture(cx);
    processing.update(cx, |this, cx| {
        this.command_active = true;
        let state = Rc::make_mut(&mut this.state);
        Arc::make_mut(&mut state.system.config).processing_bypassed = true;
        state.current_track = Some(Arc::new(rivu_protocol::test_support::artwork_track(
            "source.wav".into(),
        )));
        this.graph_editor.selected = Some(1);
        this.graph_editor.mode = GraphExecutionMode::Auto;
        this.graph_run_target(false, cx);
        assert!(this.commands.is_empty());
        assert_eq!(
            this.error.as_deref(),
            Some(this.context.i18n.text("processing-audition-bypassed"))
        );
        this.send(
            Command::ProcessingGraphAudition {
                id: 1,
                node: GraphPort { node: 1, port: 0 },
            },
            cx,
        );
        this.audition(1, AuditionMode::Denoised, cx);
        assert!(this.commands.is_empty());

        this.graph_run_target(true, cx);
        assert!(matches!(
            this.commands.pop_front().unwrap().command,
            Command::ProcessingGraphRun {
                mode: GraphExecutionMode::Auto,
                ..
            }
        ));
        this.pending = 0;
        this.graph_editor.mode = GraphExecutionMode::Offline;
        this.graph_run_target(false, cx);
        assert!(matches!(
            this.commands.pop_front().unwrap().command,
            Command::ProcessingGraphRun {
                mode: GraphExecutionMode::Offline,
                ..
            }
        ));
        this.pending = 0;
        this.send(
            Command::AudioExport {
                request: rivu_protocol::model::AudioExportRequest {
                    source: rivu_protocol::model::AudioExportSource::Frozen {
                        id: 1,
                        target: GraphPort { node: 1, port: 0 },
                    },
                    path: "/new.wav".into(),
                    encoding: Default::default(),
                    monitor_eq: None,
                },
            },
            cx,
        );
        assert!(matches!(
            this.commands.pop_front().unwrap().command,
            Command::AudioExport { .. }
        ));
    });
}

#[gpui::test]
fn retained_results_keep_actions_and_export_focus_across_terminal_phases(cx: &mut TestAppContext) {
    cx.update(Input::init);
    let (_directory, _runtime, processing, _) = fixture(cx);
    processing.update(cx, |this, cx| {
        this.reconcile_graph(cx);
        let config = &this.state.system.config;
        let task = rivu_protocol::model::ProcessingTaskStatus {
            id: 1,
            track_id: 1,
            operation: ProcessingOperation::Graph,
            phase: ProcessingPhase::Complete,
            completed: 1,
            total: Some(1),
            error: None,
            outputs: None,
            sample_rate: Some(48_000),
            channels: Some(2),
            frames: Some(48_000),
            model_id: None,
            model_sha256: None,
            source_path: "source.wav".into(),
            source_version: "source".into(),
            source_cue: None,
            settings: rivu_protocol::model::ProcessingSettings {
                denoise: config.denoise.clone(),
                neural: config.neural.clone(),
                profile: None,
                graph: Some(config.processing_graph.clone()),
                graph_target: None,
                graph_requested_mode: Some(GraphExecutionMode::Offline),
                graph_mode: Some(GraphExecutionMode::Offline),
                graph_boundary: None,
                audio_export: None,
            },
            graph_revision: Some(config.processing_graph.revision),
            graph_run_id: Some(1),
            graph_actions_available: true,
            graph_outputs: Vec::new(),
            graph_exported_path: None,
            graph_nodes: Vec::new(),
            graph_plan: None,
        };
        Rc::make_mut(&mut this.state).system.processing = Some(Arc::new(task));
        Rc::make_mut(&mut this.state).system.export_formats =
            Some(vec![rivu_protocol::model::AudioExportFormat::Wav]);
        this.page = Page::Results;
    });
    let window = cx.open_window(size(px(1200.), px(900.)), {
        let processing = processing.clone();
        move |_, _| WorkbenchWindow(processing)
    });
    let handle = window.into();
    draw(cx, handle);
    processing.update(cx, |this, cx| {
        let baseline = Rc::clone(&this.state);
        assert_eq!(this.results.graph_current, Some(true));

        let mut state = (*baseline).clone();
        let graph = &mut Arc::make_mut(&mut state.system.config).processing_graph;
        graph.nodes[0].position[0] += 20.0;
        this.reconcile(Rc::new(state.clone()), cx);
        this.graph_task_summary(7, cx);
        assert_eq!(this.results.graph_current, Some(true));

        Arc::make_mut(&mut state.system.config)
            .processing_graph
            .edges
            .clear();
        this.reconcile(Rc::new(state), cx);
        this.graph_task_summary(7, cx);
        assert_eq!(this.results.graph_current, Some(false));

        this.reconcile(baseline, cx);
    });
    draw(cx, handle);
    let position = gpui::VisualTestContext::from_window(handle, cx)
        .debug_bounds("graph-export-7-1-1-0")
        .unwrap()
        .center();
    press(cx, handle, position);
    release(cx, handle, position);
    let input = processing.read_with(cx, |this, _| {
        this.fields[&FieldKey::ExportPath].input.clone()
    });
    cx.update_window(handle, |_, window, cx| {
        input.read(cx).focus_handle(cx).focus(window, cx);
    })
    .unwrap();
    for key in ["o", "u", "t", ".", "w", "a", "v"] {
        cx.update_window(handle, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            assert!(input.read(cx).is_focused(window));
            window.dispatch_keystroke(Keystroke::parse(key).unwrap(), cx);
        })
        .unwrap();
        draw(cx, handle);
    }
    processing.read_with(cx, |this, cx| {
        assert_eq!(input.read(cx).text(), "out.wav");
        assert_eq!(
            this.fields[&FieldKey::ExportPath].input.read(cx).text(),
            "out.wav"
        );
    });
    processing.update(cx, |this, cx| {
        this.command_active = true;
        this.page = Page::Results;
        Arc::make_mut(&mut Rc::make_mut(&mut this.state).system.config).processing_bypassed = true;
        cx.notify();
    });
    draw(cx, handle);
    let position = gpui::VisualTestContext::from_window(handle, cx)
        .debug_bounds("graph-audition-7-1-1-0")
        .unwrap()
        .center();
    press(cx, handle, position);
    release(cx, handle, position);
    processing.read_with(cx, |this, _| {
        assert!(this.commands.is_empty());
        assert!(
            this.error.is_none(),
            "disabled native action never reaches the command guard"
        );
    });
    let position = gpui::VisualTestContext::from_window(handle, cx)
        .debug_bounds("graph-export-7-1-1-0")
        .unwrap()
        .center();
    press(cx, handle, position);
    release(cx, handle, position);
    processing.update(cx, |this, cx| {
        assert!(this.page == Page::Export);
        assert!(
            this.commands.is_empty(),
            "shortcut only opens the export draft"
        );
        assert!(matches!(
            this.export_request(cx).unwrap().source,
            rivu_protocol::model::AudioExportSource::Frozen {
                id: 1,
                target: GraphPort { node: 1, port: 0 }
            }
        ));
        Arc::make_mut(&mut Rc::make_mut(&mut this.state).system.config).processing_bypassed = false;
        cx.notify();
    });
    let mut input = processing.read_with(cx, |this, _| {
        this.fields[&FieldKey::ExportPath].input.clone()
    });
    cx.update_window(handle, |_, window, cx| {
        input.read(cx).focus_handle(cx).focus(window, cx);
    })
    .unwrap();
    // Cancellation and audition/export failure change the receipt, not the frozen graph.
    for phase in [ProcessingPhase::Cancelled, ProcessingPhase::Failed] {
        processing.update(cx, |this, _| {
            let task = Arc::make_mut(
                Rc::make_mut(&mut this.state)
                    .system
                    .processing
                    .as_mut()
                    .unwrap(),
            );
            task.phase = phase;
            task.id = 2; // An export receipt operates on source run #1.
            assert_eq!(super::super::results::graph_action_run(task), Some(1));
        });
        cx.update_window(handle, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            assert!(input.read(cx).is_focused(window));
        })
        .unwrap();
        processing.update(cx, |this, cx| {
            assert!(matches!(
                this.export_request(cx).unwrap().source,
                rivu_protocol::model::AudioExportSource::Frozen { id: 1, .. }
            ));
            this.page = Page::Results;
            cx.notify();
        });
        draw(cx, handle);
        for (present, absent) in [
            ("graph-audition-7-1-1-0", "graph-audition-7-2-1-0"),
            ("graph-export-7-1-1-0", "graph-export-7-2-1-0"),
        ] {
            assert!(
                gpui::VisualTestContext::from_window(handle, cx)
                    .debug_bounds(present)
                    .is_some()
            );
            assert!(
                gpui::VisualTestContext::from_window(handle, cx)
                    .debug_bounds(absent)
                    .is_none()
            );
        }
        processing.update(cx, |this, cx| {
            this.page = Page::Export;
            cx.notify();
        });
        draw(cx, handle);
        input = processing.read_with(cx, |this, _| {
            this.fields[&FieldKey::ExportPath].input.clone()
        });
        cx.update_window(handle, |_, window, cx| {
            input.read(cx).focus_handle(cx).focus(window, cx);
        })
        .unwrap();
    }
    // Leaving Export retires its input; lost frozen resources remove Results actions.
    processing.update(cx, |this, _| {
        Arc::make_mut(
            Rc::make_mut(&mut this.state)
                .system
                .processing
                .as_mut()
                .unwrap(),
        )
        .graph_actions_available = false;
        this.page = Page::Results;
    });
    cx.update_window(handle, |_, window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
        assert!(!input.read(cx).is_focused(window));
    })
    .unwrap();
    assert!(
        gpui::VisualTestContext::from_window(handle, cx)
            .debug_bounds("graph-audition-7-1-1-0")
            .is_none()
    );

    // Independent stem actions also follow owner-published outputs, not terminal phase.
    for phase in [ProcessingPhase::Cancelled, ProcessingPhase::Failed] {
        processing.update(cx, |this, _| {
            let task = Arc::make_mut(
                Rc::make_mut(&mut this.state)
                    .system
                    .processing
                    .as_mut()
                    .unwrap(),
            );
            task.operation = ProcessingOperation::Separate;
            task.phase = phase;
            task.graph_run_id = None;
            task.outputs = Some(rivu_protocol::model::ProcessingOutputs {
                denoised: false,
                vocals: true,
                accompaniment: true,
            });
        });
        cx.update_window(handle, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        })
        .unwrap();
        for label in [
            "processing-audition-7-Original",
            "processing-audition-7-Vocals",
            "processing-audition-7-Accompaniment",
            "processing-audition-7-Mix",
        ] {
            assert!(
                gpui::VisualTestContext::from_window(handle, cx)
                    .debug_bounds(label)
                    .is_some()
            );
        }
        assert!(
            gpui::VisualTestContext::from_window(handle, cx)
                .debug_bounds("processing-audition-7-Denoised")
                .is_none()
        );
    }
    processing.update(cx, |this, _| {
        Arc::make_mut(
            Rc::make_mut(&mut this.state)
                .system
                .processing
                .as_mut()
                .unwrap(),
        )
        .outputs = None;
    });
    cx.update_window(handle, |_, window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
    })
    .unwrap();
    assert!(
        gpui::VisualTestContext::from_window(handle, cx)
            .debug_bounds("processing-audition-7-Vocals")
            .is_none()
    );
}
