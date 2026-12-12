//! Normalized docking trees and their named desktop collection.
//!
//! IDs are runtime-only. Persistence borrows the collection, writes one strict
//! format, and atomically replaces the caller-selected file.
//!
//! Split children are direct nodes. Empty boundary vectors mean equal content
//! spans; explicit boundaries are strictly increasing cumulative fractions in
//! `(0, 1)`, excluding separator gutters. Editing one boundary never changes
//! another. Normalization collapses empty/singleton containers and affinely
//! flattens same-axis splits, without integral sizing or quantization.

pub(super) mod docking;
mod docking_ui;
pub(super) mod layout_dialog;
pub(super) mod layout_geometry;
pub(super) mod panel_menu;
pub(super) mod persistence;
mod view;

use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, OpenOptions},
    io::{BufReader, BufWriter, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

use rivu_format::config::{ArtworkOptions, AudioVisualizerOptions, AudioVisualizerStyle};

pub const MAX_SPLIT_DEPTH: usize = 32;

#[derive(Clone, Debug, PartialEq)]
pub struct Panel {
    pub id: u64,
    pub kind: String,
    pub show_tab_bar: bool,
    pub audio_visualizer: Option<AudioVisualizerOptions>,
    pub artwork: Option<ArtworkOptions>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Axis {
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
    Center,
}

impl Edge {
    fn axis(self) -> Axis {
        match self {
            Self::Left | Self::Right => Axis::Horizontal,
            Self::Top | Self::Bottom => Axis::Vertical,
            Self::Center => unreachable!("center docking does not split"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Split {
        id: u64,
        axis: Axis,
        children: Vec<Node>,
        boundaries: Vec<f64>,
    },
    Tabs {
        id: u64,
        panels: Vec<Panel>,
        active: u64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    pub root: Option<Node>,
    pub next_id: u64,
    pub locked: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum LayoutTemplate {
    Default,
    Album,
    Visual,
}

impl LayoutTemplate {
    pub const ALL: [Self; 3] = [Self::Default, Self::Album, Self::Visual];

    pub fn name(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::Album => "Album",
            Self::Visual => "Visual",
        }
    }

    fn layout(self) -> Layout {
        fn tabs(id: u64, kinds: &[&str], show_tab_bar: bool) -> Node {
            Node::Tabs {
                id,
                panels: kinds
                    .iter()
                    .enumerate()
                    .map(|(index, kind)| Panel {
                        id: id + 1 + index as u64,
                        kind: (*kind).into(),
                        show_tab_bar,
                        audio_visualizer: None,
                        artwork: None,
                    })
                    .collect(),
                active: id + 1,
            }
        }
        fn visual_tabs(id: u64, styles: &[AudioVisualizerStyle], show_tab_bar: bool) -> Node {
            Node::Tabs {
                id,
                panels: styles
                    .iter()
                    .enumerate()
                    .map(|(index, &style)| Panel {
                        id: id + 1 + index as u64,
                        kind: "audio_visualizer".into(),
                        show_tab_bar,
                        audio_visualizer: Some(AudioVisualizerOptions {
                            style,
                            reference_lines: false,
                            labels: false,
                            oscilloscope_overlay_channels: false,
                        }),
                        artwork: None,
                    })
                    .collect(),
                active: id + 1,
            }
        }
        fn split(id: u64, axis: Axis, boundary: f64, children: Vec<Node>) -> Node {
            Node::Split {
                id,
                axis,
                boundaries: vec![boundary],
                children,
            }
        }
        // Templates describe new workspaces only; loading never merges these
        // defaults into a saved tree. Browsing leads, playback stays at the foot.
        let (content, transport, main_boundary, next_id) = match self {
            Self::Default => (
                split(
                    2,
                    Axis::Horizontal,
                    0.72,
                    vec![
                        tabs(3, &["library", "albums", "playlists", "history"], true),
                        tabs(8, &["queue", "metadata"], true),
                    ],
                ),
                split(
                    11,
                    Axis::Horizontal,
                    0.21,
                    vec![
                        tabs(12, &["artwork"], false),
                        split(
                            14,
                            Axis::Vertical,
                            0.38,
                            vec![
                                visual_tabs(15, &[AudioVisualizerStyle::Spectrum], false),
                                tabs(17, &["transport"], false),
                            ],
                        ),
                    ],
                ),
                0.64,
                19,
            ),
            Self::Album => (
                split(
                    2,
                    Axis::Horizontal,
                    0.72,
                    vec![
                        tabs(3, &["albums", "library", "playlists", "history"], true),
                        split(
                            8,
                            Axis::Vertical,
                            0.55,
                            vec![
                                tabs(9, &["artwork"], false),
                                tabs(11, &["queue", "metadata"], true),
                            ],
                        ),
                    ],
                ),
                tabs(14, &["transport"], true),
                0.74,
                16,
            ),
            Self::Visual => (
                visual_tabs(
                    2,
                    &[
                        AudioVisualizerStyle::BarsRings,
                        AudioVisualizerStyle::Spectrum,
                        AudioVisualizerStyle::Spectrogram,
                        AudioVisualizerStyle::Waveform,
                    ],
                    true,
                ),
                tabs(7, &["transport"], true),
                0.74,
                9,
            ),
        };
        Layout {
            root: Some(split(
                1,
                Axis::Vertical,
                main_boundary,
                vec![content, transport],
            )),
            next_id,
            locked: true,
        }
    }
}

/// Cheap immutable snapshots; edits copy only the map and the edited layout
/// when a background save or another named layout still shares them.
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutSet {
    active: Arc<str>,
    layouts: Arc<BTreeMap<String, Arc<Layout>>>,
}

// Runtime types intentionally do not implement serde: IDs can never leak into
// the file, and saving does not construct an owned copy of any layout.
mod serialized {
    use super::*;
    use serde::ser::{SerializeMap, SerializeSeq};

    #[derive(Serialize)]
    pub(super) struct View<'a> {
        active: &'a str,
        layouts: LayoutsRef<'a>,
    }

    impl<'a> From<&'a LayoutSet> for View<'a> {
        fn from(set: &'a LayoutSet) -> Self {
            Self {
                active: &set.active,
                layouts: LayoutsRef(&set.layouts),
            }
        }
    }

    struct LayoutsRef<'a>(&'a BTreeMap<String, Arc<Layout>>);
    struct NodeRef<'a>(&'a Node);
    struct ChildrenRef<'a>(&'a [Node]);
    struct PanelsRef<'a>(&'a [Panel]);

    #[derive(Serialize)]
    struct LayoutView<'a> {
        root: Option<NodeRef<'a>>,
    }

    #[derive(Serialize)]
    #[serde(tag = "type", rename_all = "lowercase")]
    enum NodeView<'a> {
        Split {
            axis: Axis,
            children: ChildrenRef<'a>,
            #[serde(skip_serializing_if = "boundaries_empty")]
            boundaries: &'a [f64],
        },
        Tabs {
            panels: PanelsRef<'a>,
            #[serde(skip_serializing_if = "is_zero")]
            active: usize,
        },
    }

    #[derive(PartialEq, Serialize)]
    struct PanelView<'a> {
        kind: &'a str,
        #[serde(skip_serializing_if = "is_true")]
        show_tab_bar: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        style: Option<AudioVisualizerStyle>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reference_lines: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        labels: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        oscilloscope_overlay_channels: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        artwork: Option<ArtworkOptions>,
    }

    impl<'a> From<&'a Panel> for PanelView<'a> {
        fn from(panel: &'a Panel) -> Self {
            Self {
                kind: &panel.kind,
                show_tab_bar: panel.show_tab_bar,
                style: panel.audio_visualizer.map(|options| options.style),
                reference_lines: panel
                    .audio_visualizer
                    .map(|options| options.reference_lines),
                labels: panel.audio_visualizer.map(|options| options.labels),
                oscilloscope_overlay_channels: panel
                    .audio_visualizer
                    .map(|options| options.oscilloscope_overlay_channels),
                artwork: panel.artwork,
            }
        }
    }

    pub(super) fn roots_eq(left: Option<&Node>, right: Option<&Node>) -> bool {
        match (left, right) {
            (None, None) => true,
            (
                Some(Node::Split {
                    axis: a,
                    children: ac,
                    boundaries: ab,
                    ..
                }),
                Some(Node::Split {
                    axis: b,
                    children: bc,
                    boundaries: bb,
                    ..
                }),
            ) => {
                a == b
                    && ab == bb
                    && ac.len() == bc.len()
                    && ac.iter().zip(bc).all(|(a, b)| roots_eq(Some(a), Some(b)))
            }
            (
                Some(Node::Tabs {
                    panels: a,
                    active: aa,
                    ..
                }),
                Some(Node::Tabs {
                    panels: b,
                    active: ba,
                    ..
                }),
            ) => {
                a.len() == b.len()
                    && a.iter().position(|panel| panel.id == *aa)
                        == b.iter().position(|panel| panel.id == *ba)
                    && a.iter()
                        .zip(b)
                        .all(|(a, b)| PanelView::from(a) == PanelView::from(b))
            }
            _ => false,
        }
    }

    fn is_true(value: &bool) -> bool {
        *value
    }
    fn is_zero(value: &usize) -> bool {
        *value == 0
    }
    fn boundaries_empty(value: &&[f64]) -> bool {
        value.is_empty()
    }
    fn default_true() -> bool {
        true
    }

    impl Serialize for LayoutsRef<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(self.0.len()))?;
            for (name, layout) in self.0 {
                map.serialize_entry(
                    name,
                    &LayoutView {
                        root: layout.root.as_ref().map(NodeRef),
                    },
                )?;
            }
            map.end()
        }
    }

    impl Serialize for NodeRef<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let view = match self.0 {
                Node::Split {
                    axis,
                    children,
                    boundaries,
                    ..
                } => NodeView::Split {
                    axis: *axis,
                    children: ChildrenRef(children),
                    boundaries,
                },
                Node::Tabs { panels, active, .. } => NodeView::Tabs {
                    panels: PanelsRef(panels),
                    active: panels
                        .iter()
                        .position(|panel| panel.id == *active)
                        .ok_or_else(|| {
                            <S::Error as serde::ser::Error>::custom("invalid active panel")
                        })?,
                },
            };
            view.serialize(serializer)
        }
    }

    impl Serialize for ChildrenRef<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut sequence = serializer.serialize_seq(Some(self.0.len()))?;
            for child in self.0 {
                sequence.serialize_element(&NodeRef(child))?;
            }
            sequence.end()
        }
    }

    impl Serialize for PanelsRef<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut sequence = serializer.serialize_seq(Some(self.0.len()))?;
            for panel in self.0 {
                sequence.serialize_element(&PanelView::from(panel))?;
            }
            sequence.end()
        }
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Input {
        active: String,
        #[serde(deserialize_with = "read_layouts")]
        layouts: BTreeMap<String, LayoutInput>,
    }

    // A map visitor rejects duplicate keys instead of silently losing a layout.
    fn read_layouts<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<String, LayoutInput>, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = BTreeMap<String, LayoutInput>;
            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("uniquely named layouts")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut layouts = BTreeMap::new();
                while let Some((name, layout)) = map.next_entry::<String, LayoutInput>()? {
                    if layouts.insert(name, layout).is_some() {
                        return Err(serde::de::Error::custom("duplicate layout name"));
                    }
                }
                Ok(layouts)
            }
        }
        deserializer.deserialize_map(Visitor)
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct LayoutInput {
        // deserialize_with makes a missing root an error, while allowing null.
        #[serde(deserialize_with = "read_root")]
        root: Option<NodeInput>,
    }

    fn read_root<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<NodeInput>, D::Error> {
        Option::deserialize(deserializer)
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
    enum NodeInput {
        Split {
            axis: Axis,
            children: Vec<NodeInput>,
            #[serde(default)]
            boundaries: Vec<f64>,
        },
        Tabs {
            panels: Vec<PanelInput>,
            #[serde(default)]
            active: usize,
        },
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PanelInput {
        kind: String,
        #[serde(default = "default_true")]
        show_tab_bar: bool,
        #[serde(default, deserialize_with = "present")]
        style: Option<AudioVisualizerStyle>,
        #[serde(default, deserialize_with = "present")]
        reference_lines: Option<bool>,
        #[serde(default, deserialize_with = "present")]
        labels: Option<bool>,
        #[serde(default, deserialize_with = "present")]
        oscilloscope_overlay_channels: Option<bool>,
        #[serde(default, deserialize_with = "present")]
        artwork: Option<ArtworkOptions>,
    }

    fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
        deserializer: D,
    ) -> Result<Option<T>, D::Error> {
        T::deserialize(deserializer).map(Some)
    }

    fn allocate(next_id: &mut u64) -> Result<u64> {
        let id = *next_id;
        *next_id = id
            .checked_add(1)
            .ok_or_else(|| anyhow!("layout ID space exhausted"))?;
        Ok(id)
    }

    impl NodeInput {
        fn into_node(self, next_id: &mut u64, depth: usize) -> Result<Node> {
            if matches!(&self, Self::Split { .. }) && depth >= MAX_SPLIT_DEPTH {
                return Err(anyhow!("split depth exceeds {MAX_SPLIT_DEPTH}"));
            }
            let id = allocate(next_id)?;
            Ok(match self {
                Self::Split {
                    axis,
                    children,
                    boundaries,
                } => {
                    if !valid_boundaries(&boundaries, children.len()) {
                        return Err(anyhow!("invalid split boundaries"));
                    }
                    Node::Split {
                        id,
                        axis,
                        children: children
                            .into_iter()
                            .map(|child| child.into_node(next_id, depth + 1))
                            .collect::<Result<_>>()?,
                        boundaries,
                    }
                }
                Self::Tabs { panels, active } => {
                    let panels = panels.into_iter().map(|panel| {
                        let audio_visualizer = match (panel.style, panel.reference_lines, panel.labels, panel.oscilloscope_overlay_channels) {
                            (None, None, None, None) => None,
                            (Some(style), Some(reference_lines), Some(labels), overlay_channels) if panel.kind == "audio_visualizer" =>
                                Some(AudioVisualizerOptions { style, reference_lines, labels, oscilloscope_overlay_channels: overlay_channels.unwrap_or(false) }),
                            _ => return Err(anyhow!("visualizer options must be complete and belong to an audio_visualizer")),
                        };
                        if let Some(options) = panel.artwork
                            && (panel.kind != "artwork" || !options.period_seconds.is_finite() || options.period_seconds <= 0.0)
                        {
                            return Err(anyhow!("artwork options require an artwork and a positive finite period"));
                        }
                        Ok(Panel { id: allocate(next_id)?, kind: panel.kind,
                            show_tab_bar: panel.show_tab_bar, audio_visualizer,
                            artwork: panel.artwork })
                    }).collect::<Result<Vec<_>>>()?;
                    let active = panels
                        .get(active)
                        .ok_or_else(|| anyhow!("invalid active tab index {active}"))?
                        .id;
                    Node::Tabs { id, panels, active }
                }
            })
        }
    }

    impl Input {
        pub(super) fn into_set(self) -> Result<LayoutSet> {
            let mut layouts = BTreeMap::new();
            for (name, input) in self.layouts {
                let name = checked_name(&name)?.to_owned();
                let mut next_id = 1;
                let root = input
                    .root
                    .map(|root| root.into_node(&mut next_id, 0))
                    .transpose()?;
                let mut layout = Layout {
                    root,
                    next_id,
                    locked: true,
                };
                // Validate the complete input before removing duplicates: migration
                // must not hide malformed containers, options, or active indices.
                layout.validate().map_err(anyhow::Error::msg)?;
                if let Some(root) = &mut layout.root
                    && root.remove_duplicate_processing(&mut false)
                {
                    layout.root = layout.root.take().and_then(Node::normalize);
                }
                if layouts.insert(name, Arc::new(layout)).is_some() {
                    return Err(anyhow!("duplicate trimmed layout name"));
                }
            }
            let active = Arc::from(checked_name(&self.active)?);
            let set = LayoutSet {
                active,
                layouts: Arc::new(layouts),
            };
            set.validate()?;
            Ok(set)
        }
    }
}

