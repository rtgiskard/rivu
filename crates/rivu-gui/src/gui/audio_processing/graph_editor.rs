//! Core owns the graph; this view retains drafts, selection, viewport and undo.
//! Each field input owns its draft, including when its node is not visible.
use super::*;
use rivu_format::config::processing_graph::{
    EqImplementation, GraphEdit, GraphNode, GraphNodeKind, GraphPort, ProcessingGraph,
};
use rivu_protocol::model::GraphExecutionMode;

mod workbench;
use workbench::{WorkbenchChoice, WorkbenchMenu, WorkbenchPanel};

mod inspector;
use inspector::{DraftStamp, SubmittedField};
mod fields;
pub(super) use fields::{GraphField, NodeField, node_fields};

const NODE_WIDTH: f32 = 220.;
const HEADER: f32 = 36.;
const PORT_ROW: f32 = 28.;
const HISTORY_LIMIT: usize = 64;
// Match GPUI's drag slop in screen pixels, independent of graph zoom.
const NODE_DRAG_THRESHOLD_PX: f64 = 2.;
// The smallest nonzero scale that can reach GPUI's f32 pixel boundary.
const MIN_GRAPH_ZOOM: f64 = f32::from_bits(1) as f64;

#[derive(Clone, Copy)]
enum HistoryAction {
    Edit,
    Undo,
    Redo,
}

struct PendingEdit {
    before: ProcessingGraph,
    action: HistoryAction,
    submitted: Vec<SubmittedField>,
    equalizer_submitted: Option<super::equalizer_editor::NodeEqualizerSubmission>,
    equalizer_target: Option<u64>,
    accepted: bool,
    observed: bool,
    observation_after: Option<u64>,
    select_after: Option<u64>,
}

/// World coordinates remain f64 until the final pixel/configuration boundary.
/// Keeping a world origin separate from its screen offset preserves card-sized
/// differences even when every persisted node is near the end of the f32 range.
#[derive(Clone, Copy, Debug)]
struct GraphView {
    origin: [f64; 2],
    pan: [f64; 2],
    zoom: f64,
}

impl Default for GraphView {
    fn default() -> Self {
        Self {
            origin: [0.; 2],
            pan: [24.; 2],
            zoom: 1.,
        }
    }
}

impl GraphView {
    fn screen(self, position: [f64; 2], local: [f64; 2]) -> [f64; 2] {
        std::array::from_fn(|axis| {
            (position[axis] - self.origin[axis]) * self.zoom
                + self.pan[axis]
                + local[axis] * self.zoom
        })
    }

    fn placement(self, screen: [f64; 2], local: [f64; 2]) -> [f32; 2] {
        graph_stored_position(std::array::from_fn(|axis| {
            self.origin[axis] + (screen[axis] - self.pan[axis]) / self.zoom - local[axis]
        }))
    }

    fn zoom_to(&mut self, zoom: f64, anchor: [f64; 2]) {
        let zoom = zoom.clamp(MIN_GRAPH_ZOOM, 2.);
        // Use the nearest representable world point to the anchor as the new
        // origin before scaling. Otherwise a zoom from a tiny fitted scale can
        // turn two cancelling screen terms into enormous translations again.
        let origin = self.placement(anchor, [0.; 2]).map(f64::from);
        self.pan = self.screen(origin, [0.; 2]);
        self.origin = origin;
        let ratio = zoom / self.zoom;
        self.pan =
            std::array::from_fn(|axis| anchor[axis] + (self.pan[axis] - anchor[axis]) * ratio);
        self.zoom = zoom;
    }

    fn dragged(self, origin: [f64; 2], delta: [f64; 2]) -> [f64; 2] {
        graph_stored_position(std::array::from_fn(|axis| {
            origin[axis] + delta[axis] / self.zoom
        }))
        .map(f64::from)
    }
}

fn graph_stored_position(position: [f64; 2]) -> [f32; 2] {
    // Preserve the full persisted range. Previews and placements use exactly
    // representable f32 positions, rather than casts that can overflow.
    position.map(|coordinate| coordinate.clamp(-f64::from(f32::MAX), f64::from(f32::MAX)) as f32)
}

/// Clip in screen-space f64 before handing coordinates to GPUI. Subdivision
/// preserves the cubic, unlike clamping its far-away endpoints to the canvas.
fn clipped_graph_curve(
    curve: [[f64; 2]; 4],
    clip: [[f64; 2]; 2],
    emit: &mut impl FnMut([[f64; 2]; 4]),
) {
    let min: [f64; 2] =
        std::array::from_fn(|axis| curve.iter().map(|p| p[axis]).fold(f64::INFINITY, f64::min));
    let max: [f64; 2] = std::array::from_fn(|axis| {
        curve
            .iter()
            .map(|p| p[axis])
            .fold(f64::NEG_INFINITY, f64::max)
    });
    if (0..2).any(|axis| max[axis] < clip[0][axis] || min[axis] > clip[1][axis]) {
        return;
    }
    if (0..2).all(|axis| min[axis] >= clip[0][axis] && max[axis] <= clip[1][axis]) {
        emit(curve);
        return;
    }
    if (max[0] - min[0]).max(max[1] - min[1]) <= 0.25 {
        // A boundary fragment is at most a quarter pixel; its projection has
        // the same subpixel error and keeps every emitted control point inside.
        emit(
            curve.map(|p| std::array::from_fn(|axis| p[axis].clamp(clip[0][axis], clip[1][axis]))),
        );
        return;
    }
    let midpoint = |a: [f64; 2], b: [f64; 2]| std::array::from_fn(|axis| (a[axis] + b[axis]) * 0.5);
    let a = midpoint(curve[0], curve[1]);
    let b = midpoint(curve[1], curve[2]);
    let c = midpoint(curve[2], curve[3]);
    let d = midpoint(a, b);
    let e = midpoint(b, c);
    let middle = midpoint(d, e);
    clipped_graph_curve([curve[0], a, d, middle], clip, emit);
    clipped_graph_curve([middle, e, c, curve[3]], clip, emit);
}

