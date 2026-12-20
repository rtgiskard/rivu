use super::*;
use crate::test_support::CoreRuntime;
use core::prelude::v1::test;
use gpui::InputEvent as _;

const PANEL: u64 = 7;

#[derive(Clone, Copy)]
enum ControlTransition {
    Hide,
    Replace,
}

struct ControlsWindow {
    owner: Entity<AudioProcessing>,
    zoom_focus: FocusHandle,
    resize_focus: FocusHandle,
    inspector: bool,
    canvas: bool,
    before_key: Rc<Cell<Option<ControlTransition>>>,
}

impl Render for ControlsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.owner.update(cx, |this, cx| {
            if self.inspector {
                return this.graph_inspector(PANEL, window, cx);
            }
            let before_key = self.before_key.clone();
            column()
                .size_full()
                .capture_key_down(cx.listener(move |this, _: &KeyDownEvent, _, _| {
                    match before_key.take() {
                        Some(ControlTransition::Hide) => {
                            this.retain_workbench_controls(&Default::default(), false);
                        }
                        Some(ControlTransition::Replace) => {
                            this.graph_editor.workbench = WorkbenchPanel {
                                panel: Some(PANEL),
                                wide: true,
                                ..Default::default()
                            };
                        }
                        None => {}
                    }
                }))
                .child(
                    this.graph_zoom_slider(PANEL, cx)
                        .track_focus(&self.zoom_focus),
                )
                .child(
                    this.inspector_resize_handle(PANEL, cx)
                        .h(px(80.))
                        .track_focus(&self.resize_focus),
                )
                .when(self.canvas, |view| {
                    view.child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .child(this.routing_canvas(PANEL, window, cx)),
                    )
                })
        })
    }
}

fn fixture(
    cx: &mut TestAppContext,
    inspector: bool,
) -> (
    tempfile::TempDir,
    CoreRuntime,
    Entity<AudioProcessing>,
    AnyWindowHandle,
    FocusHandle,
    FocusHandle,
) {
    cx.executor().allow_parking();
    cx.update(Input::init);
    let mut config = crate::gui::audio_processing::test_support::config();
    for id in [3, 4] {
        config.processing_graph.nodes.push(GraphNode {
            id,
            position: [360., 240.],
            kind: GraphNodeKind::Separate {
                config: Default::default(),
            },
        });
    }
    config.processing_graph.next_id = 5;
    let (directory, runtime, owner) = crate::gui::audio_processing::test_support::owner(cx, config);
    owner.update(cx, |this, cx| {
        this.graph_select(3, cx);
        this.graph_editor.workbench.wide = true;
        this.graph_editor.workbench.panel = Some(PANEL);
        this.command_active = true;
    });
    let zoom_focus = cx.update(|cx| cx.focus_handle());
    let resize_focus = cx.update(|cx| cx.focus_handle());
    let window = cx.open_window(size(px(900.), px(1200.)), {
        let owner = owner.clone();
        let zoom_focus = zoom_focus.clone();
        let resize_focus = resize_focus.clone();
        move |_, _| ControlsWindow {
            owner,
            zoom_focus,
            resize_focus,
            inspector,
            canvas: false,
            before_key: Default::default(),
        }
    });
    let handle = window.into();
    draw(cx, handle);
    (directory, runtime, owner, handle, zoom_focus, resize_focus)
}

fn draw(cx: &mut TestAppContext, handle: AnyWindowHandle) {
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
    })
    .unwrap();
}

/// Isolate the real trigger so no ancestor hover hint can mask its behavior.
struct FftTrigger(Entity<AudioProcessing>);

impl Render for FftTrigger {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.0.update(cx, |this, cx| {
            div().child(this.workbench_dropdown(PANEL, WorkbenchMenu::Fft, "1024".into(), cx))
        })
    }
}