fn checked_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() {
        return Err(anyhow!("layout name must not be empty"));
    }
    Ok(name)
}

fn valid_boundaries(boundaries: &[f64], count: usize) -> bool {
    boundaries.is_empty()
        || (boundaries.len() == count.saturating_sub(1)
            && boundaries.iter().enumerate().all(|(index, &value)| {
                value.is_finite()
                    && value > 0.0
                    && value < 1.0
                    && (index == 0 || value > boundaries[index - 1])
            }))
}

fn boundary_at(boundaries: &[f64], count: usize, index: usize) -> f64 {
    if index == count {
        1.0
    } else if boundaries.is_empty() {
        index as f64 / count as f64
    } else if index == 0 {
        0.0
    } else {
        boundaries[index - 1]
    }
}

/// Content spans in logical pixels. Pane edges and gutters are rounded
/// cumulatively in physical pixels, so no rounding error accumulates.
pub fn split_geometry(
    boundaries: &[f64],
    count: usize,
    length: f64,
    gutter: f64,
    scale: f64,
) -> impl ExactSizeIterator<Item = (f64, f64)> + '_ {
    let length = length.max(0.0);
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let gutter = (if count > 1 {
        (gutter.max(0.0) * scale).round() / scale
    } else {
        0.0
    })
    .min(length / count.saturating_sub(1).max(1) as f64);
    let content = (length - gutter * count.saturating_sub(1) as f64).max(0.0);
    (0..count).map(move |index| {
        let start = ((content * boundary_at(boundaries, count, index) * scale).round() / scale)
            .min(content)
            + gutter * index as f64;
        let end = if index + 1 == count {
            length
        } else {
            ((content * boundary_at(boundaries, count, index + 1) * scale).round() / scale)
                .min(content)
                + gutter * index as f64
        };
        (start, (end - start).max(0.0))
    })
}

