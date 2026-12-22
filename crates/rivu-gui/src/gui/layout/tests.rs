use super::*;
use serde_json::{Value, json};

#[test]
fn lyrics_are_opt_in_and_can_be_docked_twice() {
    for template in [
        LayoutTemplate::Default,
        LayoutTemplate::Album,
        LayoutTemplate::Visual,
    ] {
        let layout = template.layout();
        assert!(layout.panels().iter().all(|panel| panel.kind != "lyrics"));
    }
    let mut layout = empty();
    let first = layout.add("lyrics", None);
    let (layout, second) = layout
        .with_docked_panel("lyrics", Some(group(&layout, first)), Edge::Right, None)
        .unwrap();
    assert_ne!(first, second);
    assert_eq!(
        layout
            .active_panels()
            .iter()
            .filter(|panel| panel.kind == "lyrics")
            .count(),
        2
    );
    layout.validate().unwrap();
}

#[test]
fn processing_reuses_activation_but_rejects_new_docking_without_mutation() {
    let mut layout = empty();
    let processing = layout.add("audio_processing", None);
    let other = layout.add("audio_visualizer", None);
    let target = group(&layout, other);
    let before = layout.clone();
    for edge in [
        Edge::Center,
        Edge::Left,
        Edge::Top,
        Edge::Right,
        Edge::Bottom,
    ] {
        for destination in [Some(target), Some(u64::MAX), None] {
            assert!(
                layout
                    .with_docked_panel("audio_processing", destination, edge, Some(0))
                    .is_none()
            );
            assert_eq!(layout, before);
        }
    }
    assert_eq!(layout.add("audio_processing", Some(u64::MAX)), processing);
    assert_eq!(layout.next_id, before.next_id);
    assert!(layout.is_panel_active(processing));
    assert_eq!(layout.panels().len(), 2);
    assert_ne!(layout.add("audio_visualizer", None), other);
    assert!(layout.move_panel(processing, target, Edge::Right, None));
    layout.validate().unwrap();
    assert!(layout.remove(processing));
    let target = group(&layout, other);
    let (replacement, id) = layout
        .with_docked_panel("audio_processing", Some(target), Edge::Center, None)
        .unwrap();
    assert_ne!(id, processing);
    replacement.validate().unwrap();
}

#[test]
fn loading_processing_duplicates_keeps_first_and_normalizes_each_named_layout() {
    let root = json!({
        "type":"split", "axis":"horizontal", "boundaries":[0.4], "children":[
            {"type":"tabs", "active":2, "panels":[
                {"kind":"audio_processing", "show_tab_bar":false},
                {"kind":"audio_visualizer", "style":"bars", "reference_lines":true, "labels":false},
                {"kind":"audio_processing"}
            ]},
            {"type":"split", "axis":"vertical", "children":[
                {"type":"tabs", "panels":[{"kind":"audio_processing"}]},
                {"type":"tabs", "active":1, "panels":[{"kind":"custom"}, {"kind":"custom"}]}
            ]}
        ]
    });
    let value = json!({"active":"Work", "layouts":{
        "Work":{"root":root.clone()}, "Other":{"root":root}
    }});
    let mut loaded = decoded(value).unwrap();
    let expected = json!({
        "type":"split", "axis":"horizontal", "boundaries":[0.4], "children":[
            {"type":"tabs", "active":1, "panels":[
                {"kind":"audio_processing", "show_tab_bar":false},
                {"kind":"audio_visualizer", "style":"bars", "reference_lines":true, "labels":false, "oscilloscope_overlay_channels":false}
            ]},
            {"type":"tabs", "active":1, "panels":[{"kind":"custom"}, {"kind":"custom"}]}
        ]
    });
    for name in ["Work", "Other"] {
        assert_eq!(encoded(&loaded)["layouts"][name]["root"], expected);
    }
    let saved = encoded(&loaded);
    assert_eq!(encoded(&decoded(saved.clone()).unwrap()), saved);
    loaded.duplicate("Copy").unwrap();
    let processing = loaded.current().panels()[0].id;
    assert_eq!(
        loaded.current_mut().add("audio_processing", None),
        processing
    );
    assert!(loaded.current_mut().remove(processing));
    loaded.select("Work").unwrap();
    assert!(loaded.current().contains_panel(processing));
    loaded.validate().unwrap();
}

fn persisted_fixture() -> LayoutSet {
    let artwork = artwork_options(rivu_format::config::ArtworkStyle::Plain);
    decoded(one_layout(json!({
        "type":"split", "axis":"horizontal", "boundaries":[0.4],
        "children":[
            {"type":"tabs", "active":1, "panels":[
                {"kind":"audio_visualizer", "style":"bars", "reference_lines":true, "labels":false},
                {"kind":"artwork", "artwork":artwork}
            ]},
            {"type":"tabs", "panels":[{"kind":"library"}]}
        ]
    })))
    .unwrap()
}

#[test]
fn omitted_visualizer_overlay_defaults_separate_and_rejects_incomplete_options() {
    let value = one_layout(json!({
        "type": "tabs", "panels": [{
            "kind": "audio_visualizer", "style": "oscilloscope", "reference_lines": true, "labels": true
        }]
    }));
    let layout = decoded(value).unwrap();
    assert!(
        !layout.current().panels()[0]
            .audio_visualizer
            .unwrap()
            .oscilloscope_overlay_channels
    );
    for panel in [
        json!({"kind": "library", "oscilloscope_overlay_channels": true}),
        json!({"kind": "audio_visualizer", "oscilloscope_overlay_channels": false}),
        json!({"kind": "audio_visualizer", "style": "oscilloscope", "reference_lines": true, "oscilloscope_overlay_channels": true}),
    ] {
        assert!(decoded(one_layout(json!({"type": "tabs", "panels": [panel]}))).is_err());
    }
}