#[gpui::test]
fn fft_trigger_exposes_the_constraint_as_hover_help_and_description(cx: &mut TestAppContext) {
    const CONSTRAINT: &str = "power of two, 256…8192";
    cx.executor().allow_parking();
    let (_directory, _runtime, owner) = crate::gui::audio_processing::test_support::owner(
        cx,
        crate::gui::audio_processing::test_support::config(),
    );
    let seen = Rc::new(std::cell::RefCell::new(Vec::new()));
    let _subscription = cx.update(|cx| {
        let seen = seen.clone();
        cx.observe_new::<rivu_ui::ButtonTooltip>(move |tooltip, _, _| {
            seen.borrow_mut().push(tooltip.text.clone());
        })
    });
    let window = cx.add_window(|_, _| FftTrigger(owner.clone()));
    let handle = window.into();
    draw(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        let bounds = owner.read(cx).graph_editor.workbench.menu_bounds.get();
        let position = bounds[WorkbenchMenu::Fft as usize].unwrap().center();
        owner.update(cx, |this, cx| {
            let trigger = this.workbench_dropdown(PANEL, WorkbenchMenu::Fft, "1024".into(), cx);
            let mut node = gpui::accesskit::Node::new(trigger.a11y_role().unwrap());
            trigger.write_a11y_info(&mut node);
            assert_eq!(node.role(), Role::ComboBox);
            assert_eq!(node.label(), Some("FFT size"));
            assert_eq!(node.value(), Some("1024"));
            assert_eq!(node.description(), Some(CONSTRAINT));
        });
        window.dispatch_event(
            MouseMoveEvent {
                position,
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
    })
    .unwrap();
    cx.run_until_parked();
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    let seen = seen.borrow();
    assert!(!seen.is_empty());
    assert!(seen.iter().all(|text| text.as_ref() == CONSTRAINT));
}

#[gpui::test]
fn fit_extreme_origin_renders_scaled_cards_and_preserves_pan_and_node_drag_contracts(
    cx: &mut TestAppContext,
) {
    let (_directory, _runtime, owner, handle, _, _) = fixture(cx, false);
    cx.update_window(handle, |root, _, cx| {
        root.downcast::<ControlsWindow>()
            .unwrap()
            .update(cx, |this, cx| {
                this.canvas = true;
                cx.notify();
            });
    })
    .unwrap();
    draw(cx, handle);
    owner.update(cx, |this, cx| {
        let graph =
            &mut Arc::make_mut(&mut Rc::make_mut(&mut this.state).system.config).processing_graph;
        for node in &mut graph.nodes {
            node.position = [f32::MAX, f32::MAX];
        }
        graph.validate().unwrap();
        this.command_active = false;
        this.graph_fit(None, cx);
    });
    let draw_card = |cx: &mut TestAppContext| {
        draw(cx, handle);
        VisualTestContext::from_window(handle, cx)
            .debug_bounds("graph-card-7-4")
            .unwrap()
    };
    let fitted = draw_card(cx);
    assert!((f32::from(fitted.size.width) - NODE_WIDTH).abs() < 0.1);
    owner.update(cx, |this, cx| {
        let anchor = this
            .graph_editor
            .view
            .screen([f64::from(f32::MAX); 2], [0.; 2])
            .map(|v| v as f32);
        this.graph_zoom_to(1.2, anchor, cx);
    });
    let zoomed = draw_card(cx);
    assert!((f32::from(zoomed.size.width) - NODE_WIDTH * 1.2).abs() < 0.1);
    assert!((f32::from(zoomed.origin.x - fitted.origin.x)).abs() < 0.1);
    assert!((f32::from(zoomed.origin.y - fitted.origin.y)).abs() < 0.1);
    let start = zoomed.origin + point(px(16.), px(16.));
    let end = start + point(px(48.), px(-24.));
    let release = |window: &mut Window, cx: &mut gpui::App, button, position| {
        window.dispatch_event(
            MouseUpEvent {
                button,
                position,
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
    };
    cx.update_window(handle, |_, window, cx| {
        owner.update(cx, |this, cx| {
            let down = MouseDownEvent {
                button: MouseButton::Middle,
                position: start,
                ..Default::default()
            };
            this.graph_start_pointer(PANEL, None, &down, window, cx);
            this.graph_move_pointer(end, window, cx);
            let before = this
                .graph_editor
                .view
                .screen([f64::from(f32::MAX); 2], [0.; 2]);
            let preview = this.graph_view().screen([f64::from(f32::MAX); 2], [0.; 2]);
            assert_eq!(preview, [before[0] + 48., before[1] - 24.]);
        });
        release(window, cx, MouseButton::Middle, end);
    })
    .unwrap();
    let panned = draw_card(cx);
    assert!((f32::from(panned.origin.x - zoomed.origin.x) - 48.).abs() < 0.1);
    assert!((f32::from(panned.origin.y - zoomed.origin.y) + 24.).abs() < 0.1);
    owner.read_with(cx, |this, _| assert!(this.graph_editor.pointer.is_none()));
    let target = end + point(px(32.), px(24.));
    cx.update_window(handle, |_, window, cx| {
        owner.update(cx, |this, cx| {
            let down = MouseDownEvent {
                button: MouseButton::Left,
                position: end,
                ..Default::default()
            };
            this.graph_start_pointer(PANEL, Some(4), &down, window, cx);
            this.graph_move_pointer(target, window, cx);
            assert_eq!(
                this.graph_editor.pointer.as_ref().unwrap().preview,
                [f64::from(f32::MAX); 2]
            );
        });
        release(window, cx, MouseButton::Left, target);
    })
    .unwrap();
    owner.read_with(cx, |this, _| {
        assert!(this.graph_editor.pointer.is_none());
        assert!(this.graph_editor.pending.is_none());
        assert_eq!(
            this.state
                .system
                .config
                .processing_graph
                .node(4)
                .unwrap()
                .position,
            [f32::MAX; 2]
        );
    });
}

fn dispatch_key(window: &mut Window, cx: &mut App, key: &str) {
    let keystroke = Keystroke::parse(key).unwrap();
    window.dispatch_event(
        KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        }
        .to_platform_input(),
        cx,
    );
    window.dispatch_event(KeyUpEvent { keystroke }.to_platform_input(), cx);
}

fn repeat_key(window: &mut Window, cx: &mut App, key: &str) {
    for _ in 0..80 {
        dispatch_key(window, cx, key);
    }
}

fn click(window: &mut Window, cx: &mut App, position: Point<Pixels>) {
    test_support::press_left(window, cx, position);
    test_support::release_left(window, cx, position);
}

struct WorkspaceWindow(Entity<AudioProcessing>);

impl Render for WorkspaceWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.0
            .update(cx, |this, cx| this.graph_workspace(PANEL, window, cx))
    }
}