// Project collapse and same-axis flattening before consuming any containers.
// Tabs have depth zero; a singleton split inherits its surviving child's shape.
fn normalized_shape(node: &Node) -> Option<(Option<Axis>, usize)> {
    let Node::Split { axis, children, .. } = node else {
        return match node {
            Node::Tabs { panels, .. } if panels.is_empty() => None,
            _ => Some((None, 0)),
        };
    };
    let mut first = None;
    let mut multiple = false;
    let mut max_depth = 0;
    for child in children {
        let Some((child_axis, depth)) = normalized_shape(child) else {
            continue;
        };
        if first.is_some() {
            multiple = true;
        } else {
            first = Some((child_axis, depth));
        }
        let depth = if child_axis == Some(*axis) {
            depth - 1
        } else {
            depth
        };
        max_depth = max_depth.max(depth);
    }
    if multiple {
        Some((Some(*axis), max_depth + 1))
    } else {
        first
    }
}

// Stream normalized pane ends using the same bottom-up affine arithmetic as
// normalize. No temporary tree or child list is needed for this preflight.
fn normalized_ends(node: &Node, wanted_axis: Axis, emit: &mut dyn FnMut(f64) -> bool) -> bool {
    let Node::Split {
        axis,
        children,
        boundaries,
        ..
    } = node
    else {
        return emit(1.0);
    };
    let mut surviving = children
        .iter()
        .enumerate()
        .filter(|(_, child)| normalized_shape(child).is_some());
    let Some((first_index, first)) = surviving.next() else {
        return true;
    };
    if surviving.next().is_none() {
        return normalized_ends(first, wanted_axis, emit);
    }
    if *axis != wanted_axis {
        return emit(1.0);
    }
    let last = children
        .iter()
        .rposition(|child| normalized_shape(child).is_some())
        .expect("surviving child");
    let mut start = 0.0;
    for (index, child) in children.iter().enumerate().skip(first_index) {
        if normalized_shape(child).is_none() {
            continue;
        }
        let end = if index == last {
            1.0
        } else {
            boundary_at(boundaries, children.len(), index + 1)
        };
        if !normalized_ends(child, wanted_axis, &mut |fraction| {
            emit(if fraction == 1.0 {
                end
            } else {
                start + (end - start) * fraction
            })
        }) {
            return false;
        }
        start = end;
    }
    true
}