pub(super) struct GraphPointer {
    pub(super) panel: u64,
    start: Point<Pixels>,
    click_count: usize,
    dragged: bool,
    origin: [f64; 2],
    node: Option<u64>,
    preview: [f64; 2],
    bounds: Bounds<Pixels>,
    geometry: WindowGeometry,
    epoch: u64,
    revision: u64,
    button: MouseButton,
    _subscriptions: [Subscription; 2],
}

pub(super) struct GraphEditorState {
    pub(super) selected: Option<u64>,
    connecting: Option<GraphPort>,
    highlight_connection: Option<GraphPort>,
    target_port: u16,
    view: GraphView,
    mode: GraphExecutionMode,
    revision: Option<u64>,
    fields_revision: Option<(u64, u64)>,
    undo: VecDeque<ProcessingGraph>,
    redo: VecDeque<ProcessingGraph>,
    pending: Option<PendingEdit>,
    pub(super) pointer: Option<GraphPointer>,
    pub(super) first_click_target: Option<(u64, u64)>,
    pub(super) bounds: MeasuredGraph,
    draft_stamps: HashMap<FieldKey, DraftStamp>,
    draft_generation: u64,
    field_errors: HashMap<FieldKey, String>,
    expanded_backends: std::collections::HashSet<u64>,
    workbench: WorkbenchPanel,
    workbench_choices: rivu_ui::ChoiceState<WorkbenchChoice>,
    workbench_menu: Option<(u64, WorkbenchMenu)>,
    workbench_anchor: Cell<Option<Bounds<Pixels>>>,
}

impl Default for GraphEditorState {
    fn default() -> Self {
        Self {
            selected: None,
            connecting: None,
            highlight_connection: None,
            target_port: 0,
            view: GraphView::default(),
            mode: GraphExecutionMode::Auto,
            revision: None,
            undo: VecDeque::new(),
            fields_revision: None,
            redo: VecDeque::new(),
            pending: None,
            pointer: None,
            first_click_target: None,
            bounds: Rc::new(Cell::new(None)),
            draft_stamps: HashMap::new(),
            draft_generation: 0,
            field_errors: HashMap::new(),
            expanded_backends: std::collections::HashSet::new(),
            workbench: WorkbenchPanel::default(),
            workbench_choices: rivu_ui::ChoiceState::default(),
            workbench_menu: None,
            workbench_anchor: Cell::new(None),
        }
    }
}

impl GraphEditorState {
    pub(super) fn selected_output(&self) -> Option<GraphPort> {
        self.selected.map(|node| GraphPort {
            node,
            port: self.target_port,
        })
    }

    pub(super) fn equalizer_dependencies(&self) -> (bool, bool) {
        // Stamps are retired with their dirty fields. Availability depends on
        // draft presence, not every edit to an already-dirty field's text.
        (self.pending.is_some(), !self.draft_stamps.is_empty())
    }
}

pub(super) fn node_label(kind: &GraphNodeKind) -> &'static str {
    match kind {
        GraphNodeKind::Source => "processing-source",
        GraphNodeKind::Equalizer { .. } => "processing-equalizer",
        GraphNodeKind::Denoise { .. } => "processing-restoration",
        GraphNodeKind::Speech { .. } => "processing-speech",
        GraphNodeKind::Separate { .. } => "processing-separation",
        GraphNodeKind::Mix { .. } => "processing-mix",
        GraphNodeKind::Output => "processing-graph-output",
    }
}

fn node_height(kind: &GraphNodeKind) -> f32 {
    HEADER + PORT_ROW * kind.inputs().max(kind.outputs()) as f32 + 12.
}

impl AudioProcessing {
    fn graph_output_label(&self, kind: &GraphNodeKind, port: usize) -> String {
        if matches!(kind, GraphNodeKind::Separate { .. }) {
            self.tr(if port == 0 {
                "processing-graph-vocals"
            } else {
                "processing-graph-accompaniment"
            })
            .to_string()
        } else {
            format!("PCM {}", port + 1)
        }
    }

    pub(super) fn graph_busy(&self) -> bool {
        self.graph_editor.pending.is_some() || self.pending > 0
    }

    pub(super) fn graph_collecting_equalizer_input(&self) -> Option<(u64, u64)> {
        let pending = self.graph_editor.pending.as_ref()?;
        pending
            .equalizer_submitted
            .as_ref()?
            .field_submit
            .then_some(())?;
        Some((pending.equalizer_target?, pending.before.revision))
    }