#[gpui::test]
fn double_click_opens_node_settings_and_narrow_layout_can_return(cx: &mut TestAppContext) {
    let (_directory, _runtime, owner, _, _, _) = fixture(cx, false);
    let handle = cx
        .open_window(size(px(900.), px(1200.)), |_, _| {
            WorkspaceWindow(owner.clone())
        })
        .into();
    for wide in [false, true] {
        owner.update(cx, |this, cx| {
            this.command_active = false;
            this.graph_select(3, cx);
            let state = &mut this.graph_editor.workbench;
            state.wide = wide;
            state.inspector_open = false;
            state.parameters = false;
        });
        draw(cx, handle);
        let bounds = |cx: &mut TestAppContext, selector| {
            VisualTestContext::from_window(handle, cx).debug_bounds(selector)
        };
        assert_eq!(bounds(cx, "workbench-back-7").is_some(), !wide);
        let port = bounds(cx, "graph-port-7-4-false-0").unwrap();
        let position = point(port.center().x, port.origin.y - px(2.));
        let port = point(port.center().x, port.origin.y + px(2.));
        let source = bounds(cx, "graph-card-7-1").unwrap().origin + point(px(16.), px(16.));
        for (start, count, drag, selected, opens) in [
            (source, 1, false, 1, false),
            (position, 2, false, 4, false),
            (port, 1, false, 4, false),
            (position, 2, false, 4, false),
            (position, 1, true, 4, false),
            (position, 2, false, 4, false),
            (position, 1, false, 4, false),
            (position, 2, false, 4, true),
        ] {
            cx.update_window(handle, |_, window, cx| {
                window.dispatch_event(
                    MouseDownEvent {
                        button: MouseButton::Left,
                        position: start,
                        click_count: count,
                        ..Default::default()
                    }
                    .to_platform_input(),
                    cx,
                );
                if drag {
                    window.dispatch_event(
                        MouseMoveEvent {
                            position: start + point(px(16.), px(0.)),
                            pressed_button: Some(MouseButton::Left),
                            ..Default::default()
                        }
                        .to_platform_input(),
                        cx,
                    );
                }
                window.dispatch_event(
                    MouseUpEvent {
                        button: MouseButton::Left,
                        position: start + point(px(if drag { 0. } else { 1. }), px(0.)),
                        click_count: count,
                        ..Default::default()
                    }
                    .to_platform_input(),
                    cx,
                );
                assert_eq!(owner.read(cx).graph_editor.selected, Some(selected));
                assert!(!owner.read(cx).graph_busy());
            })
            .unwrap();
            draw(cx, handle);
            assert_eq!(bounds(cx, "graph-delete-7").is_some(), opens);
        }
        assert_eq!(bounds(cx, "graph-card-7-4").is_some(), wide);
        if !wide {
            let back = bounds(cx, "workbench-back-7").unwrap().center();
            cx.update_window(handle, |_, window, cx| click(window, cx, back))
                .unwrap();
            draw(cx, handle);
            assert!(bounds(cx, "graph-card-7-4").is_some());
            assert!(bounds(cx, "graph-delete-7").is_none());
        }
    }
}