fn normalized_boundaries_representable(node: &Node) -> bool {
    if let Node::Split { children, .. } = node
        && !children.iter().all(normalized_boundaries_representable)
    {
        return false;
    }
    let Some((Some(axis), _)) = normalized_shape(node) else {
        return true;
    };
    let mut previous = 0.0;
    normalized_ends(node, axis, &mut |end| {
        let valid = end.is_finite() && end > previous && end <= 1.0;
        previous = end;
        valid
    })
}

impl Node {
    pub fn id(&self) -> u64 {
        match self {
            Self::Split { id, .. } | Self::Tabs { id, .. } => *id,
        }
    }

    fn find(&self, target: u64) -> Option<&Self> {
        if self.id() == target {
            return Some(self);
        }
        match self {
            Self::Split { children, .. } => children.iter().find_map(|child| child.find(target)),
            Self::Tabs { .. } => None,
        }
    }

    fn find_mut(&mut self, target: u64) -> Option<&mut Self> {
        if self.id() == target {
            return Some(self);
        }
        match self {
            Self::Split { children, .. } => {
                children.iter_mut().find_map(|child| child.find_mut(target))
            }
            Self::Tabs { .. } => None,
        }
    }

    fn panel_group(&self, panel_id: u64) -> Option<&Self> {
        match self {
            Self::Tabs { panels, .. } => panels
                .iter()
                .any(|panel| panel.id == panel_id)
                .then_some(self),
            Self::Split { children, .. } => children
                .iter()
                .find_map(|child| child.panel_group(panel_id)),
        }
    }

    pub(super) fn find_panel(&self, predicate: &impl Fn(&Panel) -> bool) -> Option<&Panel> {
        match self {
            Self::Tabs { panels, .. } => panels.iter().find(|panel| predicate(panel)),
            Self::Split { children, .. } => children
                .iter()
                .find_map(|child| child.find_panel(predicate)),
        }
    }

    fn first_tabs(&self) -> u64 {
        match self {
            Self::Tabs { id, .. } => *id,
            Self::Split { children, .. } => children[0].first_tabs(),
        }
    }

    pub(super) fn visit_panels<'a>(&'a self, active_only: bool, visit: &mut impl FnMut(&'a Panel)) {
        match self {
            Self::Tabs { panels, active, .. } => {
                for panel in panels {
                    if !active_only || panel.id == *active {
                        visit(panel);
                    }
                }
            }
            Self::Split { children, .. } => {
                for child in children {
                    child.visit_panels(active_only, visit);
                }
            }
        }
    }

    fn remove_duplicate_processing(&mut self, seen: &mut bool) -> bool {
        match self {
            Self::Split { children, .. } => {
                let mut changed = false;
                for child in children {
                    changed |= child.remove_duplicate_processing(seen);
                }
                changed
            }
            Self::Tabs { panels, active, .. } => {
                let original_len = panels.len();
                let active_index = panels.iter().position(|panel| panel.id == *active).unwrap();
                panels.retain(|panel| {
                    if panel.kind != "audio_processing" {
                        return true;
                    }
                    !std::mem::replace(seen, true)
                });
                if !panels.iter().any(|panel| panel.id == *active) {
                    *active = panels
                        .get(active_index.min(panels.len().saturating_sub(1)))
                        .map_or(0, |panel| panel.id);
                }
                panels.len() != original_len
            }
        }
    }

    fn map_node<F: FnOnce(Self) -> Self>(mut self, target: u64, update: &mut Option<F>) -> Self {
        if update.is_none() {
            return self;
        }
        if self.id() == target {
            return update.take().expect("matched update")(self);
        }
        if let Self::Split { children, .. } = &mut self {
            // Ownership traversal reuses the existing child allocation.
            for child in children {
                let placeholder = Self::Tabs {
                    id: 0,
                    panels: Vec::new(),
                    active: 0,
                };
                *child = std::mem::replace(child, placeholder).map_node(target, update);
                if update.is_none() {
                    break;
                }
            }
        }
        self
    }