    pub(super) fn reconcile_graph(&mut self, cx: &mut Context<Self>) {
        let mut equalizer_completed = None;
        let mut pending_completed = false;
        let revision = self.state.system.config.processing_graph.revision;
        let revision_changed = self.graph_editor.revision != Some(revision);
        if revision_changed {
            if matches!(self.model_panel, Some(super::ModelMenuTarget::Graph { .. })) {
                self.close_model_menu(cx);
            }
            self.graph_editor.pointer = None;
            self.graph_editor.first_click_target = None;
            if self.graph_editor.pending.is_none() && self.graph_editor.revision.is_some() {
                self.graph_editor.undo.clear();
                self.graph_editor.redo.clear();
            }
            self.graph_editor.revision = Some(revision);
        }
        let graph = &self.state.system.config.processing_graph;
        // An unavailable ACK read cannot attribute a later revision to this edit.
        // Retire on the next publication, but preserve drafts and discard history
        // rather than inventing an undo entry or replaying the mutation.
        if self.graph_editor.pending.as_ref().is_some_and(|pending| {
            pending
                .observation_after
                .is_some_and(|publication| self.state.system.revision > publication)
        }) {
            let pending = self
                .graph_editor
                .pending
                .take()
                .expect("pending graph edit");
            self.graph_editor.undo.clear();
            self.graph_editor.redo.clear();
            equalizer_completed = pending
                .equalizer_submitted
                .map(|submission| (submission, false));
            pending_completed = true;
        }
        if let Some(pending) = self.graph_editor.pending.as_ref()
            && pending.accepted
            && pending.observed
            && revision > pending.before.revision
        {
            pending_completed = true;
            let pending = self
                .graph_editor
                .pending
                .take()
                .expect("pending graph edit");
            let consecutive = revision == pending.before.revision + 1;
            equalizer_completed = pending
                .equalizer_submitted
                .map(|submission| (submission, consecutive));
            if consecutive {
                self.rebase_accepted_graph_equalizer_drafts(
                    &pending.before,
                    pending.equalizer_target,
                    cx,
                );
                if let Some(id) = pending.select_after {
                    self.graph_editor.selected = Some(id);
                    self.graph_editor.target_port = 0;
                }
                match pending.action {
                    HistoryAction::Edit => {
                        self.graph_editor.undo.push_back(pending.before);
                        self.graph_editor.redo.clear();
                    }
                    HistoryAction::Undo => {
                        self.graph_editor.undo.pop_back();
                        self.graph_editor.redo.push_back(pending.before);
                    }
                    HistoryAction::Redo => {
                        self.graph_editor.redo.pop_back();
                        self.graph_editor.undo.push_back(pending.before);
                    }
                }
                while self.graph_editor.undo.len() > HISTORY_LIMIT {
                    self.graph_editor.undo.pop_front();
                }
                while self.graph_editor.redo.len() > HISTORY_LIMIT {
                    self.graph_editor.redo.pop_front();
                }
                for stamp in self.graph_editor.draft_stamps.values_mut() {
                    if stamp.revision + 1 == revision {
                        stamp.revision = revision;
                    }
                }
                for submitted in pending.submitted {
                    if inspector::submission_current(
                        self.graph_editor.draft_stamps.get(&submitted.key),
                        &submitted,
                        self.fields
                            .get(&submitted.key)
                            .map(|field| field.input.read(cx).text()),
                    ) && let Some(field) = self.fields.get_mut(&submitted.key)
                    {
                        field.dirty = false;
                        self.graph_editor.draft_stamps.remove(&submitted.key);
                        self.graph_editor.field_errors.remove(&submitted.key);
                    }
                }
            } else {
                self.graph_editor.undo.clear();
                self.graph_editor.redo.clear();
            }
        }
        // ACK can arrive after the publication. Settle pending edits above even
        // when the revision was already observed; graph membership scans need
        // neither playback publications nor unchanged render passes.
        if !revision_changed && !pending_completed {
            return;
        }
        if self
            .graph_editor
            .selected
            .is_none_or(|id| !graph.nodes.iter().any(|n| n.id == id))
        {
            self.graph_editor.selected = graph.nodes.first().map(|n| n.id);
            self.graph_editor.target_port = 0;
        }
        if let Some(node) = graph
            .nodes
            .iter()
            .find(|node| Some(node.id) == self.graph_editor.selected)
            && usize::from(self.graph_editor.target_port) >= node.kind.outputs()
        {
            self.graph_editor.target_port = 0;
        }
        if self.graph_editor.connecting.is_some_and(|port| {
            graph
                .nodes
                .iter()
                .find(|node| node.id == port.node)
                .is_none_or(|node| usize::from(port.port) >= node.kind.outputs())
        }) {
            self.graph_editor.connecting = None;
        }
        if self
            .graph_editor
            .highlight_connection
            .is_some_and(|port| !graph.edges.iter().any(|edge| edge.to == port))
        {
            self.graph_editor.highlight_connection = None;
        }
        let selected = self.graph_editor.selected;
        self.fields.retain(|key, field| {
            let Some(id) = key.graph_node() else {
                return true;
            };
            graph
                .nodes
                .iter()
                .any(|node| matches!(key, FieldKey::Graph(binding) if binding.matches(node)))
                && (Some(id) == selected || field.dirty)
        });
        self.graph_editor
            .draft_stamps
            .retain(|key, _| self.fields.contains_key(key));
        self.graph_editor
            .field_errors
            .retain(|key, _| self.fields.contains_key(key));
        self.graph_editor
            .expanded_backends
            .retain(|id| graph.nodes.iter().any(|node| node.id == *id));
        self.sync_graph_fields(cx);
        if let Some((submission, accepted)) = equalizer_completed {
            self.finish_node_equalizer_submission(submission, accepted, cx);
        }
    }

    pub(super) fn graph_ack(
        &mut self,
        status: rivu_protocol::response::AckStatus,
        refreshed: bool,
        cx: &mut Context<Self>,
    ) {
        use rivu_protocol::response::AckStatus;
        let success = status == AckStatus::Succeeded;
        if let Some(pending) = self.graph_editor.pending.as_mut() {
            pending.accepted = success;
            pending.observed = refreshed;
            if !refreshed && matches!(status, AckStatus::Succeeded | AckStatus::Unknown) {
                // Include publications already available at ACK delivery in the
                // baseline: re-rendering cached state is not a fresh observation.
                pending.observation_after = Some(self.context.snapshot().system.revision);
                return;
            }
        }
        if !success && let Some(pending) = self.graph_editor.pending.take() {
            if status == AckStatus::Unknown
                || (status == AckStatus::Failed && !refreshed)
                || pending.before.revision != self.state.system.config.processing_graph.revision
            {
                self.graph_editor.undo.clear();
                self.graph_editor.redo.clear();
            }
            let error = self
                .error
                .clone()
                .unwrap_or_else(|| self.tr("processing-command-failed").to_string());
            for submitted in pending.submitted {
                if inspector::submission_current(
                    self.graph_editor.draft_stamps.get(&submitted.key),
                    &submitted,
                    self.fields
                        .get(&submitted.key)
                        .map(|field| field.input.read(cx).text()),
                ) {
                    self.graph_editor
                        .field_errors
                        .insert(submitted.key, error.clone());
                }
            }
            if let Some(submission) = pending.equalizer_submitted {
                self.finish_node_equalizer_submission(submission, false, cx);
            }
        }
        self.reconcile_graph(cx);
        self.reconcile_equalizers(cx);
    }