#[test]
fn persisted_equality_ignores_runtime_identity_and_edit_state() {
    fn reidentify(node: &mut Node) {
        match node {
            Node::Split { id, children, .. } => {
                *id += 100;
                for child in children {
                    reidentify(child);
                }
            }
            Node::Tabs { id, panels, active } => {
                *id += 100;
                *active += 100;
                for panel in panels {
                    panel.id += 100;
                }
            }
        }
    }
    let original = persisted_fixture();
    let mut independent = persisted_fixture();
    reidentify(independent.current_mut().root.as_mut().unwrap());
    independent.current_mut().next_id += 1000;
    independent.current_mut().locked = !original.current().locked;
    assert_ne!(original, independent);
    assert!(original.persisted_eq(&independent));
    assert!(independent.persisted_eq(&original));
    assert!(original.persisted_eq(&original.clone()));
}

#[test]
fn persisted_equality_detects_each_file_content_change() {
    let original = persisted_fixture();
    let value = encoded(&original);
    let root = "/layouts/Work/root";
    let changes = [
        (format!("{root}/axis"), json!("vertical")),
        (format!("{root}/boundaries/0"), json!(0.6)),
        (format!("{root}/boundaries"), json!([])),
        (format!("{root}/children/0/active"), json!(0)),
        (format!("{root}/children/1/panels/0/kind"), json!("custom")),
        (format!("{root}/children/0/panels/1/show_tab_bar"), json!(false)),
        (format!("{root}/children/0/panels/0/style"), json!("rings")),
        (format!("{root}/children/0/panels/0/reference_lines"), json!(false)),
        (format!("{root}/children/0/panels/0/labels"), json!(true)),
        (format!("{root}/children/0/panels/0/oscilloscope_overlay_channels"), json!(true)),
        (format!("{root}/children/0/panels/1/artwork/period_seconds"), json!(value["layouts"]["Work"]["root"]["children"][0]["panels"][1]["artwork"]["period_seconds"].as_f64().unwrap() + 1.0)),
        (format!("{root}/children/0/panels/1/artwork/style"), json!("vinyl")),
        (root.to_owned(), Value::Null),
    ];
    for (path, replacement) in changes {
        let mut changed = value.clone();
        // The tab-bar flag is omitted when true.
        if path.ends_with("/show_tab_bar") {
            changed["layouts"]["Work"]["root"]["children"][0]["panels"][1]["show_tab_bar"] =
                replacement;
        } else {
            *changed.pointer_mut(&path).unwrap() = replacement;
        }
        let changed = decoded(changed).unwrap();
        assert!(!original.persisted_eq(&changed), "{path}");
        assert!(!changed.persisted_eq(&original), "{path}");
    }
    let artwork_path = format!("{root}/children/0/panels/1/artwork");
    for (field, first, second) in [
        ("mode", "static", "rotating"),
        ("direction", "clockwise", "counterclockwise"),
    ] {
        let path = format!("{artwork_path}/{field}");
        let mut changed = value.clone();
        let replacement = if changed.pointer(&path).unwrap() == first {
            second
        } else {
            first
        };
        *changed.pointer_mut(&path).unwrap() = json!(replacement);
        assert!(
            !original.persisted_eq(&decoded(changed).unwrap()),
            "{field}"
        );
    }
    for (panel_index, fields) in [
        (
            0,
            &[
                "style",
                "reference_lines",
                "labels",
                "oscilloscope_overlay_channels",
            ][..],
        ),
        (1, &["artwork"][..]),
    ] {
        let mut changed = value.clone();
        let panel = changed["layouts"]["Work"]["root"]["children"][0]["panels"][panel_index]
            .as_object_mut()
            .unwrap();
        for field in fields {
            panel.remove(*field);
        }
        assert!(!original.persisted_eq(&decoded(changed).unwrap()));
    }
    for path in [
        format!("{root}/children"),
        format!("{root}/children/0/panels"),
    ] {
        let mut changed = value.clone();
        changed
            .pointer_mut(&path)
            .unwrap()
            .as_array_mut()
            .unwrap()
            .swap(0, 1);
        assert!(!original.persisted_eq(&decoded(changed).unwrap()), "{path}");
    }
    let mut renamed = original.clone();
    renamed.rename("Renamed").unwrap();
    assert!(!original.persisted_eq(&renamed));
    let mut selected = original.clone();
    selected.duplicate("Other").unwrap();
    let mut other_selection = selected.clone();
    other_selection.select("Work").unwrap();
    assert!(!selected.persisted_eq(&other_selection));
    assert!(!original.persisted_eq(&selected));
}

fn empty() -> Layout {
    Layout {
        root: None,
        next_id: 1,
        locked: false,
    }
}

fn single_layout_set() -> LayoutSet {
    LayoutSet {
        active: "Default".into(),
        layouts: Arc::new(BTreeMap::from([("Default".into(), Arc::new(empty()))])),
    }
}

fn tabs(id: u64, kind: &str) -> Node {
    Node::Tabs {
        id,
        panels: vec![Panel {
            id: id + 1,
            kind: kind.into(),
            show_tab_bar: true,
            audio_visualizer: None,
            artwork: None,
        }],
        active: id + 1,
    }
}

fn horizontal_layout(next_id: u64, kinds: &[&str], boundaries: &[f64]) -> Layout {
    let children = kinds
        .iter()
        .enumerate()
        .map(|(i, kind)| tabs(2 + 2 * i as u64, kind))
        .collect();
    Layout {
        next_id,
        locked: false,
        root: Some(split(1, Axis::Horizontal, children, boundaries)),
    }
}

fn split(id: u64, axis: Axis, children: Vec<Node>, boundaries: &[f64]) -> Node {
    Node::Split {
        id,
        axis,
        children,
        boundaries: boundaries.to_vec(),
    }
}

fn group(layout: &Layout, panel: u64) -> u64 {
    layout
        .root
        .as_ref()
        .unwrap()
        .panel_group(panel)
        .unwrap()
        .id()
}

fn boundaries(layout: &Layout) -> &[f64] {
    let Some(Node::Split { boundaries, .. }) = &layout.root else {
        panic!("expected split");
    };
    boundaries
}