#[gpui::test]
fn zoom_and_inspector_keys_preserve_ranges_without_a_source_format(cx: &mut TestAppContext) {
    let (_directory, _runtime, owner, handle, zoom_focus, resize_focus) = fixture(cx, false);
    owner.read_with(cx, |this, _| {
        assert!(this.state.current_track().is_none());
        assert!(this.state.playback.duration.is_none());
    });
    cx.update_window(handle, |_, window, cx| {
        window.focus(&zoom_focus, cx);
        repeat_key(window, cx, "right");
        assert_eq!(owner.read(cx).graph_editor.view.zoom, 2.);
        dispatch_key(window, cx, "home");
        repeat_key(window, cx, "left");
        assert_eq!(owner.read(cx).graph_editor.view.zoom, 0.35);
        window.focus(&resize_focus, cx);
        repeat_key(window, cx, "left");
        assert_eq!(owner.read(cx).graph_editor.workbench.inspector_width, 42.);
        repeat_key(window, cx, "right");
        dispatch_key(window, cx, "ctrl-left");
        assert_eq!(owner.read(cx).graph_editor.workbench.inspector_width, 16.);
    })
    .unwrap();
}

#[gpui::test]
fn old_zoom_and_resize_callbacks_cannot_edit_hidden_or_replaced_panels(cx: &mut TestAppContext) {
    let (_directory, _runtime, owner, handle, zoom_focus, resize_focus) = fixture(cx, false);
    // GPUI redraws dirty windows before keyboard dispatch. Invalidate in capture,
    // after that redraw but before the real, now-stale control listener bubbles.
    for transition in [ControlTransition::Hide, ControlTransition::Replace] {
        for (focus, key) in [(&zoom_focus, "end"), (&resize_focus, "left")] {
            cx.update_window(handle, |root, window, cx| {
                let root = root.downcast::<ControlsWindow>().unwrap();
                let before_key = root.read(cx).before_key.clone();
                before_key.set(Some(transition));
                window.focus(focus, cx);
                dispatch_key(window, cx, key);
                assert!(before_key.get().is_none());
                owner.read_with(cx, |this, _| {
                    assert_eq!(this.graph_editor.view.zoom, 1.);
                    assert_eq!(this.graph_editor.workbench.inspector_width, 25.);
                });
            })
            .unwrap();
        }
    }
    draw(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        window.focus(&resize_focus, cx);
        dispatch_key(window, cx, "left");
        assert_eq!(owner.read(cx).graph_editor.workbench.inspector_width, 26.);
        window.focus(&zoom_focus, cx);
        dispatch_key(window, cx, "end");
        assert_eq!(owner.read(cx).graph_editor.view.zoom, 2.);
    })
    .unwrap();
}