    pub(super) fn graph_edit(&mut self, edit: GraphEdit, cx: &mut Context<Self>) {
        self.graph_submit(edit, HistoryAction::Edit, Vec::new(), None, cx);
    }

    pub(super) fn graph_edit_equalizer(
        &mut self,
        edit: GraphEdit,
        submitted: Option<super::equalizer_editor::NodeEqualizerSubmission>,
        cx: &mut Context<Self>,
    ) {
        self.graph_submit(edit, HistoryAction::Edit, Vec::new(), submitted, cx);
    }

    fn graph_submit(
        &mut self,
        edit: GraphEdit,
        action: HistoryAction,
        submitted: Vec<SubmittedField>,
        equalizer_submitted: Option<super::equalizer_editor::NodeEqualizerSubmission>,
        cx: &mut Context<Self>,
    ) {
        // Preserve the revision that produced the intent; Core rejects stale edits.
        if self.graph_busy() {
            return;
        }
        let graph = self.state.system.config.processing_graph.clone();
        let expected_revision = graph.revision;
        let select_after = matches!(&edit, GraphEdit::Add { .. } | GraphEdit::Duplicate { .. })
            .then_some(graph.next_id);
        let equalizer_target = match &edit {
            GraphEdit::Replace {
                id,
                kind: GraphNodeKind::Equalizer { .. },
            } => Some(*id),
            _ => None,
        };
        self.graph_editor.pending = Some(PendingEdit {
            before: graph,
            action,
            submitted,
            equalizer_submitted,
            equalizer_target,
            accepted: false,
            observed: false,
            observation_after: None,
            select_after,
        });
        self.send(
            Command::ProcessingGraphEdit {
                expected_revision,
                edit: Box::new(edit),
            },
            cx,
        );
    }

    fn graph_history(&mut self, redo: bool, cx: &mut Context<Self>) {
        self.reconcile(self.context.snapshot(), cx);
        if self.graph_dirty_count(cx) > 0 {
            return;
        }
        let graph = if redo {
            self.graph_editor.redo.back()
        } else {
            self.graph_editor.undo.back()
        }
        .cloned();
        if let Some(graph) = graph {
            self.graph_submit(
                GraphEdit::ReplaceGraph { graph },
                if redo {
                    HistoryAction::Redo
                } else {
                    HistoryAction::Undo
                },
                Vec::new(),
                None,
                cx,
            );
        }
    }

    fn graph_select(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.graph_editor.selected != Some(id) {
            if matches!(self.model_panel, Some(super::ModelMenuTarget::Graph { .. })) {
                self.close_model_menu(cx);
            }
            for (key, field) in &mut self.fields {
                if key.graph_node().is_some_and(|node| node != id) {
                    field.retire(cx);
                }
            }
            self.graph_editor.selected = Some(id);
            self.graph_editor.target_port = 0;
        }
        self.sync_graph_fields(cx);
        cx.notify();
    }

    fn sync_graph_fields(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.graph_editor.selected else {
            self.graph_editor.fields_revision = None;
            self.fields
                .retain(|key, field| key.graph_node().is_none() || field.dirty);
            return;
        };
        let stamp = (self.state.system.config.processing_graph.revision, id);
        if self.graph_editor.fields_revision == Some(stamp) {
            return;
        }
        self.graph_editor.fields_revision = Some(stamp);
        let node = self
            .state
            .system
            .config
            .processing_graph
            .nodes
            .iter()
            .find(|n| Some(n.id) == self.graph_editor.selected)
            .cloned();
        let Some(node) = node else {
            return;
        };
        let fields = fields::node_fields(&node.kind);
        let mut active_keys = std::collections::HashSet::with_capacity(fields.size_hint().0);
        for field in fields {
            let text = field.text(&node.kind);
            let key = FieldKey::Graph(NodeField::new(&node, field));
            self.field(key, &self.graph_parameter_label(field), text, cx);
            active_keys.insert(key);
        }
        self.fields.retain(|key, field| match key.graph_node() {
            None => true,
            Some(node) if node == id => active_keys.contains(key),
            Some(_) => field.dirty,
        });
    }

    pub(super) fn graph_parameter_label(&self, field: GraphField) -> String {
        let label = self.tr(field.label()).to_string();
        match field {
            GraphField::MixGain(index)
            | GraphField::MixMuted(index)
            | GraphField::MixSolo(index) => {
                format!("{label} {}", index + 1)
            }
            GraphField::Denoise(field) => match field.group_label_id() {
                Some(group) => format!("{} · {label}", self.tr(group)),
                None => label,
            },
            _ => label,
        }
    }

    pub(super) fn apply_graph_field(&mut self, key: FieldKey, cx: &mut Context<Self>) {
        self.submit_graph_fields(vec![key], cx);
    }

    fn graph_add(&mut self, kind: GraphNodeKind, cx: &mut Context<Self>) {
        let viewport = self
            .graph_editor
            .bounds
            .get()
            .map(|(bounds, _)| [f32::from(bounds.size.width), f32::from(bounds.size.height)])
            .unwrap_or([600., 380.]);
        let position = self.graph_editor.view.placement(
            viewport.map(|coordinate| f64::from(coordinate) * 0.5),
            [
                f64::from(NODE_WIDTH) * 0.5,
                f64::from(node_height(&kind)) * 0.5,
            ],
        );
        self.graph_edit(GraphEdit::Add { kind, position }, cx);
    }