    fn normalize(self) -> Option<Self> {
        match self {
            Self::Tabs { ref panels, .. } if panels.is_empty() => None,
            Self::Tabs { .. } => Some(self),
            Self::Split {
                id,
                axis,
                mut children,
                mut boundaries,
            } => {
                let count = children.len();
                // Remove the boundary immediately after an empty child. This
                // gives its span to the following child, or the preceding last
                // child, without moving any other surviving separator.
                let mut index = 0;
                while index < children.len() {
                    let placeholder = Self::Tabs {
                        id: 0,
                        panels: Vec::new(),
                        active: 0,
                    };
                    let node = std::mem::replace(&mut children[index], placeholder);
                    if let Some(node) = node.normalize() {
                        children[index] = node;
                        index += 1;
                    } else {
                        if boundaries.is_empty() && children.len() > 1 {
                            boundaries.extend((1..count).map(|i| i as f64 / count as f64));
                        }
                        children.remove(index);
                        if !boundaries.is_empty() {
                            boundaries.remove(index.min(boundaries.len() - 1));
                        }
                    }
                }
                if children.is_empty() {
                    return None;
                }
                if children.len() == 1 {
                    return children.pop();
                }
                let flattened_len: usize = children
                    .iter()
                    .map(|child| match child {
                        Self::Split {
                            axis: child_axis,
                            children,
                            ..
                        } if *child_axis == axis => children.len(),
                        _ => 1,
                    })
                    .sum();
                if flattened_len == children.len() {
                    return Some(Self::Split {
                        id,
                        axis,
                        children,
                        boundaries,
                    });
                }
                let count = children.len();
                let mut flattened = Vec::with_capacity(flattened_len);
                let mut transformed = Vec::with_capacity(flattened_len - 1);
                for (index, child) in children.into_iter().enumerate() {
                    let start = boundary_at(&boundaries, count, index);
                    let end = boundary_at(&boundaries, count, index + 1);
                    match child {
                        Self::Split {
                            axis: child_axis,
                            children: inner,
                            boundaries: inner_bounds,
                            ..
                        } if child_axis == axis => {
                            for inner_index in 1..inner.len() {
                                transformed.push(
                                    start
                                        + (end - start)
                                            * boundary_at(&inner_bounds, inner.len(), inner_index),
                                );
                            }
                            flattened.extend(inner);
                        }
                        node => flattened.push(node),
                    }
                    if index + 1 < count {
                        transformed.push(end);
                    }
                }
                Some(Self::Split {
                    id,
                    axis,
                    children: flattened,
                    boundaries: transformed,
                })
            }
        }
    }

    fn dock(self, panel: Panel, edge: Edge, tabs_id: u64, split_id: u64) -> Self {
        let incoming = Self::Tabs {
            id: tabs_id,
            active: panel.id,
            panels: vec![panel],
        };
        let (first, second) = match edge {
            Edge::Left | Edge::Top => (incoming, self),
            _ => (self, incoming),
        };
        Self::Split {
            id: split_id,
            axis: edge.axis(),
            children: vec![first, second],
            boundaries: Vec::new(),
        }
    }
}

impl Default for Layout {
    fn default() -> Self {
        LayoutTemplate::Default.layout()
    }
}

impl Layout {
    fn existing_singleton(&self, kind: &str) -> Option<u64> {
        if kind != "audio_processing" {
            return None;
        }
        self.root
            .as_ref()?
            .find_panel(&|panel| panel.kind == kind)
            .map(|panel| panel.id)
    }

    /// Add and activate an instance. Missing targets use the first tabs; split
    /// targets select their first tabs. Audio processing reuses its existing
    /// instance; all other kinds remain opaque, repeatable panel catalog keys.
    pub fn add(&mut self, kind: &str, target: Option<u64>) -> u64 {
        if let Some(id) = self.existing_singleton(kind) {
            self.activate(id);
            return id;
        }
        let id = self.next_id;
        let count = if self.root.is_some() { 1 } else { 2 };
        let next_id = id.checked_add(count).expect("layout ID space exhausted");
        let panel = Panel {
            id,
            kind: kind.into(),
            show_tab_bar: true,
            audio_visualizer: None,
            artwork: None,
        };
        if let Some(root) = &mut self.root {
            let target = target
                .and_then(|id| root.find(id))
                .unwrap_or(root)
                .first_tabs();
            let Some(Node::Tabs { panels, active, .. }) = root.find_mut(target) else {
                unreachable!("tabs target");
            };
            panels.push(panel);
            *active = id;
        } else {
            self.root = Some(Node::Tabs {
                id: id + 1,
                panels: vec![panel],
                active: id,
            });
        }
        self.next_id = next_id;
        id
    }

    /// Build a new-panel docking candidate without changing this layout.
    /// Unlike add, an explicit destination must exist; None is only for an empty layout.
    pub fn with_docked_panel(
        &self,
        kind: &str,
        target: Option<u64>,
        edge: Edge,
        index: Option<usize>,
    ) -> Option<(Self, u64)> {
        if self.existing_singleton(kind).is_some() {
            return None;
        }
        match (&self.root, target) {
            (Some(root), Some(target)) => {
                let node = root.find(target)?;
                if edge == Edge::Center && !matches!(node, Node::Tabs { .. }) {
                    return None;
                }
            }
            (None, None) if edge == Edge::Center => {}
            _ => return None,
        }
        let count = if self.root.is_none() {
            2
        } else if edge == Edge::Center {
            1
        } else {
            3
        };
        self.next_id.checked_add(count)?;
        let mut candidate = self.clone();
        let panel = candidate.add(kind, target);
        if let Some(target) = target
            && !candidate.move_panel(panel, target, edge, index)
        {
            return None;
        }
        Some((candidate, panel))
    }

    fn take_panel(&mut self, group: u64, panel_id: u64) -> (Panel, usize, u64) {
        let Some(Node::Tabs { panels, active, .. }) =
            self.root.as_mut().and_then(|root| root.find_mut(group))
        else {
            unreachable!("checked panel group");
        };
        let index = panels
            .iter()
            .position(|panel| panel.id == panel_id)
            .expect("checked panel");
        let previous_active = *active;
        let panel = panels.remove(index);
        if *active == panel_id {
            *active = panels
                .get(index.min(panels.len().saturating_sub(1)))
                .map_or(0, |panel| panel.id);
        }
        (panel, index, previous_active)
    }

    fn insert_panel(&mut self, group: u64, panel: Panel, index: Option<usize>, active_id: u64) {
        let Some(Node::Tabs { panels, active, .. }) =
            self.root.as_mut().and_then(|root| root.find_mut(group))
        else {
            unreachable!("preserved panel group");
        };
        panels.insert(index.unwrap_or(panels.len()).min(panels.len()), panel);
        *active = active_id;
    }

    pub fn remove(&mut self, panel_id: u64) -> bool {
        let Some(group) = self
            .root
            .as_ref()
            .and_then(|root| root.panel_group(panel_id))
            .map(Node::id)
        else {
            return false;
        };
        let (panel, index, active) = self.take_panel(group, panel_id);
        if !normalized_boundaries_representable(self.root.as_ref().expect("source root")) {
            self.insert_panel(group, panel, Some(index), active);
            return false;
        }
        self.root = self.root.take().and_then(Node::normalize);
        true
    }