fn assert_proportions(layout: &Layout, expected: &[u32]) {
    let Some(Node::Split {
        children,
        boundaries,
        ..
    }) = &layout.root
    else {
        panic!("expected split");
    };
    assert_eq!(children.len(), expected.len());
    let total: u32 = expected.iter().sum();
    for (index, &expected) in expected.iter().enumerate() {
        let actual = boundary_at(boundaries, children.len(), index + 1)
            - boundary_at(boundaries, children.len(), index);
        assert!((actual - f64::from(expected) / f64::from(total)).abs() < 1e-14);
    }
}

fn nested_layout(depth: usize) -> Layout {
    let mut node = tabs(1, "destination");
    for level in 0..depth {
        let id = 3 + 3 * level as u64;
        node = Node::Split {
            id,
            axis: if level % 2 == 0 {
                Axis::Horizontal
            } else {
                Axis::Vertical
            },
            children: vec![node, tabs(id + 1, "side")],
            boundaries: Vec::new(),
        };
    }
    Layout {
        root: Some(node),
        next_id: 3 + 3 * depth as u64,
        locked: false,
    }
}

fn split_depth(node: &Node) -> usize {
    match node {
        Node::Tabs { .. } => 0,
        Node::Split { children, .. } => 1 + children.iter().map(split_depth).max().unwrap(),
    }
}

fn encoded(set: &LayoutSet) -> Value {
    serde_json::to_value(serialized::View::from(set)).unwrap()
}

fn decoded(value: Value) -> Result<LayoutSet> {
    serde_json::from_value::<serialized::Input>(value)?.into_set()
}

fn one_layout(root: Value) -> Value {
    json!({"active":"Work", "layouts":{"Work":{"root":root}}})
}

#[test]
fn reopening_layouts_resets_edit_mode_to_locked() {
    let mut set = LayoutSet::default();
    set.current_mut().locked = false;
    let value = encoded(&set);
    assert!(value["layouts"]["Default"].get("locked").is_none());
    let reopened = decoded(value).unwrap();
    assert!(reopened.current().locked);
}

#[test]
fn save_snapshots_isolate_edited_trees_and_named_operations() {
    let mut set = LayoutSet::default();
    set.current_mut().locked = false;
    let snapshot = set.clone();
    let previous = encoded(&snapshot);
    set.duplicate("Work").unwrap();
    set.current_mut().add("custom", None);
    set.rename("Music").unwrap();
    set.remove("Default").unwrap();
    assert_eq!(encoded(&snapshot), previous);
    assert_eq!(snapshot.active_name(), "Default");
    let mut reopened = snapshot.clone();
    reopened.reset_edit_mode();
    assert!(reopened.current().locked);
    assert!(!snapshot.current().locked);
    assert_eq!(encoded(&reopened), previous);
}

fn wire_tabs(kind: &str) -> Value {
    json!({"type":"tabs", "panels":[{"kind":kind}]})
}

#[test]
fn panel_queries_preserve_tree_order_and_active_tab_visibility() {
    let mut layout = empty();
    let albums = layout.add("albums", None);
    let library = layout.add("library", None);
    let queue = layout.add("queue", None);
    assert!(layout.move_panel(queue, group(&layout, albums), Edge::Right, None));
    let root = layout.root.as_ref().unwrap();
    assert_eq!(
        root.find_panel(&|panel| panel.kind == "albums")
            .map(|panel| panel.id),
        Some(albums)
    );
    assert!(!layout.is_panel_active(albums));
    let mut active = Vec::new();
    root.visit_panels(true, &mut |panel| active.push(panel.id));
    assert_eq!(active, vec![library, queue]);
    let mut all = Vec::new();
    root.visit_panels(false, &mut |panel| all.push(panel.id));
    assert_eq!(all, vec![albums, library, queue]);

    assert!(layout.activate(albums));
    assert!(layout.is_panel_active(albums));
    assert!(layout.remove(albums));
    assert!(
        layout
            .root
            .as_ref()
            .unwrap()
            .find_panel(&|panel| panel.kind == "albums")
            .is_none()
    );
    assert!(!layout.is_panel_active(albums));
}

#[test]
fn same_axis_docking_adds_siblings_without_resizing_other_regions() {
    let mut layout = empty();
    let first = layout.add("first", None);
    let second = layout.add("second", None);
    assert!(layout.move_panel(second, group(&layout, first), Edge::Right, None));
    let split = layout.root.as_ref().unwrap().id();
    assert!(layout.set_boundary(split, 0, 0.75));
    let third = layout.add("third", Some(group(&layout, second)));
    assert!(layout.move_panel(third, group(&layout, second), Edge::Left, None));
    assert_proportions(&layout, &[6, 1, 1]);
    let fourth = layout.add("fourth", Some(group(&layout, third)));
    assert!(layout.move_panel(fourth, group(&layout, third), Edge::Top, None));
    assert_proportions(&layout, &[6, 1, 1]);
    assert_eq!(
        layout
            .panels()
            .iter()
            .map(|panel| panel.id)
            .collect::<Vec<_>>(),
        vec![first, fourth, third, second]
    );
    let Some(Node::Split { children, .. }) = &layout.root else {
        unreachable!();
    };
    assert!(matches!(
        children[1],
        Node::Split {
            axis: Axis::Vertical,
            ..
        }
    ));
    layout.validate().unwrap();
}

#[test]
fn removal_collapses_and_affinely_flattens_without_quantization() {
    let mut layout = Layout {
        next_id: 100,
        locked: false,
        root: Some(split(
            1,
            Axis::Horizontal,
            vec![
                split(
                    2,
                    Axis::Vertical,
                    vec![
                        tabs(3, "remove"),
                        split(
                            5,
                            Axis::Horizontal,
                            vec![tabs(6, "left"), tabs(8, "middle")],
                            &[2.0 / 3.0],
                        ),
                    ],
                    &[],
                ),
                tabs(10, "right"),
            ],
            &[0.6],
        )),
    };
    layout.validate().unwrap();
    assert!(layout.remove(4));
    assert_proportions(&layout, &[2, 1, 2]);
    assert_eq!(boundaries(&layout)[1], 0.6);
    assert_eq!(layout.root.as_ref().unwrap().id(), 1);
    layout.validate().unwrap();
    assert!(layout.remove(7));
    assert_eq!(boundaries(&layout), &[0.6]);
    assert!(layout.remove(9));
    assert_eq!(layout.root.as_ref().unwrap().id(), 10);
    assert!(layout.remove(11));
    assert!(layout.root.is_none());
    let replacement = layout.add("replacement", None);
    assert_eq!(layout.active_panels()[0].id, replacement);
    layout.validate().unwrap();
}