    fn graph_remove(&mut self, cx: &mut Context<Self>) {
        if self
            .graph_editor
            .selected
            .is_some_and(|id| self.graph_node_dirty_count(id, cx) > 0)
        {
            return;
        }
        if let Some(node) = self
            .state
            .system
            .config
            .processing_graph
            .nodes
            .iter()
            .find(|n| {
                Some(n.id) == self.graph_editor.selected && !matches!(n.kind, GraphNodeKind::Source)
            })
        {
            self.graph_edit(GraphEdit::Remove { id: node.id }, cx);
        }
    }

    fn graph_duplicate(&mut self, cx: &mut Context<Self>) {
        if self
            .graph_editor
            .selected
            .is_some_and(|id| self.graph_node_dirty_count(id, cx) > 0)
        {
            return;
        }
        if let Some(node) = self
            .state
            .system
            .config
            .processing_graph
            .nodes
            .iter()
            .find(|n| {
                Some(n.id) == self.graph_editor.selected && !matches!(n.kind, GraphNodeKind::Source)
            })
        {
            self.graph_edit(
                GraphEdit::Duplicate {
                    id: node.id,
                    position: [node.position[0] + 32., node.position[1] + 48.],
                },
                cx,
            );
        }
    }

    fn graph_connect(&mut self, port: GraphPort, output: bool, cx: &mut Context<Self>) {
        self.graph_select(port.node, cx);
        if output {
            self.graph_editor.connecting = Some(port);
            self.graph_editor.target_port = port.port;
            cx.notify();
        } else if let Some(from) = self.graph_editor.connecting.take() {
            self.graph_edit(GraphEdit::Connect { from, to: port }, cx);
        }
    }

    fn graph_position(&self, node: &GraphNode) -> [f64; 2] {
        self.graph_editor
            .pointer
            .as_ref()
            .filter(|p| p.node == Some(node.id))
            .map(|p| p.preview)
            .unwrap_or_else(|| node.position.map(f64::from))
    }

    fn graph_view(&self) -> GraphView {
        let mut view = self.graph_editor.view;
        if let Some(pointer) = self
            .graph_editor
            .pointer
            .as_ref()
            .filter(|p| p.node.is_none())
        {
            view.pan = pointer.preview;
        }
        view
    }