    /// Center indices refer to the destination after source removal and clamp
    /// to its end. Split targets accept edge drops. A lone self-drop is a no-op.
    /// All invalid edits preserve both the tree and allocator exactly.
    /// Finite-resolution boundaries may reject a structural edit when its
    /// normalized panes cannot have distinct representable f64 boundaries.
    pub fn move_panel(
        &mut self,
        panel_id: u64,
        target_node: u64,
        edge: Edge,
        index: Option<usize>,
    ) -> bool {
        let Some(root) = &self.root else {
            return false;
        };
        let Some(source) = root.panel_group(panel_id) else {
            return false;
        };
        let Some(target) = root.find(target_node) else {
            return false;
        };
        if edge == Edge::Center && !matches!(target, Node::Tabs { .. }) {
            return false;
        }
        let group = source.id();
        if group == target_node && matches!(source, Node::Tabs { panels, .. } if panels.len() == 1)
        {
            return true;
        }
        let next_id = if edge == Edge::Center {
            self.next_id
        } else {
            let Some(next_id) = self.next_id.checked_add(2) else {
                return false;
            };
            next_id
        };
        let (panel, old_index, old_active) = self.take_panel(group, panel_id);
        let tabs_id = self.next_id;
        let split_id = tabs_id.saturating_add(1);
        if edge == Edge::Center
            && !normalized_boundaries_representable(self.root.as_ref().expect("source root"))
        {
            self.insert_panel(group, panel, Some(old_index), old_active);
            return false;
        }
        if edge == Edge::Center {
            self.insert_panel(target_node, panel, index, panel_id);
        } else {
            // Normalize only after docking: ancestor destinations and their IDs
            // remain reachable even when removal empties one of their children.
            self.root = self.root.take().map(|root| {
                root.map_node(
                    target_node,
                    &mut Some(|target: Node| target.dock(panel, edge, tabs_id, split_id)),
                )
            });
        }
        if edge != Edge::Center
            && (normalized_shape(self.root.as_ref().expect("destination root"))
                .is_some_and(|(_, depth)| depth > MAX_SPLIT_DEPTH)
                || !normalized_boundaries_representable(
                    self.root.as_ref().expect("destination root"),
                ))
        {
            let mut recovered = None;
            self.root = self.root.take().map(|root| {
                root.map_node(
                    split_id,
                    &mut Some(|wrapper: Node| {
                        let Node::Split { mut children, .. } = wrapper else {
                            unreachable!("new docking split");
                        };
                        let incoming = if matches!(edge, Edge::Left | Edge::Top) {
                            0
                        } else {
                            1
                        };
                        let Node::Tabs { mut panels, .. } = children.remove(incoming) else {
                            unreachable!("incoming tabs");
                        };
                        recovered = panels.pop();
                        children.pop().expect("original target")
                    }),
                )
            });
            let panel = recovered.expect("incoming panel");
            self.insert_panel(group, panel, Some(old_index), old_active);
            return false;
        }
        self.root = self.root.take().and_then(Node::normalize);
        self.next_id = next_id;
        true
    }

    /// Move one absolute cumulative content boundary. Neighboring boundaries
    /// and the allocator remain exactly unchanged; equal defaults materialize
    /// only after a valid edit.
    pub fn set_boundary(&mut self, split_id: u64, index: usize, fraction: f64) -> bool {
        if !fraction.is_finite() {
            return false;
        }
        let Some(Node::Split {
            children,
            boundaries,
            ..
        }) = self.root.as_mut().and_then(|root| root.find_mut(split_id))
        else {
            return false;
        };
        let count = children.len();
        if index >= count.saturating_sub(1)
            || fraction <= boundary_at(boundaries, count, index)
            || fraction >= boundary_at(boundaries, count, index + 2)
        {
            return false;
        }
        if boundaries.is_empty() {
            boundaries.extend((1..count).map(|i| i as f64 / count as f64));
        }
        boundaries[index] = fraction;
        true
    }

    /// Reconcile intended post-edit outer node sizes with the normalized tree.
    /// The caller adjusts captured measurements for the edit's new/removed
    /// gutters. Absent nodes are ignored; incompletely measured splits retain
    /// their proportions. This runs after edits, never during rendering.
    pub fn preserve_region_sizes(
        &mut self,
        sizes: &std::collections::HashMap<u64, (f64, f64)>,
        gutter: f64,
    ) {
        fn reconcile(
            node: &mut Node,
            sizes: &std::collections::HashMap<u64, (f64, f64)>,
            gutter: f64,
        ) {
            let Node::Split {
                id,
                axis,
                children,
                boundaries,
            } = node
            else {
                return;
            };
            let dimension = |size: &(f64, f64)| {
                if *axis == Axis::Horizontal {
                    size.0
                } else {
                    size.1
                }
            };
            let content = sizes
                .get(id)
                .map(|size| dimension(size) - gutter * children.len().saturating_sub(1) as f64);
            if content.is_some_and(|length| length.is_finite() && length > 0.0) {
                let total = children.iter().try_fold(0.0, |sum, child| {
                    let length = dimension(sizes.get(&child.id())?);
                    (length.is_finite() && length > 0.0).then_some(sum + length)
                });
                if let Some(total) = total.filter(|total| total.is_finite() && *total > 0.0) {
                    let mut cumulative = 0.0;
                    let mut previous = 0.0;
                    let representable =
                        children
                            .iter()
                            .take(children.len().saturating_sub(1))
                            .all(|child| {
                                cumulative += dimension(&sizes[&child.id()]);
                                let fraction = cumulative / total;
                                let valid = fraction > previous && fraction < 1.0;
                                previous = fraction;
                                valid
                            });
                    // Normalize the intended spans together to absorb rounding
                    // differences between parent and measured child extents.
                    if representable {
                        boundaries.clear();
                        boundaries.reserve(children.len().saturating_sub(1));
                        cumulative = 0.0;
                        for child in children.iter().take(children.len().saturating_sub(1)) {
                            cumulative += dimension(&sizes[&child.id()]);
                            boundaries.push(cumulative / total);
                        }
                    }
                }
            }
            for child in children {
                reconcile(child, sizes, gutter);
            }
        }
        if let Some(root) = &mut self.root {
            reconcile(root, sizes, gutter);
        }
    }