#[test]
fn deletion_gives_span_to_following_or_preceding_last_without_moving_other_boundaries() {
    let original = horizontal_layout(20, &["a", "b", "c", "d"], &[0.1, 0.3, 0.7]);
    for (panel, expected) in [
        (3, vec![0.3, 0.7]),
        (5, vec![0.1, 0.7]),
        (7, vec![0.1, 0.3]),
        (9, vec![0.1, 0.3]),
    ] {
        let mut layout = original.clone();
        assert!(layout.remove(panel));
        assert_eq!(boundaries(&layout), expected);
        assert_eq!(layout.next_id, original.next_id);
        layout.validate().unwrap();
    }
    let mut equal = horizontal_layout(8, &["a", "b", "c"], &[]);
    assert!(equal.remove(5));
    assert_eq!(boundaries(&equal), &[1.0 / 3.0]);
    equal.validate().unwrap();
}

#[test]
fn boundary_resize_is_absolute_and_rejected_edits_are_exact_noops() {
    let mut layout = horizontal_layout(20, &["a", "b", "c", "d"], &[0.1, 0.3, 0.7]);
    assert!(layout.set_boundary(1, 1, 0.25));
    assert_eq!(boundaries(&layout), &[0.1, 0.25, 0.7]);
    assert_eq!(layout.next_id, 20);
    let before = layout.clone();
    for fraction in [
        0.0,
        1.0,
        -0.1,
        1.1,
        0.1,
        0.7,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ] {
        assert!(!layout.set_boundary(1, 1, fraction));
        assert_eq!(layout, before);
    }
    for (split, index) in [(1, 3), (1, usize::MAX), (2, 0), (999, 0)] {
        assert!(!layout.set_boundary(split, index, 0.5));
        assert_eq!(layout, before);
    }
    assert!(layout.set_boundary(1, 0, f64::MIN_POSITIVE));
    assert_eq!(boundaries(&layout), &[f64::MIN_POSITIVE, 0.25, 0.7]);
    layout.validate().unwrap();
}

#[test]
fn tabs_reorder_transfer_and_preserve_instance_preferences() {
    let mut layout = empty();
    let a = layout.add("a", None);
    let b = layout.add("audio_visualizer", None);
    let c = layout.add("c", None);
    let options = AudioVisualizerOptions {
        style: AudioVisualizerStyle::Bars,
        reference_lines: true,
        labels: false,
        oscilloscope_overlay_channels: false,
    };
    assert!(layout.set_audio_visualizer_options(b, options));
    assert!(layout.set_tab_bar_visible(b, false));
    let source = group(&layout, a);
    assert!(layout.move_panel(b, source, Edge::Center, Some(0)));
    assert_eq!(
        layout
            .panels()
            .iter()
            .map(|panel| panel.id)
            .collect::<Vec<_>>(),
        vec![b, a, c]
    );
    assert_eq!(layout.active_panels()[0].id, b);
    assert!(layout.move_panel(c, source, Edge::Right, None));
    let destination = group(&layout, c);
    assert!(layout.move_panel(b, destination, Edge::Center, Some(999)));
    let Node::Tabs { panels, active, .. } =
        layout.root.as_ref().unwrap().find(destination).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(
        panels.iter().map(|panel| panel.id).collect::<Vec<_>>(),
        vec![c, b]
    );
    assert_eq!(*active, b);
    assert!(!panels[1].show_tab_bar);
    assert_eq!(panels[1].audio_visualizer, Some(options));
    assert!(layout.activate(c));
    layout.validate().unwrap();
}

#[test]
fn lone_self_drops_are_noops_and_invalid_targets_are_unchanged() {
    let mut layout = empty();
    let panel = layout.add("a", None);
    let target = group(&layout, panel);
    let before = layout.clone();
    for edge in [
        Edge::Left,
        Edge::Right,
        Edge::Top,
        Edge::Bottom,
        Edge::Center,
    ] {
        assert!(layout.move_panel(panel, target, edge, None));
        assert_eq!(layout, before);
    }
    assert!(!layout.move_panel(panel, 999, Edge::Right, None));
    assert!(!layout.move_panel(999, target, Edge::Center, None));
    assert!(!layout.remove(999));
    assert_eq!(layout, before);
    let other = layout.add("b", None);
    assert!(layout.move_panel(other, target, Edge::Right, None));
    let split = layout.root.as_ref().unwrap().id();
    let before = layout.clone();
    assert!(!layout.move_panel(panel, split, Edge::Center, None));
    assert_eq!(layout, before);
}

#[test]
fn ancestor_target_survives_removal_and_collapse() {
    for edge in [Edge::Right, Edge::Bottom] {
        let mut layout = empty();
        let a = layout.add("a", None);
        let b = layout.add("b", None);
        assert!(layout.move_panel(b, group(&layout, a), Edge::Right, None));
        let ancestor = layout.root.as_ref().unwrap().id();
        assert!(layout.move_panel(a, ancestor, edge, None));
        assert_eq!(
            layout
                .panels()
                .iter()
                .map(|panel| panel.id)
                .collect::<Vec<_>>(),
            vec![b, a]
        );
        assert_proportions(&layout, &[1, 1]);
        let Some(Node::Split { axis, .. }) = &layout.root else {
            unreachable!();
        };
        assert_eq!(*axis, edge.axis());
        layout.validate().unwrap();
    }
}

#[test]
fn split_container_drop_preserves_existing_region_proportions() {
    let mut layout = Layout {
        next_id: 30,
        locked: false,
        root: Some(split(
            1,
            Axis::Vertical,
            vec![
                tabs(2, "source"),
                split(
                    4,
                    Axis::Horizontal,
                    vec![tabs(5, "a"), tabs(7, "b")],
                    &[0.75],
                ),
            ],
            &[0.25],
        )),
    };
    assert!(layout.move_panel(3, 4, Edge::Right, None));
    assert_proportions(&layout, &[3, 1, 4]);
    assert_eq!(
        layout
            .panels()
            .iter()
            .map(|panel| panel.kind.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "b", "source"]
    );
    layout.validate().unwrap();
}