#[gpui::test]
fn stale_inspector_delete_cannot_remove_the_new_selection(cx: &mut TestAppContext) {
    let (_directory, _runtime, owner, handle, _, _) = fixture(cx, true);
    let position = delete_position(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        owner.update(cx, |this, cx| this.graph_select(4, cx));
        click(window, cx, position);
        assert!(owner.read(cx).commands.is_empty());
    })
    .unwrap();
    draw(cx, handle);
    click_window(cx, handle, position);
    owner.read_with(cx, |this, _| {
        assert!(matches!(
            &this.commands.front().unwrap().command,
            Command::ProcessingGraphEdit { edit, .. } if matches!(edit.as_ref(), GraphEdit::Remove { id: 4 })
        ));
    });
}

fn delete_position(cx: &mut TestAppContext, handle: AnyWindowHandle) -> Point<Pixels> {
    VisualTestContext::from_window(handle, cx)
        .debug_bounds("graph-delete-7")
        .unwrap()
        .center()
}

fn click_window(cx: &mut TestAppContext, handle: AnyWindowHandle, position: Point<Pixels>) {
    cx.update_window(handle, |_, window, cx| click(window, cx, position))
        .unwrap();
}

#[gpui::test]
fn stale_inspector_delete_cannot_remove_a_replaced_node_kind(cx: &mut TestAppContext) {
    let (_directory, runtime, owner, handle, _, _) = fixture(cx, true);
    let position = delete_position(cx, handle);
    let revision = runtime.handle.config_snapshot().processing_graph.revision;
    let response = futures::executor::block_on(runtime.handle.request_command(
        Command::ProcessingGraphEdit {
            expected_revision: revision,
            edit: Box::new(GraphEdit::Replace {
                id: 3,
                kind: GraphNodeKind::Output,
            }),
        },
    ));
    assert!(response.is_success());
    click_window(cx, handle, position);
    assert!(owner.read_with(cx, |this, _| this.commands.is_empty()));
    assert!(matches!(
        runtime
            .handle
            .config_snapshot()
            .processing_graph
            .node(3)
            .unwrap()
            .kind,
        GraphNodeKind::Output
    ));
}

#[test]
fn fit_keeps_distant_nodes_inside_canvas_and_focuses_only_requested_nodes() {
    let mut graph = ProcessingGraph::default();
    graph.nodes[0].position = [-4000., -1500.];
    graph.nodes[1].position = [8000., 3500.];
    let size = [640., 320.];
    let view = fitted_view(&graph, size, None).unwrap();
    for node in &graph.nodes {
        let [left, top] = view.screen(node.position.map(f64::from), [0.; 2]);
        assert!(left >= 0. && top >= 0.);
        assert!(left + f64::from(NODE_WIDTH) * view.zoom <= f64::from(size[0]));
        assert!(top + f64::from(node_height(&node.kind)) * view.zoom <= f64::from(size[1]));
    }
    let id = graph.nodes[0].id;
    let view = fitted_view(&graph, size, Some((id, id))).unwrap();
    let center = view.screen(
        graph.nodes[0].position.map(f64::from),
        [f64::from(NODE_WIDTH) * 0.5, 0.],
    )[0];
    assert!((center - f64::from(size[0]) * 0.5).abs() < 0.01);
    assert!(fitted_view(&graph, [40., 40.], None).is_none());
}