    pub fn activate(&mut self, panel_id: u64) -> bool {
        let Some(group) = self
            .root
            .as_ref()
            .and_then(|root| root.panel_group(panel_id))
            .map(Node::id)
        else {
            return false;
        };
        let Some(Node::Tabs { active, .. }) =
            self.root.as_mut().and_then(|root| root.find_mut(group))
        else {
            unreachable!("panel group");
        };
        *active = panel_id;
        true
    }

    fn panel_mut(&mut self, id: u64) -> Option<&mut Panel> {
        let group = self.root.as_ref()?.panel_group(id)?.id();
        let Node::Tabs { panels, .. } = self.root.as_mut()?.find_mut(group)? else {
            return None;
        };
        panels.iter_mut().find(|panel| panel.id == id)
    }

    pub fn set_tab_bar_visible(&mut self, panel_id: u64, visible: bool) -> bool {
        let Some(panel) = self.panel_mut(panel_id) else {
            return false;
        };
        panel.show_tab_bar = visible;
        true
    }

    pub(super) fn initialize_panel_options(
        &mut self,
        visualizer: AudioVisualizerOptions,
        artwork: ArtworkOptions,
    ) -> bool {
        fn initialize(
            node: &mut Node,
            visualizer: AudioVisualizerOptions,
            artwork: ArtworkOptions,
        ) -> bool {
            let mut changed = false;
            match node {
                Node::Split { children, .. } => {
                    for child in children {
                        changed |= initialize(child, visualizer, artwork);
                    }
                }
                Node::Tabs { panels, .. } => {
                    for panel in panels {
                        match panel.kind.as_str() {
                            "audio_visualizer" if panel.audio_visualizer.is_none() => {
                                panel.audio_visualizer = Some(visualizer);
                                changed = true;
                            }
                            "artwork" if panel.artwork.is_none() => {
                                panel.artwork = Some(artwork);
                                changed = true;
                            }
                            _ => {}
                        }
                    }
                }
            }
            changed
        }
        self.root
            .as_mut()
            .is_some_and(|root| initialize(root, visualizer, artwork))
    }

    pub fn audio_visualizer_options(&self, id: u64) -> Option<AudioVisualizerOptions> {
        let Node::Tabs { panels, .. } = self.root.as_ref()?.panel_group(id)? else {
            return None;
        };
        panels
            .iter()
            .find(|panel| panel.id == id && panel.kind == "audio_visualizer")?
            .audio_visualizer
    }

    pub fn set_audio_visualizer_options(
        &mut self,
        id: u64,
        options: AudioVisualizerOptions,
    ) -> bool {
        let Some(panel) = self
            .panel_mut(id)
            .filter(|panel| panel.kind == "audio_visualizer")
        else {
            return false;
        };
        panel.audio_visualizer = Some(options);
        true
    }

    pub fn artwork_options(&self, id: u64) -> Option<ArtworkOptions> {
        let Node::Tabs { panels, .. } = self.root.as_ref()?.panel_group(id)? else {
            return None;
        };
        panels
            .iter()
            .find(|panel| panel.id == id && panel.kind == "artwork")?
            .artwork
    }

    pub fn set_artwork_options(&mut self, id: u64, options: ArtworkOptions) -> bool {
        if !options.period_seconds.is_finite() || options.period_seconds <= 0.0 {
            return false;
        }
        let Some(panel) = self.panel_mut(id).filter(|panel| panel.kind == "artwork") else {
            return false;
        };
        panel.artwork = Some(options);
        true
    }

    pub fn contains_panel(&self, panel_id: u64) -> bool {
        self.root
            .as_ref()
            .is_some_and(|root| root.panel_group(panel_id).is_some())
    }

    pub(super) fn is_panel_active(&self, panel_id: u64) -> bool {
        matches!(
            self.root.as_ref().and_then(|root| root.panel_group(panel_id)),
            Some(Node::Tabs { active, .. }) if *active == panel_id
        )
    }

    pub fn active_panels(&self) -> Vec<&Panel> {
        let mut panels = Vec::new();
        if let Some(root) = &self.root {
            root.visit_panels(true, &mut |panel| panels.push(panel));
        }
        panels
    }

    #[cfg(test)]
    pub fn panels(&self) -> Vec<&Panel> {
        let mut panels = Vec::new();
        if let Some(root) = &self.root {
            root.visit_panels(false, &mut |panel| panels.push(panel));
        }
        panels
    }

    pub fn validate(&self) -> std::result::Result<(), String> {
        fn record(
            id: u64,
            next_id: u64,
            ids: &mut HashSet<u64>,
        ) -> std::result::Result<(), String> {
            if id == 0 || id >= next_id {
                return Err(format!("invalid layout ID {id} for next_id {next_id}"));
            }
            if !ids.insert(id) {
                return Err(format!("duplicate layout ID {id}"));
            }
            Ok(())
        }
        fn visit(
            node: &Node,
            depth: usize,
            next_id: u64,
            ids: &mut HashSet<u64>,
        ) -> std::result::Result<(), String> {
            record(node.id(), next_id, ids)?;
            match node {
                Node::Split {
                    axis,
                    children,
                    boundaries,
                    ..
                } => {
                    if depth >= MAX_SPLIT_DEPTH {
                        return Err(format!("split depth exceeds {MAX_SPLIT_DEPTH}"));
                    }
                    if children.len() < 2 {
                        return Err("split must have at least two children".into());
                    }
                    if !valid_boundaries(boundaries, children.len()) {
                        return Err("invalid split boundaries".into());
                    }
                    for child in children {
                        if matches!(child, Node::Split { axis: child_axis, .. } if child_axis == axis)
                        {
                            return Err("same-axis split children must be flattened".into());
                        }
                        visit(child, depth + 1, next_id, ids)?;
                    }
                }
                Node::Tabs { panels, active, .. } => {
                    if panels.is_empty() {
                        return Err("tab group must not be empty".into());
                    }
                    for panel in panels {
                        record(panel.id, next_id, ids)?;
                        if panel.audio_visualizer.is_some() && panel.kind != "audio_visualizer" {
                            return Err("visualizer options on a non-visualizer panel".into());
                        }
                    }
                    if !panels.iter().any(|panel| panel.id == *active) {
                        return Err("invalid active panel ID".into());
                    }
                }
            }
            Ok(())
        }
        if self.next_id == 0 {
            return Err("next_id must be nonzero".into());
        }
        if let Some(root) = &self.root {
            visit(root, 0, self.next_id, &mut HashSet::new())?;
        }
        Ok(())
    }
}