#[test]
fn depth_33_docking_rolls_back_and_same_axis_depth_32_docking_succeeds() {
    let mut layout = nested_layout(32);
    let source_group = 4 + 3 * 31;
    let source = layout.add("audio_visualizer", Some(source_group));
    layout.add("spare", Some(source_group));
    let destination = layout.add("audio_visualizer", Some(1));
    let options = AudioVisualizerOptions {
        style: AudioVisualizerStyle::Rings,
        reference_lines: false,
        labels: true,
        oscilloscope_overlay_channels: false,
    };
    assert!(layout.set_audio_visualizer_options(source, options));
    assert!(layout.set_tab_bar_visible(source, false));
    assert!(layout.set_audio_visualizer_options(destination, options));
    assert!(layout.activate(source));
    assert!(layout.activate(2));
    layout.validate().unwrap();
    let before = layout.clone();
    assert!(!layout.move_panel(source, 1, Edge::Bottom, None));
    assert_eq!(layout, before);
    assert!(layout.move_panel(source, 1, Edge::Right, None));
    assert_eq!(split_depth(layout.root.as_ref().unwrap()), 32);
    assert_eq!(layout.audio_visualizer_options(source), Some(options));
    assert!(
        !layout
            .panels()
            .iter()
            .find(|panel| panel.id == source)
            .unwrap()
            .show_tab_bar
    );
    let Node::Split { children, .. } = layout.root.as_ref().unwrap().find(3).unwrap() else {
        unreachable!();
    };
    assert_eq!(children.len(), 3);
    assert_eq!(children[0].id(), 1);
    let Node::Tabs { panels, active, .. } = &children[1] else {
        unreachable!();
    };
    assert_eq!(
        panels.iter().map(|panel| panel.id).collect::<Vec<_>>(),
        vec![source]
    );
    assert_eq!(*active, source);
    assert_eq!(children[2].id(), 4);
    layout.validate().unwrap();
}

#[test]
fn depth_32_persists_and_depth_33_is_rejected_without_replacing_saved_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("layout.json");
    let mut set = LayoutSet::default();
    *set.current_mut() = nested_layout(32);
    set.current().validate().unwrap();
    set.save(&path).unwrap();
    let reopened = LayoutSet::load(&path).unwrap();
    assert_eq!(split_depth(reopened.current().root.as_ref().unwrap()), 32);
    assert_eq!(encoded(&reopened), encoded(&set));
    let previous_bytes = fs::read(&path).unwrap();

    *set.current_mut() = nested_layout(33);
    assert!(set.current().validate().is_err());
    assert!(set.save(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), previous_bytes);
    let invalid_path = directory.path().join("too-deep.json");
    fs::write(&invalid_path, serde_json::to_vec(&encoded(&set)).unwrap()).unwrap();
    assert!(LayoutSet::load(&invalid_path).is_err());
}

#[test]
fn invalid_runtime_boundaries_never_replace_saved_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("layout.json");
    let mut set = LayoutSet::default();
    *set.current_mut() = horizontal_layout(8, &["a", "b", "c"], &[0.2, 0.7]);
    set.save(&path).unwrap();
    let previous = fs::read(&path).unwrap();
    for invalid in [
        vec![0.5],
        vec![0.0, 0.7],
        vec![0.2, 1.0],
        vec![0.5, 0.5],
        vec![0.8, 0.2],
        vec![f64::NAN, 0.7],
        vec![0.2, f64::INFINITY],
        vec![f64::NEG_INFINITY, 0.7],
    ] {
        let Some(Node::Split { boundaries, .. }) = &mut set.current_mut().root else {
            unreachable!();
        };
        *boundaries = invalid;
        assert!(set.save(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), previous);
    }
    assert_eq!(
        boundaries(LayoutSet::load(&path).unwrap().current()),
        &[0.2, 0.7]
    );
}

#[test]
fn more_than_1024_equal_siblings_persist_without_a_sibling_limit() {
    let count = 1025_u64;
    let layout = Layout {
        root: Some(Node::Split {
            id: 1,
            axis: Axis::Horizontal,
            boundaries: Vec::new(),
            children: (0..count)
                .map(|index| tabs(2 + 2 * index, "panel"))
                .collect(),
        }),
        next_id: 2 + 2 * count,
        locked: false,
    };
    layout.validate().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("wide.json");
    let mut set = LayoutSet::default();
    *set.current_mut() = layout;
    set.save(&path).unwrap();
    let reopened = LayoutSet::load(&path).unwrap();
    assert!(boundaries(reopened.current()).is_empty());
    assert_eq!(reopened.current().panels().len(), count as usize);
    assert_eq!(encoded(&reopened), encoded(&set));
}

#[test]
fn equal_boundaries_materialize_only_for_valid_edits() {
    let mut layout = horizontal_layout(20, &["a", "b", "c"], &[]);
    let before = layout.clone();
    assert!(!layout.set_boundary(1, 0, 2.0 / 3.0));
    assert_eq!(layout, before);
    assert!(layout.set_boundary(1, 0, 0.123456789012345));
    assert_eq!(boundaries(&layout), &[0.123456789012345, 2.0 / 3.0]);
    let mut set = LayoutSet::default();
    *set.current_mut() = layout;
    assert_eq!(encoded(&decoded(encoded(&set)).unwrap()), encoded(&set));
}