#[test]
fn fit_coincident_extreme_nodes_preserves_card_and_port_geometry_after_zoom() {
    let mut graph = ProcessingGraph::default();
    for node in &mut graph.nodes {
        node.position = [f32::MAX, -f32::MAX];
    }
    graph.validate().unwrap();
    let size = [640., 320.];
    let mut view = fitted_view(&graph, size, None).unwrap();
    assert_eq!(view.zoom, 1.);
    let position = graph.nodes[0].position.map(f64::from);
    let height = graph
        .nodes
        .iter()
        .map(|node| node_height(&node.kind))
        .fold(0., f32::max);
    let local_center = [f64::from(NODE_WIDTH) * 0.5, f64::from(height) * 0.5];
    let anchor = [320., 160.];
    assert_eq!(view.screen(position, local_center), anchor);
    view.zoom_to(1.2, anchor);
    assert_eq!(view.screen(position, local_center), anchor);
    let left = view.screen(position, [0.; 2]);
    let port = view.screen(
        position,
        [f64::from(NODE_WIDTH), f64::from(HEADER + PORT_ROW * 0.5)],
    );
    assert!((left[0] - (320. - f64::from(NODE_WIDTH) * 0.6)).abs() < 1e-10);
    assert!((port[0] - left[0] - f64::from(NODE_WIDTH) * 1.2).abs() < 1e-10);
    assert!((port[1] - left[1] - f64::from(HEADER + PORT_ROW * 0.5) * 1.2).abs() < 1e-10);
    assert_eq!(
        view.placement(anchor, local_center),
        graph.nodes[0].position
    );
    // A sub-ULP drag must preview the same f32 position it can persist.
    assert_eq!(view.dragged(position, [32., -24.]), position);
}

#[test]
fn fit_extreme_span_supports_relative_zoom_drag_and_absolute_anchor_zoom() {
    let mut graph = ProcessingGraph::default();
    graph.nodes[0].position = [-f32::MAX, -f32::MAX];
    graph.nodes[1].position = [f32::MAX, f32::MAX];
    graph.validate().unwrap();
    let size = [640., 320.];
    let mut view = fitted_view(&graph, size, None).unwrap();
    assert!(view.zoom > 0. && view.zoom < 0.35);
    for node in &graph.nodes {
        let screen = view.screen(node.position.map(f64::from), [0.; 2]);
        for axis in 0..2 {
            assert!((0. ..=f64::from(size[axis])).contains(&screen[axis]));
        }
    }
    let position = graph.nodes[1].position.map(f64::from);
    let anchor = view.screen(position, [0.; 2]);
    let fit_zoom = view.zoom;
    view.zoom_to(fit_zoom * 1.2, anchor);
    assert!((view.zoom / fit_zoom - 1.2).abs() < 1e-12);
    assert_eq!(view.screen(position, [0.; 2]), anchor);
    let dragged = view.dragged(position, [-32., -24.]);
    let screen = view.screen(dragged, [0.; 2]);
    assert!((screen[0] - anchor[0] + 32.).abs() < 0.001);
    assert!((screen[1] - anchor[1] + 24.).abs() < 0.001);
    graph.nodes[1].position = graph_stored_position(dragged);
    graph.validate().unwrap();
    view.zoom_to(1.2, anchor);
    assert_eq!(view.screen(position, [0.; 2]), anchor);
    let edge = view.screen(position, [f64::from(NODE_WIDTH), f64::from(HEADER)]);
    assert!((edge[0] - anchor[0] - f64::from(NODE_WIDTH) * 1.2).abs() < 1e-10);
    assert!((edge[1] - anchor[1] - f64::from(HEADER) * 1.2).abs() < 1e-10);
}

#[test]
fn ordinary_zoom_keeps_anchor_and_add_placement_in_world_coordinates() {
    let mut view = GraphView {
        origin: [2000., -1500.],
        ..GraphView::default()
    };
    let position = [1234., 512.];
    let anchor = [250., 160.];
    let before = view.screen(position, [0.; 2]);
    view.zoom_to(1.2, anchor);
    let after = view.screen(position, [0.; 2]);
    for axis in 0..2 {
        assert!((after[axis] - (anchor[axis] + (before[axis] - anchor[axis]) * 1.2)).abs() < 1e-10);
    }
    let local = [f64::from(NODE_WIDTH) * 0.5, 38.];
    let placed = view.placement(anchor, local).map(f64::from);
    let center = view.screen(placed, local);
    assert!((center[0] - anchor[0]).abs() < 0.001);
    assert!((center[1] - anchor[1]).abs() < 0.001);
    let dragged = view.dragged(position, [48., -24.]);
    assert_eq!(dragged, [1274., 492.]);
}