impl Default for LayoutSet {
    fn default() -> Self {
        Self {
            active: "Default".into(),
            layouts: Arc::new(
                LayoutTemplate::ALL
                    .into_iter()
                    .map(|template| (template.name().into(), Arc::new(template.layout())))
                    .collect(),
            ),
        }
    }
}

impl LayoutSet {
    /// Compare only file content; equality does not replace snapshot validation.
    fn persisted_eq(&self, other: &Self) -> bool {
        self.active == other.active
            && (Arc::ptr_eq(&self.layouts, &other.layouts)
                || (self.layouts.len() == other.layouts.len()
                    && self.layouts.iter().zip(other.layouts.iter()).all(
                        |((name, layout), (other_name, other_layout))| {
                            name == other_name
                                && (Arc::ptr_eq(layout, other_layout)
                                    || serialized::roots_eq(
                                        layout.root.as_ref(),
                                        other_layout.root.as_ref(),
                                    ))
                        },
                    )))
    }

    pub fn current(&self) -> &Layout {
        self.layouts
            .get(self.active.as_ref())
            .expect("active layout exists")
    }
    pub fn current_mut(&mut self) -> &mut Layout {
        Arc::make_mut(
            Arc::make_mut(&mut self.layouts)
                .get_mut(self.active.as_ref())
                .expect("active layout exists"),
        )
    }
    pub fn active_name(&self) -> &str {
        &self.active
    }
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.layouts.keys().map(String::as_str)
    }

    /// Edit mode is window-local, just as a fresh load starts every tree locked.
    pub(super) fn reset_edit_mode(&mut self) {
        if self.layouts.values().any(|layout| !layout.locked) {
            for layout in Arc::make_mut(&mut self.layouts).values_mut() {
                if !layout.locked {
                    Arc::make_mut(layout).locked = true;
                }
            }
        }
    }

    pub(super) fn unused_name<'a>(&self, name: &'a str) -> Result<&'a str> {
        let name = checked_name(name)?;
        if self.layouts.contains_key(name) {
            return Err(anyhow!("layout {name:?} already exists"));
        }
        Ok(name)
    }

    pub(super) fn selectable_name<'a>(&self, name: &'a str) -> Result<&'a str> {
        let name = checked_name(name)?;
        if !self.layouts.contains_key(name) {
            return Err(anyhow!("layout {name:?} does not exist"));
        }
        Ok(name)
    }

    pub fn select(&mut self, name: &str) -> Result<()> {
        let name = self.selectable_name(name)?;
        if self.active.as_ref() != name {
            self.active = name.into();
        }
        Ok(())
    }

    pub fn duplicate(&mut self, name: &str) -> Result<()> {
        let name = self.unused_name(name)?.to_owned();
        let copy = Arc::clone(
            self.layouts
                .get(self.active.as_ref())
                .expect("active layout exists"),
        );
        Arc::make_mut(&mut self.layouts).insert(name.clone(), copy);
        self.active = name.into();
        Ok(())
    }

    pub fn rename(&mut self, name: &str) -> Result<()> {
        let name = checked_name(name)?;
        if name == self.active.as_ref() {
            return Ok(());
        }
        let name = self.unused_name(name)?.to_owned();
        let layouts = Arc::make_mut(&mut self.layouts);
        let layout = layouts
            .remove(self.active.as_ref())
            .expect("active layout exists");
        layouts.insert(name.clone(), layout);
        self.active = name.into();
        Ok(())
    }

    fn removable_name<'a>(&self, name: &'a str) -> Result<&'a str> {
        let name = checked_name(name)?;
        if name == self.active.as_ref() {
            return Err(anyhow!("cannot remove the current layout"));
        }
        if !self.layouts.contains_key(name) {
            return Err(anyhow!("layout {name:?} does not exist"));
        }
        Ok(name)
    }

    pub fn remove(&mut self, name: &str) -> Result<()> {
        let name = self.removable_name(name)?;
        Arc::make_mut(&mut self.layouts).remove(name);
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        if self.layouts.is_empty() {
            return Err(anyhow!("layout collection is empty"));
        }
        if !self.layouts.contains_key(self.active.as_ref()) {
            return Err(anyhow!("active layout does not exist"));
        }
        for (name, layout) in self.layouts.iter() {
            if checked_name(name)? != name {
                return Err(anyhow!("layout name is not trimmed"));
            }
            layout.validate().map_err(|error| anyhow!(error))?;
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let file = rivu_utils::regular_file::open_regular_file(path)
            .with_context(|| format!("opening layout {}", path.display()))?;
        let input: serialized::Input = serde_json::from_reader(BufReader::new(file))
            .with_context(|| format!("decoding layout {}", path.display()))?;
        input
            .into_set()
            .with_context(|| format!("invalid layout {}", path.display()))
    }

    /// Worker-only atomic replacement. Validation and serialization must never
    /// run in an interactive GUI callback. Failure preserves the previous file.
    fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let name = path
            .file_name()
            .ok_or_else(|| anyhow!("layout path has no filename"))?;
        fs::create_dir_all(parent)
            .with_context(|| format!("creating layout directory {}", parent.display()))?;
        static TEMP_ID: AtomicU64 = AtomicU64::new(1);
        let (temporary, file) = loop {
            let mut temporary_name = name.to_os_string();
            temporary_name.push(format!(
                ".{}.{}.tmp",
                std::process::id(),
                TEMP_ID.fetch_add(1, Ordering::Relaxed)
            ));
            let temporary = parent.join(temporary_name);
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
            {
                Ok(file) => break (temporary, file),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error).context("creating temporary layout"),
            }
        };
        let result = (|| -> Result<()> {
            let mut writer = BufWriter::new(file);
            serde_json::to_writer_pretty(&mut writer, &serialized::View::from(self))
                .context("encoding layouts")?;
            writer.write_all(b"\n")?;
            writer.flush().context("flushing layouts")?;
            drop(writer);
            fs::rename(&temporary, path)
                .with_context(|| format!("replacing layout {}", path.display()))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
}

#[cfg(test)]
mod tests;