#[test]
fn unrepresentable_flattening_rejects_structural_edits_with_exact_rollback() {
    let upper = f64::from_bits(0.5_f64.to_bits() + 1);
    let mut docking = horizontal_layout(20, &["left", "target", "right"], &[0.5, upper]);
    let incoming = docking.add("incoming", Some(4));
    let before = docking.clone();
    assert!(!docking.move_panel(incoming, 4, Edge::Right, None));
    assert_eq!(docking, before);
    docking.validate().unwrap();

    let mut collapse = Layout {
        next_id: 20,
        locked: false,
        root: Some(split(
            1,
            Axis::Horizontal,
            vec![
                tabs(2, "left"),
                split(
                    4,
                    Axis::Vertical,
                    vec![
                        tabs(5, "remove"),
                        split(7, Axis::Horizontal, vec![tabs(8, "a"), tabs(10, "b")], &[]),
                    ],
                    &[],
                ),
                tabs(12, "right"),
            ],
            &[0.5, upper],
        )),
    };
    collapse.validate().unwrap();
    let before = collapse.clone();
    assert!(!collapse.remove(6));
    assert_eq!(collapse, before);
    assert!(!collapse.move_panel(6, 12, Edge::Center, None));
    assert_eq!(collapse, before);
}

#[test]
fn geometry_rounds_cumulative_content_and_covers_the_container() {
    for scale in [1.0, 1.25, 2.0] {
        for count in [2, 3, 7, 1025] {
            let length = 4107.0 / scale;
            let gutter = 2.0 / scale;
            let spans: Vec<_> = split_geometry(&[], count, length, gutter, scale).collect();
            let minimum = spans
                .iter()
                .map(|span| span.1)
                .fold(f64::INFINITY, f64::min);
            let maximum = spans.iter().map(|span| span.1).fold(0.0, f64::max);
            assert!((maximum - minimum) * scale <= 1.0 + 1e-10);
            assert_eq!(spans[0].0, 0.0);
            assert!((spans.last().unwrap().0 + spans.last().unwrap().1 - length).abs() < 1e-10);
            for pair in spans.windows(2) {
                assert!((pair[1].0 - pair[0].0 - pair[0].1 - gutter).abs() < 1e-10);
            }
        }
    }
    assert_eq!(split_geometry(&[], 0, 100.0, 5.0, 1.0).len(), 0);
}

#[test]
fn loading_does_not_restore_deleted_templates_or_replace_user_layouts() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("layout.json");
    let mut set = LayoutSet::default();
    set.current_mut().add("custom", None);
    let removed: Vec<_> = set
        .names()
        .filter(|name| *name != set.active_name())
        .map(str::to_owned)
        .collect();
    for name in &removed {
        set.remove(name).unwrap();
    }
    let expected = encoded(&set);
    set.save(&path).unwrap();
    let loaded = LayoutSet::load(&path).unwrap();
    assert_eq!(encoded(&loaded), expected);
    assert!(
        removed
            .iter()
            .all(|name| !loaded.names().any(|actual| actual == name))
    );
}

#[test]
fn named_layouts_have_distinct_ownership_and_atomic_name_operations() {
    let mut set = single_layout_set();
    let original = set.current().clone();
    set.duplicate("  Work  ").unwrap();
    assert_eq!(set.active_name(), "Work");
    let custom = set.current_mut().add("custom", None);
    set.current_mut().locked = true;
    set.select(" Default ").unwrap();
    assert_eq!(set.current(), &original);
    set.select("Work").unwrap();
    assert!(
        set.current()
            .panels()
            .iter()
            .any(|panel| panel.id == custom)
    );
    set.rename("  Music  ").unwrap();
    set.rename("Music").unwrap();
    assert_eq!(set.names().collect::<Vec<_>>(), vec!["Default", "Music"]);
    let before = encoded(&set);
    for invalid in ["", "  ", "Default"] {
        assert!(set.duplicate(invalid).is_err());
        assert!(set.rename(invalid).is_err());
        assert_eq!(encoded(&set), before);
    }
    assert!(set.select("missing").is_err());
    assert!(set.remove("Music").is_err());
    assert!(set.remove("missing").is_err());
    assert_eq!(encoded(&set), before);
    set.remove(" Default ").unwrap();
    assert_eq!(set.names().collect::<Vec<_>>(), vec!["Music"]);
    assert!(set.remove("Music").is_err());
}

#[test]
fn instance_preferences_roundtrip_flat_and_initialization_keeps_saved_choices() {
    let mut set = LayoutSet::default();
    *set.current_mut() = empty();
    let first = set.current_mut().add("audio_visualizer", None);
    let second = set.current_mut().add("audio_visualizer", None);
    let saved = AudioVisualizerOptions {
        style: AudioVisualizerStyle::Oscilloscope,
        reference_lines: false,
        labels: true,
        oscilloscope_overlay_channels: true,
    };
    let defaults = AudioVisualizerOptions {
        style: AudioVisualizerStyle::FractalFlow,
        reference_lines: true,
        labels: false,
        oscilloscope_overlay_channels: false,
    };
    assert!(set.current_mut().set_audio_visualizer_options(first, saved));
    assert!(set.current_mut().set_tab_bar_visible(first, false));
    let artwork = artwork_options(rivu_format::config::ArtworkStyle::Plain);
    let cover = set.current_mut().add("artwork", None);
    assert!(
        set.current_mut()
            .initialize_panel_options(defaults, artwork)
    );
    assert!(!set.current_mut().initialize_panel_options(saved, artwork));
    assert_eq!(set.current().artwork_options(cover), Some(artwork));
    assert_eq!(set.current().audio_visualizer_options(first), Some(saved));
    assert_eq!(
        set.current().audio_visualizer_options(second),
        Some(defaults)
    );
    set.current_mut().locked = true;
    set.duplicate("Another").unwrap();
    let value = encoded(&set);
    let panels = &value["layouts"]["Default"]["root"]["panels"];
    assert_eq!(panels[0]["style"], "oscilloscope");
    assert_eq!(panels[1]["style"], "fractal_flow");
    assert_eq!(panels[0]["reference_lines"], false);
    assert_eq!(panels[0]["labels"], true);
    assert_eq!(panels[0]["oscilloscope_overlay_channels"], true);
    assert_eq!(panels[1]["oscilloscope_overlay_channels"], false);
    assert!(panels[0].get("audio_visualizer").is_none());
    let reopened = decoded(value.clone()).unwrap();
    assert_eq!(encoded(&reopened), value);
    reopened.validate().unwrap();
}