    fn graph_start_pointer(
        &mut self,
        panel: u64,
        node: Option<u64>,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A child port's default focus handler claims its press before the card.
        if node.is_some() && window.default_prevented() {
            return;
        }
        if self.graph_busy() && node.is_some() {
            return;
        }
        let Some((bounds, geometry)) = self.graph_editor.bounds.get() else {
            return;
        };
        if geometry != WindowGeometry::current(window, self.state.system.config.ui_scale) {
            return;
        }
        let origin = if let Some(id) = node {
            self.graph_select(id, cx);
            let Some(node) = self
                .state
                .system
                .config
                .processing_graph
                .nodes
                .iter()
                .find(|n| n.id == id)
            else {
                return;
            };
            node.position.map(f64::from)
        } else {
            self.graph_editor.view.pan
        };
        let subscriptions = [
            cx.observe_window_activation(window, |this, window, cx| {
                if !window.is_window_active() {
                    this.cancel_pointer(cx);
                }
            }),
            cx.observe_window_visibility(window, |this, visibility, _, cx| {
                if !matches!(visibility, WindowVisibility::Visible) {
                    this.cancel_pointer(cx);
                }
            }),
        ];
        self.graph_editor.pointer = Some(GraphPointer {
            panel,
            node,
            start: event.position,
            click_count: event.click_count,
            dragged: false,
            origin,
            preview: origin,
            bounds,
            geometry,
            epoch: self.geometry_epoch,
            revision: self.state.system.config.processing_graph.revision,
            button: event.button,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    fn graph_move_pointer(
        &mut self,
        position: Point<Pixels>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pointer) = self.graph_editor.pointer.as_mut() else {
            return;
        };
        if pointer.epoch != self.geometry_epoch
            || pointer.geometry
                != WindowGeometry::current(window, self.state.system.config.ui_scale)
            || pointer.revision != self.state.system.config.processing_graph.revision
        {
            self.cancel_pointer(cx);
            return;
        }
        let delta = [
            f64::from(f32::from(position.x)) - f64::from(f32::from(pointer.start.x)),
            f64::from(f32::from(position.y)) - f64::from(f32::from(pointer.start.y)),
        ];
        pointer.preview = if pointer.node.is_some() {
            if !pointer.dragged {
                if delta[0] * delta[0] + delta[1] * delta[1] <= NODE_DRAG_THRESHOLD_PX.powi(2) {
                    return;
                }
                pointer.dragged = true;
            }
            self.graph_editor.view.dragged(pointer.origin, delta)
        } else {
            std::array::from_fn(|axis| pointer.origin[axis] + delta[axis])
        };
        cx.notify();
    }

    fn graph_finish_pointer(
        &mut self,
        panel: u64,
        event: &MouseUpEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        // Consume the previous click even when a port or background owns this release.
        let previous = if event.button == MouseButton::Left
            && self.graph_editor.workbench.panel == Some(panel)
        {
            self.graph_editor.first_click_target.take()
        } else {
            None
        };
        if !self
            .graph_editor
            .pointer
            .as_ref()
            .is_some_and(|p| p.panel == panel && p.button == event.button)
        {
            return;
        }
        self.graph_move_pointer(event.position, window, cx);
        let Some(pointer) = self.graph_editor.pointer.take() else {
            return;
        };
        match pointer.node {
            None => self.graph_editor.view.pan = pointer.preview,
            Some(id) if pointer.preview != pointer.origin => self.graph_edit(
                GraphEdit::Move {
                    id,
                    position: graph_stored_position(pointer.preview),
                },
                cx,
            ),
            Some(id) if !pointer.dragged => {
                let target = (panel, id);
                match pointer.click_count {
                    1 => self.graph_editor.first_click_target = Some(target),
                    2 if previous == Some(target) => {
                        if self.graph_editor.selected != Some(id) {
                            self.graph_select(id, cx);
                        }
                        self.show_graph_node_settings();
                    }
                    _ => {}
                }
            }
            Some(_) => {}
        }
        cx.notify();
    }

    fn graph_pointer_handlers(weak: WeakEntity<Self>, panel: u64, window: &mut Window) {
        let entity = weak.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Capture {
                let _ = entity.update(cx, |this, cx| {
                    if this
                        .graph_editor
                        .pointer
                        .as_ref()
                        .is_some_and(|p| p.panel == panel)
                    {
                        if this
                            .graph_editor
                            .pointer
                            .as_ref()
                            .is_some_and(|pointer| event.pressed_button == Some(pointer.button))
                        {
                            this.graph_move_pointer(event.position, window, cx);
                        } else {
                            this.cancel_pointer(cx);
                        }
                        window.prevent_default();
                    }
                });
            }
        });
        let entity = weak.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if phase == DispatchPhase::Capture {
                let _ = entity.update(cx, |this, cx| {
                    this.graph_finish_pointer(panel, event, window, cx);
                });
            }
        });
        window.on_mouse_event(move |_: &MouseExitEvent, phase, _, cx| {
            if phase == DispatchPhase::Capture {
                let _ = weak.update(cx, |this, cx| this.cancel_pointer(cx));
            }
        });
    }

    fn graph_zoom(&mut self, factor: f32, anchor: [f32; 2], cx: &mut Context<Self>) {
        self.cancel_pointer(cx);
        let old = self.graph_editor.view.zoom;
        // Fit can legitimately be below the ordinary interactive minimum. Keep
        // relative zoom relative instead of jumping straight back to 35%.
        let minimum = if old < 0.35 { MIN_GRAPH_ZOOM } else { 0.35 };
        let next = (old * f64::from(factor)).clamp(minimum, 2.);
        self.graph_zoom_to(next, anchor, cx);
    }

    fn graph_zoom_to(&mut self, zoom: f64, anchor: [f32; 2], cx: &mut Context<Self>) {
        self.graph_editor.view.zoom_to(zoom, anchor.map(f64::from));
        cx.notify();
    }

    fn graph_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.platform {
            match key {
                "z" => self.graph_history(modifiers.shift, cx),
                "y" => self.graph_history(true, cx),
                "d" => self.graph_duplicate(cx),
                _ => return,
            }
        } else {
            match key {
                "escape" => {
                    self.cancel_pointer(cx);
                    self.graph_editor.connecting = None;
                    cx.notify();
                }
                "delete" | "backspace" => self.graph_remove(cx),
                "+" | "=" => self.graph_zoom(1.2, [250., 160.], cx),
                "-" => self.graph_zoom(1. / 1.2, [250., 160.], cx),
                "home" => {
                    self.cancel_pointer(cx);
                    self.graph_editor.view = GraphView::default();
                    cx.notify();
                }
                "left" | "right" | "up" | "down" => {
                    let step = if modifiers.shift { 40. } else { 10. };
                    let delta = match key {
                        "left" => [-step, 0.],
                        "right" => [step, 0.],
                        "up" => [0., -step],
                        _ => [0., step],
                    };
                    if modifiers.alt {
                        self.cancel_pointer(cx);
                        self.graph_editor.view.pan[0] += f64::from(delta[0]);
                        self.graph_editor.view.pan[1] += f64::from(delta[1]);
                        cx.notify();
                    } else if let Some(node) = self
                        .state
                        .system
                        .config
                        .processing_graph
                        .nodes
                        .iter()
                        .find(|n| Some(n.id) == self.graph_editor.selected)
                    {
                        self.graph_edit(
                            GraphEdit::Move {
                                id: node.id,
                                position: [
                                    node.position[0] + delta[0],
                                    node.position[1] + delta[1],
                                ],
                            },
                            cx,
                        );
                    }
                }
                _ => return,
            }
        }
        cx.stop_propagation();
    }

    fn routing_canvas(
        &mut self,
        panel: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.bind_panel(panel, cx);
        self.graph_editor.workbench.panel = Some(panel);
        let focus = self
            .graph_editor
            .workbench
            .canvas_focus
            .get_or_insert_with(|| cx.focus_handle())
            .clone();
        let frame = self.workbench_input(panel);
        let key_frame = frame.clone();
        let pan_frame = frame.clone();
        let scroll_frame = frame.clone();
        let measure_frame = frame.clone();
        let theme = rivu_ui::theme::palette(cx);
        let graph = &self.state.system.config.processing_graph;
        let edges = graph.edges.clone();
        let highlighted = self.graph_editor.highlight_connection;
        let view = self.graph_view();
        let scaled = |length: f32| px((f64::from(length) * view.zoom) as f32);
        let measured = self.graph_editor.bounds.clone();
        let measure = measured.clone();
        let epoch = self.geometry_epoch;
        let scale = self.state.system.config.ui_scale;
        let weak = cx.entity().downgrade();
        let owner = weak.clone();
        // Cull against this render's window, not the shared last measurement.
        // The full viewport conservatively contains any visible canvas region
        // and is available on the first frame and immediately after resizing.
        let size = window.viewport_size();
        let viewport = [
            f64::from(f32::from(size.width)),
            f64::from(f32::from(size.height)),
        ];
        let mut nodes = Vec::with_capacity(graph.nodes.len());
        let mut positions = HashMap::new();
        for node in &graph.nodes {
            let id = node.id;
            let p = self.graph_position(node);
            positions.insert(id, p);
            let screen = view.screen(p, [0.; 2]);
            let dimensions = [
                f64::from(NODE_WIDTH) * view.zoom,
                f64::from(node_height(&node.kind)) * view.zoom,
            ];
            if (0..2)
                .any(|axis| screen[axis] > viewport[axis] || screen[axis] + dimensions[axis] < 0.)
            {
                continue;
            }
            let select_frame = frame.clone();
            let pointer_frame = frame.clone();
            let focus_fill = crate::gui::appearance::material::surface(cx).fill(theme.selected);
            let mut card = div()
                .id(SharedString::from(format!("graph-card-{panel}-{id}")))
                .debug_selector(move || format!("graph-card-{panel}-{id}"))
                .absolute()
                .left(px(screen[0] as f32))
                .top(px(screen[1] as f32))
                .w(scaled(NODE_WIDTH))
                .h(scaled(node_height(&node.kind)))
                .bg(rgb(theme.panel))
                .border_1()
                .border_color(rgb(if self.graph_editor.selected == Some(id) {
                    theme.accent
                } else {
                    theme.border
                }))
                .rounded_md()
                .tab_index(0)
                .tab_stop(true)
                .role(Role::Button)
                .focus(move |v| {
                    v.bg(rgb(theme.panel).blend(focus_fill))
                        .border_color(rgb(theme.accent))
                })
                .aria_label(SharedString::from(format!(
                    "{} #{id}",
                    self.tr(node_label(&node.kind))
                )))
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                    if !select_frame.current(this) {
                        return;
                    }
                    this.graph_select(id, cx);
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        cx.stop_propagation();
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event, window, cx| {
                        if pointer_frame.current(this) {
                            this.graph_start_pointer(panel, Some(id), event, window, cx);
                        }
                    }),
                )
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .w_full()
                        .h(scaled(HEADER))
                        .px(scaled(8.))
                        .flex()
                        .items_center()
                        .truncate()
                        .text_size(scaled(12.))
                        .child(rivu_ui::truncated_label(
                            ("graph-node-title", id),
                            format!("{} #{id}", self.tr(node_label(&node.kind))),
                        )),
                );
            for output in [false, true] {
                let count = if output {
                    node.kind.outputs()
                } else {
                    node.kind.inputs()
                };
                for port in 0..count {
                    let endpoint = GraphPort {
                        node: id,
                        port: port as u16,
                    };
                    let label = if output {
                        self.graph_output_label(&node.kind, port)
                    } else {
                        format!("PCM {}", port + 1)
                    };
                    let active = output && self.graph_editor.connecting == Some(endpoint);
                    let connect_frame = frame.clone();
                    let control = div()
                        .id(SharedString::from(format!(
                            "graph-port-{panel}-{id}-{output}-{port}"
                        )))
                        .debug_selector(move || format!("graph-port-{panel}-{id}-{output}-{port}"))
                        .absolute()
                        .top(scaled(HEADER + PORT_ROW * port as f32))
                        .h(scaled(PORT_ROW))
                        .max_w(scaled(NODE_WIDTH / 2.))
                        .px(scaled(4.))
                        .flex()
                        .items_center()
                        .gap(scaled(3.))
                        .text_size(scaled(11.))
                        .text_color(rgb(if active { theme.accent } else { theme.text }))
                        .when(output, |v| v.right_0().justify_end())
                        .when(!output, |v| v.left_0())
                        .tab_index(0)
                        .tab_stop(true)
                        .role(Role::Button)
                        .aria_label(SharedString::from(format!(
                            "{} #{id} · {} · {label}",
                            self.tr(node_label(&node.kind)),
                            self.tr(if output {
                                "processing-graph-port-out"
                            } else {
                                "processing-graph-port-in"
                            })
                        )))
                        .border_1()
                        .border_color(gpui::transparent_black())
                        .focus(move |v| v.bg(focus_fill).border_color(rgb(theme.accent)))
                        .when(!output, |view| view.child(div().flex_shrink_0().child("●")))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .child(rivu_ui::truncated_label("graph-port-label", label)),
                        )
                        .when(output, |view| view.child(div().flex_shrink_0().child("●")))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !connect_frame.current(this) {
                                return;
                            }
                            this.graph_connect(endpoint, output, cx);
                            cx.stop_propagation();
                        }));
                    card = card.child(control);
                }
            }
            nodes.push(card.into_any_element());
        }
        div()
            .id(("routing-canvas", panel))
            .relative()
            .w_full()
            .h_full()
            .min_h_0()
            .overflow_hidden()
            .bg(rgb(theme.bg).alpha(crate::gui::appearance::material::plot_background_alpha(cx)))
            .border_1()
            .border_color(rgb(theme.border))
            .tab_index(0)
            .tab_stop(true)
            .track_focus(&focus)
            .aria_label(self.tr("processing-routing-graph"))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                if !key_frame.current(this) {
                    return;
                }
                this.graph_key(event, cx);
                let key = event.keystroke.key.as_str();
                let editing =
                    if event.keystroke.modifiers.control || event.keystroke.modifiers.platform {
                        matches!(key, "d" | "y" | "z")
                    } else {
                        matches!(key, "delete" | "backspace")
                    };
                if editing {
                    // Editing may remove the focused card or select a new identity.
                    focus.focus(window, cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, event, window, cx| {
                    if pan_frame.current(this) {
                        this.graph_start_pointer(panel, None, event, window, cx);
                    }
                }),
            )
            .on_scroll_wheel(cx.listener(move |this, event: &ScrollWheelEvent, _, cx| {
                if !scroll_frame.current(this) {
                    return;
                }
                let delta = match event.delta {
                    ScrollDelta::Pixels(p) => [f32::from(p.x), f32::from(p.y)],
                    ScrollDelta::Lines(p) => [p.x * 24., p.y * 24.],
                };
                if event.modifiers.control {
                    let anchor = measured
                        .get()
                        .map(|(b, _)| {
                            [
                                f32::from(event.position.x - b.origin.x),
                                f32::from(event.position.y - b.origin.y),
                            ]
                        })
                        .unwrap_or([250., 160.]);
                    this.graph_zoom((delta[1] * 0.006).exp(), anchor, cx);
                } else {
                    this.cancel_pointer(cx);
                    this.graph_editor.view.pan[0] += f64::from(delta[0]);
                    this.graph_editor.view.pan[1] += f64::from(delta[1]);
                    cx.notify();
                }
                cx.stop_propagation();
            }))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let geometry = WindowGeometry::current(window, scale);
                        let _ = owner.update(cx, |this, cx| {
                            if !measure_frame.current(this) {
                                return;
                            }
                            measure.set(Some((bounds, geometry)));
                            if this.graph_editor.pointer.as_ref().is_some_and(|p| {
                                p.panel == panel
                                    && (p.bounds != bounds
                                        || p.geometry != geometry
                                        || p.epoch != epoch)
                            }) {
                                this.cancel_pointer(cx);
                            }
                        });
                        bounds
                    },
                    move |bounds, _, window, _| {
                        Self::graph_pointer_handlers(weak.clone(), panel, window);
                        let mut grid = PathBuilder::stroke(px(1.));
                        let spacing = 32. * view.zoom;
                        // Subpixel grid lines cannot be resolved and would make
                        // Fit over a large span iterate effectively forever.
                        if spacing >= 8. {
                            let mut x = (view.pan[0] - view.origin[0].rem_euclid(32.) * view.zoom)
                                .rem_euclid(spacing);
                            while x < f64::from(f32::from(bounds.size.width)) {
                                grid.move_to(point(bounds.left() + px(x as f32), bounds.top()));
                                grid.line_to(point(bounds.left() + px(x as f32), bounds.bottom()));
                                x += spacing;
                            }
                            let mut y = (view.pan[1] - view.origin[1].rem_euclid(32.) * view.zoom)
                                .rem_euclid(spacing);
                            while y < f64::from(f32::from(bounds.size.height)) {
                                grid.move_to(point(bounds.left(), bounds.top() + px(y as f32)));
                                grid.line_to(point(bounds.right(), bounds.top() + px(y as f32)));
                                y += spacing;
                            }
                        }
                        if let Ok(path) = grid.build() {
                            window.paint_path(path, rgb(theme.border));
                        }
                        for edge in &edges {
                            let (Some(from), Some(to)) =
                                (positions.get(&edge.from.node), positions.get(&edge.to.node))
                            else {
                                continue;
                            };
                            let a = view.screen(
                                *from,
                                [
                                    f64::from(NODE_WIDTH),
                                    f64::from(HEADER)
                                        + f64::from(PORT_ROW) * (f64::from(edge.from.port) + 0.5),
                                ],
                            );
                            let b = view.screen(
                                *to,
                                [
                                    0.,
                                    f64::from(HEADER)
                                        + f64::from(PORT_ROW) * (f64::from(edge.to.port) + 0.5),
                                ],
                            );
                            let reach = ((b[0] - a[0]).abs() * 0.5).max(40.);
                            let selected = highlighted == Some(edge.to);
                            let mut path = PathBuilder::stroke(px(if selected { 4. } else { 2. }));
                            let clip = [
                                [-4.; 2],
                                [
                                    f64::from(f32::from(bounds.size.width)) + 4.,
                                    f64::from(f32::from(bounds.size.height)) + 4.,
                                ],
                            ];
                            clipped_graph_curve(
                                [a, [a[0] + reach, a[1]], [b[0] - reach, b[1]], b],
                                clip,
                                &mut |curve| {
                                    let pixel = |p: [f64; 2]| {
                                        bounds.origin + point(px(p[0] as f32), px(p[1] as f32))
                                    };
                                    path.move_to(pixel(curve[0]));
                                    path.cubic_bezier_to(
                                        pixel(curve[3]),
                                        pixel(curve[1]),
                                        pixel(curve[2]),
                                    );
                                },
                            );
                            if let Ok(path) = path.build() {
                                window.paint_path(
                                    path,
                                    rgb(if selected {
                                        theme.highlight
                                    } else {
                                        theme.accent
                                    }),
                                );
                            }
                        }
                    },
                )
                .size_full(),
            )
            .children(nodes)
            .into_any_element()
    }

    fn graph_run_target(&mut self, output: bool, cx: &mut Context<Self>) {
        if !output
            && self.graph_editor.mode != GraphExecutionMode::Offline
            && self.state.system.config.processing_bypassed
        {
            self.error = Some(self.tr("processing-audition-bypassed").to_string());
            cx.notify();
            return;
        }
        if self.graph_busy()
            || self
                .state
                .system
                .processing
                .as_ref()
                .is_some_and(|task| !task.phase.is_terminal())
        {
            return;
        }
        let graph = &self.state.system.config.processing_graph;
        let node = if output {
            graph
                .nodes
                .iter()
                .find(|n| matches!(n.kind, GraphNodeKind::Output))
        } else {
            graph
                .nodes
                .iter()
                .find(|n| Some(n.id) == self.graph_editor.selected)
        };
        let (Some(node), Some(track)) = (node, self.input_track()) else {
            return;
        };
        let target = GraphPort {
            node: node.id,
            port: if output {
                0
            } else {
                self.graph_editor.target_port
            },
        };
        self.send(
            Command::ProcessingGraphRun {
                track_id: track.id,
                target,
                mode: self.graph_editor.mode,
            },
            cx,
        );
    }
}

#[cfg(test)]
mod tests;