#[test]
fn edge_clipping_preserves_visible_cubic_and_extreme_cross_canvas_segments() {
    let clip = [[0., 0.], [640., 320.]];
    let ordinary = [[20., 40.], [80., 40.], [160., 100.], [220., 100.]];
    let mut segments = Vec::new();
    clipped_graph_curve(ordinary, clip, &mut |curve| segments.push(curve));
    assert_eq!(segments, [ordinary]);
    segments.clear();
    let extent = f64::from(f32::MAX) * 2.;
    clipped_graph_curve(
        [
            [-extent, 160.],
            [-extent * 0.5, 160.],
            [extent * 0.5, 160.],
            [extent, 160.],
        ],
        clip,
        &mut |curve| segments.push(curve),
    );
    assert!(!segments.is_empty());
    assert!(segments.first().unwrap()[0][0] <= 0.25);
    assert!(segments.last().unwrap()[3][0] >= 639.75);
    for curve in segments {
        for point in curve {
            assert!((0. ..=640.).contains(&point[0]));
            assert_eq!(point[1], 160.);
        }
    }
}

#[gpui::test]
fn selecting_another_node_retires_native_edits_and_preedit_without_losing_drafts(
    cx: &mut TestAppContext,
) {
    use gpui::EntityInputHandler as _;

    let (_directory, _runtime, owner, handle, _, _) = fixture(cx, true);
    let key = owner.read_with(cx, |this, _| {
        FieldKey::Graph(NodeField::new(
            this.state.system.config.processing_graph.node(3).unwrap(),
            GraphField::Neural(NeuralField::Threads),
        ))
    });
    let old = owner.read_with(cx, |this, _| this.fields[&key].input.clone());
    cx.update_window(handle, |_, window, cx| {
        old.update(cx, |input, cx| {
            input.focus_and_select_all(window, cx);
            input.replace_text_in_range(None, "2", window, cx);
        });
    })
    .unwrap();
    draw(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        old.update(cx, |input, cx| {
            input.replace_and_mark_text_in_range(None, "临", None, window, cx);
            assert!(input.is_composing());
        });
    })
    .unwrap();
    draw(cx, handle);

    // Selection invalidates native authority before the next frame is drawn.
    owner.update(cx, |this, cx| this.graph_select(4, cx));
    cx.update_window(handle, |_, window, cx| {
        old.update(cx, |input, cx| {
            input.replace_text_in_range(None, "99", window, cx);
            input.replace_and_mark_text_in_range(None, "迟到", None, window, cx);
            assert_eq!(input.text(), "2");
            assert!(!input.is_composing());
        });
    })
    .unwrap();
    draw(cx, handle);
    owner.read_with(cx, |this, cx| {
        assert!(this.fields[&key].dirty);
        assert_eq!(this.text(key, cx), "2");
    });

    owner.update(cx, |this, cx| this.graph_select(3, cx));
    draw(cx, handle);
    let current = owner.read_with(cx, |this, _| this.fields[&key].input.clone());
    cx.update_window(handle, |_, window, cx| {
        old.update(cx, |input, cx| {
            input.replace_text_in_range(None, "88", window, cx);
        });
        current.update(cx, |input, cx| {
            assert_eq!(input.text(), "2");
            assert!(!input.is_composing());
            input.focus_and_select_all(window, cx);
            input.replace_text_in_range(None, "6", window, cx);
        });
    })
    .unwrap();
    draw(cx, handle);
    owner.read_with(cx, |this, cx| assert_eq!(this.text(key, cx), "6"));
}