fn artwork_options(style: rivu_format::config::ArtworkStyle) -> ArtworkOptions {
    ArtworkOptions {
        style,
        ..ArtworkOptions::from(&rivu_format::config::Config::default())
    }
}

#[test]
fn artwork_options_are_independent_and_survive_duplication_and_reload() {
    use rivu_format::config::{ArtworkDirection, ArtworkMode, ArtworkStyle};
    let mut set = LayoutSet::default();
    *set.current_mut() = empty();
    let first = set.current_mut().add("artwork", None);
    let second = set.current_mut().add("artwork", None);
    let other = set.current_mut().add("library", None);
    let defaults = artwork_options(ArtworkStyle::Plain);
    let custom = ArtworkOptions {
        style: ArtworkStyle::Vinyl,
        mode: ArtworkMode::Rotating,
        direction: ArtworkDirection::Counterclockwise,
        period_seconds: 7.5,
    };
    let visualizer = AudioVisualizerOptions::from(&rivu_format::config::Config::default());
    assert!(
        set.current_mut()
            .initialize_panel_options(visualizer, defaults)
    );
    assert!(set.current_mut().set_artwork_options(first, custom));
    assert_eq!(set.current().artwork_options(first), Some(custom));
    assert_eq!(set.current().artwork_options(second), Some(defaults));
    assert_eq!(set.current().artwork_options(other), None);
    assert!(!set.current_mut().set_artwork_options(other, custom));
    assert!(!set.current_mut().set_artwork_options(u64::MAX, custom));
    for period_seconds in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        assert!(!set.current_mut().set_artwork_options(
            first,
            ArtworkOptions {
                period_seconds,
                ..custom
            }
        ));
    }
    assert_eq!(set.current().artwork_options(first), Some(custom));
    set.duplicate("Copy").unwrap();
    let copy_first = set.current().panels()[0].id;
    assert!(set.current_mut().set_artwork_options(copy_first, defaults));
    set.select("Default").unwrap();
    assert_eq!(set.current().artwork_options(first), Some(custom));
    let value = encoded(&set);
    assert_eq!(
        value["layouts"]["Default"]["root"]["panels"][0]["artwork"]["period_seconds"],
        7.5
    );
    let reopened = decoded(value.clone()).unwrap();
    assert_eq!(encoded(&reopened), value);
}

#[test]
fn existing_artwork_layout_initialization_preserves_explicit_options() {
    use rivu_format::config::ArtworkStyle;
    let saved = artwork_options(ArtworkStyle::Glass);
    let mut set = decoded(one_layout(json!({
        "type":"tabs", "panels":[
            {"kind":"artwork", "artwork":saved},
            {"kind":"artwork"},
            {"kind":"library"}
        ]
    })))
    .unwrap();
    let ids: Vec<_> = set
        .current()
        .panels()
        .iter()
        .map(|panel| panel.id)
        .collect();
    let defaults = artwork_options(ArtworkStyle::Vinyl);
    let visualizer = AudioVisualizerOptions::from(&rivu_format::config::Config::default());
    assert!(
        set.current_mut()
            .initialize_panel_options(visualizer, defaults)
    );
    assert!(
        !set.current_mut()
            .initialize_panel_options(visualizer, artwork_options(ArtworkStyle::Plain))
    );
    assert_eq!(set.current().artwork_options(ids[0]), Some(saved));
    assert_eq!(set.current().artwork_options(ids[1]), Some(defaults));
    assert_eq!(set.current().artwork_options(ids[2]), None);
    let value = encoded(&set);
    assert_eq!(encoded(&decoded(value.clone()).unwrap()), value);
}

#[test]
fn artwork_options_survive_docking() {
    let mut layout = empty();
    let source = layout.add("artwork", None);
    let target = layout.add("library", None);
    let options = artwork_options(rivu_format::config::ArtworkStyle::Vinyl);
    assert!(layout.set_artwork_options(source, options));
    let destination = group(&layout, target);
    assert!(layout.move_panel(source, destination, Edge::Right, None));
    assert_eq!(layout.artwork_options(source), Some(options));
}

#[test]
fn artwork_persistence_rejects_incomplete_invalid_and_misplaced_options() {
    fn reject_artwork(kind: &str, artwork: &Value, label: &str) {
        let root = json!({"type":"tabs", "panels":[{"kind":kind, "artwork":artwork}]});
        assert!(decoded(one_layout(root)).is_err(), "{label}");
    }
    let valid =
        serde_json::to_value(artwork_options(rivu_format::config::ArtworkStyle::Plain)).unwrap();
    for field in ["style", "mode", "direction", "period_seconds"] {
        let mut incomplete = valid.clone();
        incomplete.as_object_mut().unwrap().remove(field);
        reject_artwork("artwork", &incomplete, &format!("missing {field}"));
    }
    for period in [json!(0), json!(-1), json!(null), json!("20")] {
        let mut invalid = valid.clone();
        invalid["period_seconds"] = period.clone();
        reject_artwork("artwork", &invalid, &format!("period {period}"));
    }
    for kind in ["library", "audio_visualizer"] {
        reject_artwork(kind, &valid, kind);
    }
    let mut unknown = valid;
    unknown["fps"] = json!(60);
    reject_artwork("artwork", &unknown, "unknown key");
}

#[test]
fn strict_format_rejects_unknown_fields_and_malformed_structures() {
    let leaf = wire_tabs("a");
    let split =
        json!({"type":"split", "axis":"horizontal", "children":[leaf.clone(), wire_tabs("b")]});
    for root in [
        json!({"type":"unknown"}),
        json!({"type":"tabs", "panels":[]}),
        json!({"type":"tabs", "panels":[{"kind":"a"}], "active":1}),
        json!({"type":"tabs", "panels":[{"kind":"a"}], "active":-1}),
        json!({"type":"tabs", "panels":[{"kind":"a", "show_tabs":true}]}),
        json!({"type":"tabs", "panels":[{}]}),
        json!({"type":"tabs", "panels":[{"kind":"audio_visualizer", "style":"bars"}]}),
        json!({"type":"tabs", "panels":[{"kind":"a", "style":"bars", "reference_lines":true, "labels":true}]}),
        json!({"type":"tabs", "panels":[{"kind":"audio_visualizer", "style":null}]}),
        json!({"type":"tabs", "panels":[{"kind":"artwork", "artwork":null}]}),
        json!({"type":"tabs", "active":2, "panels":[{"kind":"audio_processing"}, {"kind":"audio_processing"}]}),
        json!({"type":"tabs", "panels":[{"kind":"audio_processing"}, {"kind":"audio_processing", "style":"bars"}]}),
        json!({"type":"split", "axis":"horizontal", "children":[wire_tabs("audio_processing")]}),
        json!({"type":"split", "axis":"horizontal", "children":[wire_tabs("audio_processing"), wire_tabs("audio_processing")], "boundaries":[0.0]}),
        json!({"type":"split", "axis":"horizontal", "children":[leaf.clone()]}),
        json!({"type":"split", "axis":"Horizontal", "children":[leaf.clone(), leaf.clone()]}),
        json!({"type":"split", "axis":"horizontal", "children":[split, leaf.clone()]}),
    ] {
        assert!(
            decoded(one_layout(root.clone())).is_err(),
            "accepted {root}"
        );
    }
    for bounds in [
        json!([0]),
        json!([1]),
        json!([-0.1]),
        json!([1.1]),
        json!([0.2, 0.3]),
        json!([null]),
        json!(["0.5"]),
        json!(null),
    ] {
        let root = json!({"type":"split", "axis":"horizontal", "children":[leaf.clone(), leaf.clone()], "boundaries":bounds});
        assert!(decoded(one_layout(root)).is_err());
    }
    for bounds in [json!([0.5, 0.5]), json!([0.7, 0.2])] {
        let root = json!({"type":"split", "axis":"horizontal", "children":[leaf.clone(), leaf.clone(), leaf.clone()], "boundaries":bounds});
        assert!(decoded(one_layout(root)).is_err());
    }
    let precise = one_layout(
        json!({"type":"split", "axis":"horizontal", "children":[leaf.clone(), leaf], "boundaries":[0.123456789012345]}),
    );
    assert_eq!(encoded(&decoded(precise.clone()).unwrap()), precise);
    let equal = decoded(one_layout(
        json!({"type":"split", "axis":"horizontal", "children":[wire_tabs("a"), wire_tabs("b")]}),
    ))
    .unwrap();
    assert!(
        encoded(&equal)["layouts"]["Work"]["root"]
            .get("boundaries")
            .is_none()
    );
    for value in [
        json!({"layouts":{"Work":{"root":null}}}),
        json!({"active":"Work", "layouts":{}}),
        json!({"active":"Missing", "layouts":{"Work":{"root":null}}}),
        json!({"active":"Work", "layouts":{"Work":{}}}),
        json!({"active":"Work", "layouts":{"Work":{"root":null,"lock":true}}}),
        json!({"active":"Work", "layouts":{"Work":{"root":null}}, "selected":"Work"}),
        json!({"active":"Work", "layouts":{"Work":{"root":null}, " Work ":{"root":null}}}),
        json!({"active":" ", "layouts":{" ":{"root":null}}}),
    ] {
        assert!(decoded(value.clone()).is_err(), "accepted {value}");
    }
    assert!(
        serde_json::from_str::<serialized::Input>(
            r#"{"active":"Work","layouts":{"Work":{"root":null},"Work":{"root":null}}}"#
        )
        .is_err()
    );
    let empty = decoded(one_layout(Value::Null)).unwrap();
    assert!(empty.current().root.is_none());
    assert!(decoded(one_layout(wire_tabs("extension-panel-kind"))).is_ok());
}

#[test]
fn atomic_save_failure_preserves_disk_and_valid_named_ui_state() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("layout.json");
    let mut set = single_layout_set();
    set.duplicate("Work").unwrap();
    set.current_mut().add("custom", None);
    set.save(&path).unwrap();
    assert_eq!(encoded(&LayoutSet::load(&path).unwrap()), encoded(&set));
    let previous_bytes = fs::read(&path).unwrap();
    let next_id = set.current().next_id;
    set.current_mut().next_id = 1;
    assert!(set.save(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), previous_bytes);
    set.current_mut().next_id = next_id;

    // Rename over a directory fails after the complete temporary write.
    let blocked = directory.path().join("blocked");
    fs::create_dir(&blocked).unwrap();
    fs::write(blocked.join("keep"), b"unchanged").unwrap();
    set.remove("Default").unwrap();
    let intended = encoded(&set);
    assert!(set.save(&blocked).is_err());
    assert_eq!(encoded(&set), intended);
    assert_eq!(fs::read(blocked.join("keep")).unwrap(), b"unchanged");
    assert_eq!(fs::read(&path).unwrap(), previous_bytes);
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    set.save(&path).unwrap();
    assert_eq!(
        LayoutSet::load(&path).unwrap().names().collect::<Vec<_>>(),
        vec!["Work"]
    );
}

#[test]
fn mixed_transitions_keep_instances_and_normalized_structure() {
    let mut layout = Layout::default();
    let mut expected = layout
        .panels()
        .iter()
        .map(|panel| panel.id)
        .collect::<Vec<_>>();
    let edges = [
        Edge::Center,
        Edge::Left,
        Edge::Top,
        Edge::Right,
        Edge::Bottom,
    ];
    for step in 0..80 {
        let panels = layout
            .panels()
            .iter()
            .map(|panel| panel.id)
            .collect::<Vec<_>>();
        let source = panels[step % panels.len()];
        let target = group(&layout, panels[(step * 7 + 1) % panels.len()]);
        match step % 4 {
            0 => expected.push(layout.add("custom", Some(target))),
            1 | 2 => assert!(layout.move_panel(
                source,
                target,
                edges[step % edges.len()],
                Some(step % 5)
            )),
            _ => {
                assert!(layout.remove(source));
                expected.retain(|id| *id != source);
            }
        }
        layout.validate().unwrap();
        expected.sort_unstable();
        let mut actual = layout
            .panels()
            .iter()
            .map(|panel| panel.id)
            .collect::<Vec<_>>();
        actual.sort_unstable();
        assert_eq!(actual, expected);
    }
}
