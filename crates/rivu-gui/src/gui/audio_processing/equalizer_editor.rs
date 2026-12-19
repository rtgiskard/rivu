//! One editor per explicit EQ target, reused by the window's processing panel.
//! Core owns committed parameters; editors retain drafts and cancellable pointer intent.
//! Gain and response-channel controls share a wrapping header above the editor body.
use super::*;
use crate::projection::EqualizerFormat;
use rivu_dsp::equalizer::config::{
    ChannelTarget, EqBand, EqualizerConfig, FilterKind, MAX_BANDS, MAX_FREQUENCY_RATE_RATIO,
};
use rivu_format::config::processing_graph::{
    EqImplementation, GraphEdit, GraphNodeKind, ProcessingGraph,
};
use rivu_protocol::model::EqBandEdit;
use rivu_ui::{Slider, SliderInput, SliderKey};

/// Realized-vs-target FIR gaps at least this large are shaded on the curve.
/// A display aid, not an audibility or acceptance threshold.
const FIR_DEVIATION_DB: f64 = 0.5;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum EqTarget {
    Monitor,
    Node(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum BandField {
    FrequencyHz,
    GainDb,
    Q,
    ShelfSlope,
    Stages,
    Channels,
}

#[derive(Clone)]
struct FieldControl {
    key: EqField,
    input: Entity<Input>,
    epoch: u64,
    revision: u64,
    format: EqFormat,
    geometry_epoch: u64,
}

impl BandField {
    fn name(self) -> &'static str {
        match self {
            Self::FrequencyHz => "frequency_hz",
            Self::GainDb => "gain_db",
            Self::Q => "q",
            Self::ShelfSlope => "shelf_slope",
            Self::Stages => "stages",
            Self::Channels => "channels",
        }
    }

    fn numeric_edit(self, value: f64) -> EqBandEdit {
        match self {
            Self::FrequencyHz => EqBandEdit::FrequencyHz(value),
            Self::GainDb => EqBandEdit::GainDb(value),
            Self::Q => EqBandEdit::Q(value),
            Self::ShelfSlope => EqBandEdit::ShelfSlope(value),
            Self::Stages => EqBandEdit::Stages(value as u8),
            Self::Channels => unreachable!("channels are not a numeric field"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum EqField {
    PreampDb,
    OutputGainDb,
    BandCount,
    Band(usize, BandField),
}

impl EqField {
    fn band_index(self) -> Option<usize> {
        match self {
            Self::Band(index, _) => Some(index),
            _ => None,
        }
    }
}

// Strings are presentation-only widget IDs; bindings never parse them back.
impl std::fmt::Display for EqField {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PreampDb => output.write_str("preamp_db"),
            Self::OutputGainDb => output.write_str("output_gain_db"),
            Self::BandCount => output.write_str("band_count"),
            Self::Band(index, field) => write!(output, "band.{index}.{}", field.name()),
        }
    }
}

type EqFormat = Option<EqualizerFormat>;

struct EqAvailability {
    blocked: bool,
    pending: usize,
    format: EqFormat,
    collecting_revision: Option<u64>,
}

#[derive(Default)]
pub(super) struct EqualizerEditors {
    editors: HashMap<EqTarget, Entity<EqualizerEditor>>,
    active: Option<(u64, EqTarget)>,
    released_target: Option<EqTarget>,
    pointer_count: Rc<Cell<usize>>,
    removing: HashMap<EqTarget, (EqualizerConfig, usize)>,
    // Replacement intent follows serialized command start/ack, not refreshes.
    reset_band_focus: Option<EqTarget>,
    pending_node_focus_reset: Option<(u64, u64)>,
    reconciled: Option<EqualizerReconcileInputs>,
    loaded_preset: Option<EqualizerConfig>,
    loading_preset: Option<EqualizerConfig>,
}

// Publications also carry transport position. Retain only the last dependency
// source plus local queue/draft fences, not a cache of editor projections.
struct EqualizerReconcileInputs {
    config: Arc<rivu_format::config::ConfigSettings>,
    format: EqFormat,
    pending: usize,
    command_active: bool,
    graph_pending: bool,
    graph_drafts: bool,
    collecting: Option<(u64, u64)>,
    geometry_epoch: u64,
    reset_band_focus: Option<EqTarget>,
}

impl EqualizerReconcileInputs {
    fn unchanged_from(&self, previous: &Self) -> bool {
        self.format == previous.format
            && self.pending == previous.pending
            && self.command_active == previous.command_active
            && self.graph_pending == previous.graph_pending
            && self.graph_drafts == previous.graph_drafts
            && self.collecting == previous.collecting
            && self.geometry_epoch == previous.geometry_epoch
            && self.reset_band_focus == previous.reset_band_focus
            && (Arc::ptr_eq(&self.config, &previous.config)
                || (self.config.equalizer == previous.config.equalizer
                    && self.config.processing_graph.revision
                        == previous.config.processing_graph.revision
                    && self.config.ui_scale == previous.config.ui_scale))
    }
}

struct EqualizerField {
    input: Entity<Input>,
    // Semantic field identity survives native-widget retirement, but not band remapping.
    identity: EntityId,
    native_epoch: u64,
    committed: String,
    dirty: bool,
    generation: u64,
    draft_revision: Option<u64>,
    slider_bounds: MeasuredGraph,
    _subscription: Subscription,
}

pub(super) struct SubmittedField {
    editor: WeakEntity<EqualizerEditor>,
    key: EqField,
    identity: EntityId,
    generation: u64,
    text: String,
}

pub(super) struct NodeEqualizerSubmission {
    pub(super) config: EqualizerConfig,
    // While this explicit field submit is in flight, accept newer text but
    // no further graph commands until the prior revision is acknowledged.
    pub(super) field_submit: bool,
    pub(super) revision: u64,
    node: u64,
    fields: Vec<SubmittedField>,
}

struct NodeDrag {
    panel: u64,
    band: usize,
    members: [usize; MAX_BANDS],
    member_count: usize,
    press_position: Point<Pixels>,
    moved: bool,
    original_frequency: f64,
    original_gain: f64,
    bounds: Bounds<Pixels>,
    geometry: WindowGeometry,
    geometry_epoch: u64,
    frequency: f64,
    gain: f64,
    _subscriptions: [Subscription; 2],
}

struct FieldDrag {
    key: EqField,
    input: Entity<Input>,
    bounds: Bounds<Pixels>,
    geometry: WindowGeometry,
    geometry_epoch: u64,
    revision: u64,
    value: Option<f64>,
    _subscriptions: [Subscription; 2],
}

struct BandFocus {
    handle: FocusHandle,
    _subscriptions: [Subscription; 2],
}

struct EqualizerEditor {
    owner: WeakEntity<AudioProcessing>,
    context: FeatureContext,
    target: EqTarget,
    panel: u64,
    state: Rc<GuiSnapshot>,
    format: EqFormat,
    config: EqualizerConfig,
    revision: u64,
    blocked: bool,
    collecting_revision: Option<u64>,
    pending: usize,
    active: bool,
    response_dirty: bool,
    band: usize,
    input_band: usize,
    graph_epoch: u64,
    input_epoch: u64,
    native_epoch: u64,
    band_focus: [Option<BandFocus>; MAX_BANDS],
    response_channel: usize,
    fields: HashMap<EqField, EqualizerField>,
    channel_choices: rivu_ui::ChoiceState<usize>,
    channel_anchor: Rc<Cell<Option<Bounds<Pixels>>>>,
    response: Arc<Vec<f64>>,
    response_buffer: Arc<Vec<f64>>,
    /// Realized FIR magnitude on `frequencies`; empty for IIR targets.
    realized: Arc<Vec<f64>>,
    /// Whether `realized` belongs to the currently displayed target.
    realized_current: bool,
    realized_generation: u64,
    realized_task: Option<Task<()>>,
    preview_config: EqualizerConfig,
    response_error: Option<String>,
    error: Option<String>,
    maximum_frequency: f64,
    frequencies: [f64; 257],
    frequency_limit: f64,
    drag: Option<NodeDrag>,
    released_band: Option<usize>,
    drag_epoch: u64,
    response_frame_pending: bool,
    #[cfg(test)]
    response_computations: usize,
    field_drag: Option<FieldDrag>,
    pointer_count: Rc<Cell<usize>>,
    bounds: MeasuredGraph,
    removing_band: Option<(EqualizerConfig, usize)>,
    pending_added_band: Option<(usize, usize)>,
    geometry_epoch: u64,
}

impl EqualizerEditor {
    fn new(
        owner: WeakEntity<AudioProcessing>,
        target: EqTarget,
        panel: u64,
        parent: &AudioProcessing,
        config: &EqualizerConfig,
        cx: &mut Context<Self>,
    ) -> Self {
        let context = parent.context.clone();
        let state = Rc::clone(&parent.state);
        let config = config.clone();
        let revision = state.system.config.processing_graph.revision;
        let blocked = parent.equalizer_blocked(target);
        let collecting_revision = parent
            .collecting_equalizer_target()
            .filter(|(pending_target, _)| *pending_target == target)
            .map(|(_, revision)| revision);
        let pending = parent.pending;
        let geometry_epoch = parent.geometry_epoch;
        let format = state.equalizer_format();
        let mut editor = Self {
            owner,
            context,
            target,
            panel,
            state,
            format,
            config,
            revision,
            blocked,
            collecting_revision,
            pending,
            active: true,
            response_dirty: true,
            band: 0,
            input_band: 0,
            input_epoch: 0,
            native_epoch: 0,
            graph_epoch: 0,
            band_focus: std::array::from_fn(|_| None),
            response_channel: 0,
            fields: HashMap::new(),
            channel_choices: rivu_ui::ChoiceState::default(),
            channel_anchor: Rc::new(Cell::new(None)),
            response: Arc::new(Vec::new()),
            response_buffer: Arc::new(Vec::new()),
            realized: Arc::new(Vec::new()),
            realized_current: false,
            realized_generation: 0,
            realized_task: None,
            preview_config: EqualizerConfig::default(),
            response_error: None,
            error: None,
            maximum_frequency: 20_000.,
            drag: None,
            released_band: None,
            drag_epoch: 0,
            response_frame_pending: false,
            #[cfg(test)]
            response_computations: 0,
            field_drag: None,
            bounds: Rc::new(Cell::new(None)),
            frequencies: [0.; 257],
            frequency_limit: 0.,
            removing_band: None,
            pending_added_band: None,
            geometry_epoch,
            pointer_count: Rc::clone(&parent.equalizer_editors.pointer_count),
        };
        editor.sync_fields(cx);
        editor.update_response(cx);
        editor
    }

    fn tr(&self, id: &str) -> SharedString {
        self.context.tr(id)
    }

    fn reconcile(
        &mut self,
        state: Rc<GuiSnapshot>,
        config: &EqualizerConfig,
        availability: EqAvailability,
        geometry_epoch: u64,
        cx: &mut Context<Self>,
    ) {
        let EqAvailability {
            blocked,
            pending,
            format,
            collecting_revision,
        } = availability;
        let had_preview = self.drag.is_some() || self.field_drag.is_some();
        let format_changed = self.format != format;
        let dimensions = |format: EqualizerFormat| (format.sample_rate, format.channels);
        let taps_changed =
            target_fir_taps(&self.state, self.target) != target_fir_taps(&state, self.target);
        let response_format_changed = self.format.map(dimensions) != format.map(dimensions);
        let config_changed = &self.config != config;
        let revision = state.system.config.processing_graph.revision;
        let fence_changed = matches!(self.target, EqTarget::Node(_)) && self.revision != revision;
        let release = self
            .released_band
            .filter(|_| config_changed || format_changed || fence_changed);
        let preview_matches = release.is_some() && &self.preview_config == config;
        if config_changed
            || format_changed
            || self.revision != revision
            || self.geometry_epoch != geometry_epoch
            || self.blocked != blocked
        {
            self.input_epoch = self.input_epoch.wrapping_add(1);
            self.graph_epoch = self.graph_epoch.wrapping_add(1);
        }
        let geometry_changed = self.geometry_epoch != geometry_epoch;
        let retired_preview = had_preview
            && (config_changed
                || format_changed
                || self.revision != revision
                || geometry_changed
                || blocked
                || pending > 0);
        if retired_preview {
            self.retire_pointer(cx);
        }
        // Ordinary same-length parameter updates preserve native keyboard focus.
        if self.config.bands.len() != config.bands.len() {
            // Without persistent band IDs, duplicate rows cannot be disambiguated
            // after an arbitrary structural snapshot. Retire native identities.
            self.remap_band_fields(&config.bands, cx);
            self.retire_band_focus();
        }
        let changed = config_changed
            || retired_preview
            || format_changed
            || fence_changed
            || geometry_changed
            || self.blocked != blocked
            || self.collecting_revision != collecting_revision
            || !Arc::ptr_eq(&self.state.system.config, &state.system.config)
                && self.state.system.config.ui_scale != state.system.config.ui_scale
            || self.pending != pending
            || taps_changed;
        self.state = state;
        self.format = format;
        if config_changed {
            if let Some((start, count)) = self.pending_added_band.take()
                && start == self.config.bands.len()
                && config.bands.len() == start + count
                && config.bands.starts_with(&self.config.bands)
            {
                self.band = start;
            }
            self.config.clone_from(config);
        } else if pending == 0 {
            self.pending_added_band = None;
        }
        self.revision = revision;
        self.blocked = blocked;
        self.collecting_revision = collecting_revision;
        self.pending = pending;
        self.geometry_epoch = geometry_epoch;
        if !changed {
            return;
        }
        for (key, field) in &self.fields {
            field.input.update(cx, |input, cx| {
                input.set_enabled(
                    self.field_input_enabled(key)
                        && (key != &EqField::BandCount || !self.config_locked() && pending == 0),
                    cx,
                )
            });
        }
        if format_changed || geometry_changed || blocked {
            self.channel_choices.close();
        }
        if geometry_changed {
            self.bounds.set(None);
        }
        self.band = self.band.min(self.config.bands.len().saturating_sub(1));
        if config_changed {
            self.sync_fields(cx);
            self.removing_band = None;
        }
        let retired_release = release.is_some() && self.retire_node_preview(cx);
        if (config_changed || retired_release) && !preview_matches
            || response_format_changed
            || retired_preview
        {
            self.response_dirty = true;
            if self.active {
                self.update_response(cx);
            }
        } else if taps_changed && self.active {
            self.request_realized(cx);
        }
        cx.notify();
    }

    fn deactivate(&mut self, cx: &mut Context<Self>) {
        self.native_epoch = self.native_epoch.wrapping_add(1);
        self.active = false;
        // Dropping the task cancels publication; a hidden editor recomputes on reveal.
        self.realized_task = None;
        self.realized_current = false;
        self.response_dirty = true;
        self.bounds.set(None);
        self.channel_anchor.set(None);
        self.channel_choices.close();
        for field in self.fields.values() {
            field.slider_bounds.set(None);
            field
                .input
                .update(cx, |input, cx| input.set_enabled(false, cx));
        }
        self.retire_band_focus();
        self.retire_node_preview(cx);
        self.cancel_pointer(cx);
        self.prune_inputs();
    }

    fn retire_band_focus(&mut self) {
        self.input_epoch = self.input_epoch.wrapping_add(1);
        self.graph_epoch = self.graph_epoch.wrapping_add(1);
        self.band_focus.iter_mut().for_each(|focus| *focus = None);
        self.take_field_drag();
    }

    fn band_focus_handle(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> FocusHandle {
        if let Some(focus) = &self.band_focus[index] {
            return focus.handle.clone();
        }
        let handle = cx.focus_handle();
        let weak = handle.downgrade();
        let subscription = cx.on_focus(&handle, window, move |this, window, cx| {
            let Some(handle) = weak.upgrade() else {
                return;
            };
            // Resolve the live native identity, never a stale band index.
            let index = this
                .band_focus
                .iter()
                .position(|focus| focus.as_ref().is_some_and(|focus| focus.handle == handle));
            if this.active
                && handle.is_focused(window)
                && let Some(index) = index
            {
                if this.band != index {
                    this.cancel_pointer(cx);
                    this.band = index;
                    this.sync_fields(cx);
                }
                cx.notify();
            }
        });
        let blur = cx.on_blur(&handle, window, |_, _, cx| cx.notify());
        self.band_focus[index] = Some(BandFocus {
            handle: handle.clone(),
            _subscriptions: [subscription, blur],
        });
        handle
    }

    fn focus_graph_band(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.band = index;
        self.sync_fields(cx);
        self.band_focus_handle(index, window, cx).focus(window, cx);
    }

    fn cancel_pointer(&mut self, cx: &mut Context<Self>) {
        if self.retire_pointer(cx) {
            self.response_dirty = true;
            if self.active {
                self.update_response(cx);
            }
            cx.notify();
        }
    }

    fn retire_pointer(&mut self, cx: &mut Context<Self>) -> bool {
        let node = self.take_drag();
        let field = self.take_field_drag();
        if let Some(drag) = &node {
            self.restore_position_fields(drag.band, cx);
        }
        if let Some(drag) = &field {
            self.restore_preview_field(&drag.key, cx);
        }
        node.is_some() || field.is_some()
    }

    fn take_field_drag(&mut self) -> Option<FieldDrag> {
        let drag = self.field_drag.take();
        if drag.is_some() {
            self.retire_drag_frame();
        }
        drag
    }

    fn take_drag(&mut self) -> Option<NodeDrag> {
        let drag = self.drag.take();
        if drag.is_some() {
            self.retire_drag_frame();
        }
        drag
    }

    fn retire_drag_frame(&mut self) {
        self.drag_epoch = self.drag_epoch.wrapping_add(1);
        self.response_frame_pending = false;
        self.pointer_count
            .set(self.pointer_count.get().saturating_sub(1));
    }

    fn retire_node_preview(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(band) = self.released_band.take() else {
            return false;
        };
        self.restore_position_fields(band, cx);
        true
    }

    fn node_geometry_valid(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        let snapshot = self.context.snapshot();
        let config = target_config(&snapshot, self.target);
        let format_valid = self.owner.upgrade().is_some()
            && snapshot.equalizer_format() == self.state.equalizer_format();
        let valid = self.active
            && !self.pointer_locked(cx)
            && self
                .band_numeric_range(&EqField::Band(0, BandField::FrequencyHz))
                .is_some()
            && format_valid
            && config == Some(&self.config)
            && snapshot.system.config.processing_graph.revision == self.revision
            && self.drag.as_ref().is_some_and(|drag| {
                drag.geometry == WindowGeometry::current(window, snapshot.system.config.ui_scale)
                    && drag.geometry_epoch == self.geometry_epoch
            });
        if !valid {
            self.cancel_pointer(cx);
        }
        valid
    }

    fn pointer_locked(&self, cx: &App) -> bool {
        self.config_locked()
            || self.pending > 0
            || self.owner.upgrade().is_some_and(|owner| {
                let owner = owner.read(cx);
                owner.pending > 0 || owner.equalizer_blocked(self.target)
            })
    }

    fn config_locked(&self) -> bool {
        self.blocked || !self.config.enabled
    }

    fn input_locked(&self) -> bool {
        !self.config.enabled || self.blocked && self.collecting_revision.is_none()
    }

    fn reset_locked(&self, cx: &App) -> bool {
        !self.config.enabled
            || self.pending > 0
            || matches!(self.target, EqTarget::Node(_))
                && self
                    .owner
                    .upgrade()
                    .is_none_or(|owner| owner.read(cx).graph_busy())
    }

    fn eq(&mut self, edit: EqualizerEdit, cx: &mut Context<Self>) {
        self.submit_edit(edit, None, cx);
    }

    fn submit_edit(
        &mut self,
        edit: EqualizerEdit,
        submitted: Option<SubmittedField>,
        cx: &mut Context<Self>,
    ) {
        if self.blocked || (!self.config.enabled && !matches!(edit, EqualizerEdit::Enabled(_))) {
            return;
        }
        let target = self.target;
        let revision = self.revision;
        let expected = &self.config;
        let _ = self.owner.update(cx, |owner, cx| {
            owner.submit_target_equalizer(
                (target, revision, expected, self.format),
                edit,
                submitted,
                cx,
            )
        });
    }

    fn band_edit(&mut self, index: usize, field: EqBandEdit, cx: &mut Context<Self>) {
        self.eq(EqualizerEdit::BandField { index, field }, cx);
        cx.notify();
    }

    fn new_field_input(
        &self,
        key: &EqField,
        label: &str,
        value: String,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> Entity<Input> {
        let placeholder = if matches!(key, EqField::Band(_, BandField::Channels)) {
            self.tr("processing-channels-placeholder")
        } else {
            label.to_owned().into()
        };
        let input = cx.new(|cx| Input::new(label.to_owned(), value, placeholder, cx));
        input.update(cx, |input, cx| {
            input.set_enabled(enabled, cx);
            let unit = match key {
                EqField::Band(_, BandField::FrequencyHz) => Some("Hz"),
                EqField::PreampDb | EqField::OutputGainDb | EqField::Band(_, BandField::GainDb) => {
                    Some("dB")
                }
                _ => None,
            };
            if let Some(unit) = unit {
                input.set_trailing_text(unit.into(), cx);
            }
        });
        input
    }

    fn field(&mut self, key: &EqField, label: &str, value: String, cx: &mut Context<Self>) {
        let enabled = self.field_input_enabled(key)
            && (key != &EqField::BandCount || !self.config_locked() && self.pending == 0);
        if self.active
            && key.band_index().is_none_or(|index| index == self.band)
            && self
                .fields
                .get(key)
                .is_some_and(|field| field.native_epoch != self.native_epoch)
        {
            let text = self.fields[key].input.read(cx).text().to_owned();
            let input = self.new_field_input(key, label, text, enabled, cx);
            let subscription = self.subscribe_field(&input, *key, cx);
            let field = self.fields.get_mut(key).expect("existing equalizer field");
            field.input = input;
            field.native_epoch = self.native_epoch;
            field._subscription = subscription;
        }
        if let Some(field) = self.fields.get_mut(key) {
            field
                .input
                .update(cx, |input, cx| input.set_enabled(enabled, cx));
            if field.committed != value {
                field.committed.clone_from(&value);
                if !field.dirty {
                    field
                        .input
                        .update(cx, |input, cx| input.set_text(value, cx));
                }
            }
            return;
        }
        if !self.active || key.band_index().is_some_and(|index| index != self.band) {
            return;
        }
        let input = self.new_field_input(key, label, value.clone(), enabled, cx);
        let subscription = self.subscribe_field(&input, *key, cx);
        self.fields.insert(
            *key,
            EqualizerField {
                identity: input.entity_id(),
                native_epoch: self.native_epoch,
                input,
                committed: value,
                dirty: false,
                generation: 0,
                draft_revision: None,
                slider_bounds: Rc::new(Cell::new(None)),
                _subscription: subscription,
            },
        );
    }

    fn subscribe_field(
        &self,
        input: &Entity<Input>,
        name: EqField,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(input, move |this, input, event, cx| {
            if !this.active
                || !this.field_input_enabled(&name)
                || name.band_index().is_some_and(|index| index != this.band)
                || !this
                    .fields
                    .get(&name)
                    .is_some_and(|field| field.input.entity_id() == input.entity_id())
            {
                return;
            }
            match event {
                InputEvent::Changed { user: true, .. } => {
                    if let Some(field) = this.fields.get_mut(&name) {
                        if !field.dirty {
                            field.draft_revision = Some(this.revision);
                        }
                        field.dirty = true;
                        field.generation = field.generation.wrapping_add(1);
                    }
                    this.cancel_pointer(cx);
                    cx.notify();
                    let _ = this.owner.update(cx, |_, cx| cx.notify());
                }
                InputEvent::Submit => this.submit_field(&name, cx),
                _ => {}
            }
        })
    }

    fn band_numeric_range(&self, key: &EqField) -> Option<(f64, f64, bool)> {
        match key {
            EqField::Band(_, BandField::FrequencyHz) => {
                let maximum = self
                    .format
                    .and_then(EqualizerFormat::known_sample_rate)
                    .map_or(96_000., |sample_rate| {
                        (f64::from(sample_rate) * MAX_FREQUENCY_RATE_RATIO).min(96_000.)
                    });
                (maximum > 1.).then_some((1., maximum, true))
            }
            EqField::Band(_, BandField::GainDb) => Some((-24., 24., false)),
            EqField::Band(_, BandField::Q) => Some((0.1, 20., true)),
            EqField::Band(_, BandField::ShelfSlope) => Some((0.1, 1., false)),
            EqField::Band(_, BandField::Stages) => Some((1., 4., false)),
            _ => None,
        }
    }

    fn field_input_enabled(&self, key: &EqField) -> bool {
        self.active
            && !self.input_locked()
            && key.band_index().is_none_or(|index| index == self.band)
            && (!matches!(key, EqField::Band(_, BandField::FrequencyHz))
                || self.band_numeric_range(key).is_some())
    }

    fn field_control(&self, key: EqField) -> FieldControl {
        FieldControl {
            key,
            input: self.fields[&key].input.clone(),
            epoch: self.input_epoch,
            revision: self.revision,
            format: self.format,
            geometry_epoch: self.geometry_epoch,
        }
    }

    fn field_control_current(&self, control: &FieldControl, cx: &App) -> bool {
        self.active
            && self.field_input_enabled(&control.key)
            && control.epoch == self.input_epoch
            && control.revision == self.revision
            && control.format == self.format
            && control.geometry_epoch == self.geometry_epoch
            && control
                .key
                .band_index()
                .is_none_or(|index| index == self.band)
            && self
                .fields
                .get(&control.key)
                .is_some_and(|field| field.input == control.input)
            && self.controls_current(cx)
    }

    fn field_control_valid(&self, control: &FieldControl, window: &Window, cx: &App) -> bool {
        self.field_control_current(control, cx)
            && self.fields.get(&control.key).is_some_and(|field| {
                field.slider_bounds.get().is_none_or(|(_, geometry)| {
                    geometry
                        == WindowGeometry::current(
                            window,
                            self.context.snapshot().system.config.ui_scale,
                        )
                })
            })
    }

    fn controls_current(&self, cx: &App) -> bool {
        self.owner.upgrade().is_none_or(|owner| {
            let snapshot = self.context.snapshot();
            let owner = owner.read(cx);
            snapshot.system.config.processing_graph.revision == self.revision
                && target_config(&snapshot, self.target) == Some(&self.config)
                && snapshot.equalizer_format() == self.state.equalizer_format()
                && (!owner.equalizer_blocked(self.target)
                    || owner.collecting_equalizer_target() == Some((self.target, self.revision)))
        })
    }

    fn remap_band_fields(&mut self, next: &[EqBand], cx: &mut Context<Self>) {
        let previous = &self.config.bands;
        let mut mapping = [None; MAX_BANDS];
        let removed = self
            .removing_band
            .as_ref()
            .filter(|(state, index)| {
                state.bands == *previous
                    && *index < previous.len()
                    && previous.len() == next.len() + 1
                    && previous
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| i != index)
                        .map(|(_, band)| band)
                        .eq(next.iter())
            })
            .map(|(_, index)| *index);
        if let Some(removed) = removed {
            for (index, target) in mapping.iter_mut().enumerate().take(previous.len()) {
                if index != removed {
                    *target = Some(if index < removed { index } else { index - 1 });
                }
            }
        } else {
            // Persistent bands have no IDs. Match unchanged bands in order;
            // appending retains every old band, while removed/replaced rows retire.
            let mut lengths = [[0u8; MAX_BANDS + 1]; MAX_BANDS + 1];
            for old in (0..previous.len()).rev() {
                for new in (0..next.len()).rev() {
                    lengths[old][new] = if previous[old] == next[new] {
                        1 + lengths[old + 1][new + 1]
                    } else {
                        lengths[old + 1][new].max(lengths[old][new + 1])
                    };
                }
            }
            let (mut old, mut new) = (0, 0);
            while old < previous.len() && new < next.len() {
                if previous[old] == next[new] {
                    mapping[old] = Some(new);
                    old += 1;
                    new += 1;
                } else if lengths[old + 1][new] >= lengths[old][new + 1] {
                    old += 1;
                } else {
                    new += 1;
                }
            }
        }
        self.band = mapping
            .get(self.band)
            .copied()
            .flatten()
            .unwrap_or_else(|| self.band.min(next.len().saturating_sub(1)));
        for (key, mut field) in std::mem::take(&mut self.fields) {
            let EqField::Band(index, name) = key else {
                self.fields.insert(key, field);
                continue;
            };
            let Some(new) = mapping.get(index).copied().flatten() else {
                continue;
            };
            let new_key = EqField::Band(new, name);
            if new_key != key {
                let label = self.tr(match name {
                    BandField::FrequencyHz => "processing-frequency",
                    BandField::GainDb => "processing-gain",
                    BandField::Q => "processing-q",
                    BandField::ShelfSlope => "processing-shelf-slope",
                    BandField::Stages => "processing-stages",
                    BandField::Channels => "processing-channels",
                });
                let text = field.input.read(cx).text().to_owned();
                field.input = self.new_field_input(&new_key, &label, text, true, cx);
                field.identity = field.input.entity_id();
                field.native_epoch = self.native_epoch;
                field.slider_bounds = Rc::new(Cell::new(None));
                field._subscription = self.subscribe_field(&field.input, new_key, cx);
            }
            self.fields.insert(new_key, field);
        }
    }
    fn sync_fields(&mut self, cx: &mut Context<Self>) {
        if self.input_band != self.band {
            self.input_band = self.band;
            self.input_epoch = self.input_epoch.wrapping_add(1);
            self.cancel_pointer(cx);
        }
        let state = Rc::clone(&self.state);
        let Some(eq) = target_config(&state, self.target) else {
            return;
        };
        self.field(
            &EqField::PreampDb,
            &self.tr("processing-preamp"),
            equalizer_number_text(&EqField::PreampDb, eq.preamp_db),
            cx,
        );
        self.field(
            &EqField::OutputGainDb,
            &self.tr("processing-output-gain"),
            equalizer_number_text(&EqField::OutputGainDb, eq.output_gain_db),
            cx,
        );
        self.field(
            &EqField::BandCount,
            &self.tr("processing-band-count-label"),
            eq.bands.len().to_string(),
            cx,
        );
        for (i, b) in eq.bands.iter().enumerate() {
            for (name, label) in [
                (BandField::FrequencyHz, "processing-frequency"),
                (BandField::GainDb, "processing-gain"),
                (BandField::Q, "processing-q"),
                (BandField::ShelfSlope, "processing-shelf-slope"),
                (BandField::Stages, "processing-stages"),
                (BandField::Channels, "processing-channels"),
            ] {
                let key = EqField::Band(i, name);
                if !(self.active && i == self.band)
                    && !self.fields.get(&key).is_some_and(|field| field.dirty)
                {
                    continue;
                }
                let value = match name {
                    BandField::FrequencyHz => equalizer_number_text(&key, b.frequency_hz),
                    BandField::GainDb => equalizer_number_text(&key, b.gain_db),
                    BandField::Q => equalizer_number_text(&key, b.q),
                    BandField::ShelfSlope => equalizer_number_text(&key, b.shelf_slope),
                    BandField::Stages => b.stages.to_string(),
                    BandField::Channels => match &b.channels {
                        ChannelTarget::All => "all".to_owned(),
                        ChannelTarget::Selected(channels) => channels
                            .iter()
                            .map(|c| (c + 1).to_string())
                            .collect::<Vec<_>>()
                            .join(","),
                    },
                };
                self.field(&key, &self.tr(label), value, cx);
            }
        }
        self.prune_inputs();
    }

    fn prune_inputs(&mut self) {
        self.fields.retain(|key, field| {
            let index = key.band_index();
            index.is_none_or(|index| index < self.config.bands.len())
                && (field.dirty || self.active && index.is_none_or(|index| index == self.band))
        });
    }

    fn submit_field(&mut self, key: &EqField, cx: &mut Context<Self>) {
        let Some(field) = self.fields.get(key) else {
            return;
        };
        let input = field.input.read(cx);
        if self.config_locked()
            || key == &EqField::BandCount && self.pending > 0
            || !field.dirty
            || input.is_composing()
        {
            return;
        }
        if matches!(self.target, EqTarget::Node(_)) && field.draft_revision != Some(self.revision) {
            self.error = Some(self.context.i18n.text("processing-editor-stale").to_owned());
            cx.notify();
            return;
        }
        self.error = None;
        let value = input.text().trim().to_owned();
        match self.field_edit(key, &value) {
            Ok(edit) => {
                let submitted = SubmittedField {
                    editor: cx.weak_entity(),
                    key: *key,
                    identity: field.identity,
                    generation: field.generation,
                    text: value,
                };
                self.cancel_pointer(cx);
                if let EqualizerEdit::ResizeBands { count } = &edit {
                    self.pending_added_band = (*count > self.config.bands.len()).then_some((
                        self.config.bands.len(),
                        count.saturating_sub(self.config.bands.len()),
                    ));
                }
                self.submit_edit(edit, Some(submitted), cx);
            }
            Err(error) => {
                self.error = Some(error);
                cx.notify();
            }
        }
    }

    fn field_edit(&self, key: &EqField, value: &str) -> Result<EqualizerEdit, String> {
        let number = || {
            value
                .parse::<f64>()
                .ok()
                .filter(|n| {
                    n.is_finite()
                        && self
                            .band_numeric_range(key)
                            .is_none_or(|(minimum, maximum, _)| (minimum..=maximum).contains(n))
                })
                .ok_or_else(|| {
                    self.context
                        .i18n
                        .text("processing-invalid-number")
                        .to_owned()
                })
        };
        let edit = match *key {
            EqField::BandCount => {
                let count = value
                    .parse::<usize>()
                    .ok()
                    .filter(|count| *count <= MAX_BANDS)
                    .ok_or_else(|| self.tr("processing-band-count-invalid").to_string())?;
                // Automatic placement has a 20 Hz floor in the protocol. A
                // known unusable stream is not the offline/unknown fallback.
                if count > self.config.bands.len()
                    && self
                        .format
                        .and_then(EqualizerFormat::known_sample_rate)
                        .is_some_and(|sample_rate| {
                            f64::from(sample_rate) * MAX_FREQUENCY_RATE_RATIO < 20.
                        })
                {
                    return Err(self.tr("processing-response-unknown").to_string());
                }
                EqualizerEdit::ResizeBands { count }
            }
            EqField::PreampDb | EqField::OutputGainDb => {
                let gain = number()?;
                if !(-24.0..=24.0).contains(&gain) {
                    return Err(self.tr("processing-invalid-number").to_string());
                }
                if *key == EqField::PreampDb {
                    EqualizerEdit::PreampDb(gain)
                } else {
                    EqualizerEdit::OutputGainDb(gain)
                }
            }
            EqField::Band(index, name) => {
                let field = match name {
                    BandField::Stages => {
                        let stages = value.parse::<u8>().map_err(|error| error.to_string())?;
                        if !(1..=4).contains(&stages) {
                            return Err(self.tr("processing-invalid-number").to_string());
                        }
                        EqBandEdit::Stages(stages)
                    }
                    BandField::Channels => {
                        EqBandEdit::Channels(if value.eq_ignore_ascii_case("all") {
                            ChannelTarget::All
                        } else {
                            let channels = value
                                .split(',')
                                .map(|channel| {
                                    channel
                                        .trim()
                                        .parse::<usize>()
                                        .ok()
                                        .and_then(|number| number.checked_sub(1))
                                        .ok_or_else(|| {
                                            self.context
                                                .i18n
                                                .text("processing-channel-help")
                                                .to_owned()
                                        })
                                })
                                .collect::<Result<Vec<_>, _>>()?;
                            ChannelTarget::Selected(channels)
                        })
                    }
                    _ => name.numeric_edit(number()?),
                };
                EqualizerEdit::BandField { index, field }
            }
        };
        Ok(edit)
    }
    fn step_field(&mut self, key: &EqField, step: f64, cx: &mut Context<Self>) {
        if self.pointer_locked(cx) || !self.field_input_enabled(key) {
            return;
        }
        self.cancel_pointer(cx);
        let value = self
            .fields
            .get(key)
            .and_then(|field| field.input.read(cx).text().trim().parse::<f64>().ok());
        match value {
            Some(value) if value.is_finite() => {
                let next = self
                    .band_numeric_range(key)
                    .map_or(value + step, |(min, max, _)| (value + step).clamp(min, max));
                self.submit_numeric_step(key, next, cx);
            }
            _ => self.error = Some(self.tr("processing-invalid-number").to_string()),
        }
        cx.notify();
    }

    fn submit_numeric_step(&mut self, key: &EqField, value: f64, cx: &mut Context<Self>) {
        let text = self.preview_number_text(key, value);
        let Some(field) = self.fields.get_mut(key) else {
            return;
        };
        if field.input.read(cx).is_composing() || field.input.read(cx).text() == text {
            return;
        }
        field.dirty = true;
        field.draft_revision = Some(self.revision);
        field.generation = field.generation.wrapping_add(1);
        field.input.update(cx, |input, cx| input.set_text(text, cx));
        self.submit_field(key, cx);
        cx.notify();
        let _ = self.owner.update(cx, |_, cx| cx.notify());
    }

    fn slider_geometry_valid(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        let Some(drag) = &self.field_drag else {
            return false;
        };
        let valid = !self.pointer_locked(cx)
            && self.field_input_enabled(&drag.key)
            && self.controls_current(cx)
            && drag.geometry_epoch == self.geometry_epoch
            && drag.revision == self.revision
            && drag.geometry == WindowGeometry::current(window, self.state.system.config.ui_scale)
            && self.fields.get(&drag.key).is_some_and(|field| {
                field.input == drag.input
                    && field.slider_bounds.get() == Some((drag.bounds, drag.geometry))
            });
        if !valid {
            self.cancel_pointer(cx);
        }
        valid
    }

    fn move_field_slider(
        &mut self,
        position: Point<Pixels>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.slider_geometry_valid(window, cx) {
            return;
        }
        let drag = self.field_drag.as_ref().unwrap();
        let Some(fraction) = Slider::value_at(drag.bounds, position) else {
            self.cancel_pointer(cx);
            return;
        };
        let key = drag.key;
        let Some(range) = self.band_numeric_range(&key) else {
            self.cancel_pointer(cx);
            return;
        };
        let value = slider_number(
            fraction,
            range,
            matches!(key, EqField::Band(_, BandField::Stages)),
        );
        let drag = self.field_drag.as_mut().unwrap();
        if drag.value != Some(value) {
            drag.value = Some(value);
            self.response_dirty = true;
        }
    }

    fn copy_preview_config(&mut self) {
        self.preview_config.enabled = self.config.enabled;
        self.preview_config.preamp_db = self.config.preamp_db;
        self.preview_config.output_gain_db = self.config.output_gain_db;
        self.preview_config.bands.clone_from(&self.config.bands);
    }

    fn finish_field_slider(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.take_field_drag() else {
            return;
        };
        self.restore_preview_field(&drag.key, cx);
        self.update_response(cx);
        if let (EqField::Band(index, field), Some(value)) = (drag.key, drag.value) {
            let edit = EqualizerEdit::BandField {
                index,
                field: field.numeric_edit(value),
            };
            if !equalizer_field_matches_config(&edit, &self.config) {
                self.eq(edit, cx);
            }
        }
        cx.notify();
    }

    fn slider_action(
        identity: FieldControl,
        bounds: MeasuredGraph,
    ) -> impl Fn(&mut Self, SliderInput, &mut Window, &mut Context<Self>) {
        move |this, input, window, cx| {
            if this.pointer_locked(cx) || !this.field_control_valid(&identity, window, cx) {
                return;
            }
            this.cancel_pointer(cx);
            let name = identity.key;
            match input {
                SliderInput::PointerDown { position, .. } => {
                    let Some((bounds, geometry)) = bounds.get() else {
                        return;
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
                    this.copy_preview_config();
                    this.field_drag = Some(FieldDrag {
                        key: name,
                        input: identity.input.clone(),
                        bounds,
                        geometry,
                        geometry_epoch: this.geometry_epoch,
                        revision: this.revision,
                        value: None,
                        _subscriptions: subscriptions,
                    });
                    this.pointer_count.set(this.pointer_count.get() + 1);
                    this.move_field_slider(position, window, cx);
                    this.schedule_drag_response(window, cx);
                }
                SliderInput::Key(key) => {
                    let Some(range) = this.band_numeric_range(&name) else {
                        return;
                    };
                    let number = identity
                        .input
                        .read(cx)
                        .text()
                        .trim()
                        .parse::<f64>()
                        .unwrap_or(range.0);
                    let fraction = slider_fraction(number, range);
                    let value = match key {
                        SliderKey::Start => range.0,
                        SliderKey::End => range.1,
                        SliderKey::Decrease | SliderKey::Increase => {
                            let direction = if key == SliderKey::Decrease { -1. } else { 1. };
                            if matches!(name, EqField::Band(_, BandField::Stages)) {
                                (number + direction).clamp(range.0, range.1)
                            } else {
                                slider_number(fraction + direction as f32 * 0.01, range, false)
                            }
                        }
                    };
                    this.submit_numeric_step(&name, value, cx);
                }
            }
        }
    }

    fn step_action(
        identity: FieldControl,
        delta: f64,
    ) -> impl Fn(&mut Self, &mut Window, &mut Context<Self>) {
        move |this, window, cx| {
            if this.field_control_valid(&identity, window, cx) {
                this.step_field(&identity.key, delta, cx);
            }
        }
    }

    fn band_slider(
        &self,
        key: &EqField,
        label: SharedString,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let field = &self.fields[key];
        let range = self.band_numeric_range(key).unwrap();
        let number = self.pointer_preview_value(key).unwrap_or_else(|| {
            field
                .input
                .read(cx)
                .text()
                .trim()
                .parse::<f64>()
                .unwrap_or(range.0)
        });
        let fraction = slider_fraction(number, range);
        let bounds = field.slider_bounds.clone();
        let measured = bounds.clone();
        let identity = self.field_control(*key);
        let ui_scale = self.state.system.config.ui_scale;
        Slider::new(
            SharedString::from(format!("eq-slider-{key}")),
            fraction,
            label,
        )
        .disabled(!enabled)
        .dragging(
            self.field_drag
                .as_ref()
                .is_some_and(|drag| drag.key == *key),
        )
        .render(cx, Self::slider_action(identity, bounds))
        .flex_1()
        .relative()
        .debug_selector({
            let name = *key;
            move || format!("eq-slider-{name}")
        })
        .child(
            canvas(
                move |bounds, window, _| {
                    measured.set(Some((bounds, WindowGeometry::current(window, ui_scale))));
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_full(),
        )
    }

    fn pointer_preview_value(&self, key: &EqField) -> Option<f64> {
        if let Some(drag) = &self.field_drag
            && drag.key == *key
        {
            return drag.value;
        }
        let position = self
            .drag
            .as_ref()
            .map(|drag| (drag.band, drag.frequency, drag.gain))
            .or_else(|| {
                let index = self.released_band?;
                let band = &self.preview_config.bands[index];
                Some((index, band.frequency_hz, band.gain_db))
            });
        match (key, position) {
            (EqField::Band(index, BandField::FrequencyHz), Some((band, hz, _)))
                if *index == band =>
            {
                Some(hz)
            }
            (EqField::Band(index, BandField::GainDb), Some((band, _, db))) if *index == band => {
                Some(db)
            }
            _ => None,
        }
    }

    fn preview_position(&self, index: usize, band: &EqBand) -> (f64, f64) {
        (
            self.pointer_preview_value(&EqField::Band(index, BandField::FrequencyHz))
                .unwrap_or(band.frequency_hz),
            self.pointer_preview_value(&EqField::Band(index, BandField::GainDb))
                .unwrap_or(band.gain_db),
        )
    }

    fn preview_number_text(&self, key: &EqField, value: f64) -> String {
        let text = equalizer_number_text(key, value);
        if self.band_numeric_range(key).is_some_and(|(min, max, _)| {
            text.parse::<f64>()
                .is_ok_and(|rounded| !(min..=max).contains(&rounded))
        }) {
            value.to_string()
        } else {
            text
        }
    }

    fn update_preview_field(&self, key: &EqField, value: f64, cx: &mut Context<Self>) {
        if let Some(field) = self.fields.get(key).filter(|field| !field.dirty) {
            let text = self.preview_number_text(key, value);
            if field.input.read(cx).text() != text {
                field.input.update(cx, |input, cx| input.set_text(text, cx));
            }
        }
    }

    fn restore_preview_field(&self, key: &EqField, cx: &mut Context<Self>) {
        if let Some(field) = self.fields.get(key).filter(|field| !field.dirty)
            && field.input.read(cx).text() != field.committed
        {
            field
                .input
                .update(cx, |input, cx| input.set_text(field.committed.clone(), cx));
        }
    }

    fn restore_position_fields(&self, band: usize, cx: &mut Context<Self>) {
        for name in [BandField::FrequencyHz, BandField::GainDb] {
            self.restore_preview_field(&EqField::Band(band, name), cx);
        }
    }

    fn field_view(
        &self,
        key: &EqField,
        label: impl Into<SharedString>,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = rivu_ui::theme::palette(cx);
        let field = &self.fields[key];
        let label: SharedString = label.into();
        let compact = matches!(key, EqField::PreampDb | EqField::OutputGainDb);
        let enabled = enabled && self.field_input_enabled(key);
        let step = match key {
            EqField::Band(_, BandField::FrequencyHz | BandField::Stages) => Some(1.),
            EqField::Band(_, BandField::GainDb) => Some(0.5),
            EqField::Band(_, BandField::Q | BandField::ShelfSlope) => Some(0.1),
            _ => None,
        };
        let help = match key {
            EqField::PreampDb => Some("processing-preamp-input-help"),
            EqField::OutputGainDb => Some("processing-output-gain-input-help"),
            EqField::Band(_, BandField::FrequencyHz) => Some("processing-frequency-input-help"),
            EqField::Band(_, BandField::GainDb) => Some("processing-gain-input-help"),
            EqField::Band(_, BandField::ShelfSlope) => Some("processing-shelf-slope-input-help"),
            EqField::Band(_, BandField::Channels) => Some("processing-channel-help"),
            EqField::Band(_, BandField::Stages) => Some("processing-stage-help"),
            _ => None,
        };
        let mut numeric = rivu_ui::NumericInput::new(
            div()
                .min_w_0()
                .w(numeric_parameter_width(cx))
                .flex_shrink_0()
                .id(SharedString::from(format!("eq-input-help-{key}")))
                .when_some(help, |view, help| {
                    view.tooltip(rivu_ui::text_tooltip(self.tr(help)))
                })
                .child(field.input.clone()),
        );
        let mut control = row()
            .gap_1()
            .when(compact, |view| view.flex_shrink_0())
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(theme.secondary))
                    .when(!compact, |view| view.w(rems(7.)).min_w_0())
                    .when(compact, |view| view.flex_shrink_0())
                    .truncate()
                    .child(rivu_ui::truncated_label(
                        SharedString::from(format!("eq-label-{key}")),
                        label.clone(),
                    )),
            )
            .child(
                div()
                    .w(rems(0.4))
                    .flex_shrink_0()
                    .text_color(rgb(theme.accent))
                    .id(SharedString::from(format!("eq-draft-{key}")))
                    .tooltip(rivu_ui::text_tooltip(self.tr("processing-draft")))
                    .when(field.dirty, |view| view.child("·")),
            );
        if let Some(step) = step {
            for (suffix, glyph, hint, delta) in [
                ("less", "−", "processing-field-decrease", -step),
                ("more", "+", "processing-field-increase", step),
            ] {
                let key_owned = *key;
                let identity = self.field_control(key_owned);
                numeric = numeric.step(
                    rivu_ui::IconButton::new(
                        SharedString::from(format!("eq-step-{key}-{suffix}")),
                        glyph,
                        self.tr(hint),
                    )
                    .surface(crate::gui::appearance::material::surface(cx))
                    .enabled(enabled)
                    .build(
                        rivu_ui::IconButtonStyle::Quiet,
                        rivu_ui::IconButtonDensity::Compact,
                        cx,
                        Self::step_action(identity, delta),
                    )
                    .debug_selector(move || format!("eq-step-{key_owned}-{suffix}")),
                );
            }
        }
        control = control.child(numeric.into_div().flex_shrink_0());
        if !compact && matches!(key, EqField::Band(_, BandField::Channels)) {
            let key_owned = *key;
            let identity = self.field_control(key_owned);
            control = control.child(
                rivu_ui::IconButton::new(
                    SharedString::from(format!("apply-{key}")),
                    "",
                    self.tr("processing-apply"),
                )
                .surface(crate::gui::appearance::material::surface(cx))
                .enabled(enabled)
                .build(
                    rivu_ui::IconButtonStyle::Quiet,
                    rivu_ui::IconButtonDensity::Compact,
                    cx,
                    move |this, window, cx| {
                        if this.field_control_valid(&identity, window, cx) {
                            this.submit_field(&key_owned, cx);
                        }
                    },
                ),
            );
        }
        if self.band_numeric_range(key).is_some() {
            control = control.child(self.band_slider(key, label, enabled, cx));
        }
        control.opacity(if enabled { 1. } else { 0.5 })
    }
    // Numeric controls and curve nodes share the same committed target. A graph
    // drag previews its position locally; the existing release path commits it.
    fn update_response(&mut self, cx: &mut Context<Self>) {
        self.response_dirty = false;
        // The previous scene can still hold the displayed buffer. Reuse the spare
        // once released; never copy old samples just to overwrite all of them.
        if Arc::get_mut(&mut self.response_buffer).is_none() {
            self.response_buffer = Arc::new(Vec::with_capacity(self.frequencies.len()));
        }
        let Some((sample_rate, channel_count)) = self.format.and_then(|format| {
            format
                .known_sample_rate()
                .map(|sample_rate| (sample_rate, format.channels))
        }) else {
            self.maximum_frequency = 20_000.;
            Arc::get_mut(&mut self.response_buffer)
                .expect("unique response buffer")
                .clear();
            self.response_error = None;
            std::mem::swap(&mut self.response, &mut self.response_buffer);
            self.request_realized(cx);
            return;
        };
        let Some((_, maximum_frequency, _)) = self
            .band_numeric_range(&EqField::Band(0, BandField::FrequencyHz))
            .filter(|_| channel_count != 0)
        else {
            Arc::get_mut(&mut self.response_buffer)
                .expect("unique response buffer")
                .clear();
            self.response_error = Some(
                self.context
                    .i18n
                    .text("processing-response-unknown")
                    .to_owned(),
            );
            std::mem::swap(&mut self.response, &mut self.response_buffer);
            self.request_realized(cx);
            return;
        };
        self.maximum_frequency = maximum_frequency;
        self.response_channel = self.response_channel.min(channel_count - 1);
        if self.frequency_limit != self.maximum_frequency {
            self.frequency_limit = self.maximum_frequency;
            for (index, frequency) in self.frequencies.iter_mut().enumerate() {
                let minimum = graph_minimum_frequency(self.maximum_frequency);
                *frequency = minimum * (self.maximum_frequency / minimum).powf(index as f64 / 256.);
            }
        }
        if let Some(drag) = &self.drag {
            if let Some(band) = self.preview_config.bands.get_mut(drag.band) {
                band.frequency_hz = drag.frequency;
                band.gain_db = drag.gain;
            }
        } else if self.released_band.is_none()
            && let Some(FieldDrag {
                key: EqField::Band(index, field),
                value: Some(value),
                ..
            }) = &self.field_drag
        {
            let _ = EqualizerEdit::BandField {
                index: *index,
                field: field.numeric_edit(*value),
            }
            .apply_config(&mut self.preview_config, Some(sample_rate))
            .expect("slider preview band still exists");
        }
        let config = if self.uses_response_preview() {
            &self.preview_config
        } else {
            &self.config
        };
        let response = Arc::get_mut(&mut self.response_buffer).expect("unique response buffer");
        response.resize(self.frequencies.len(), 0.);
        #[cfg(test)]
        {
            self.response_computations += 1;
        }
        match config.sample_response_db(
            sample_rate,
            channel_count,
            self.response_channel,
            &self.frequencies,
            response,
        ) {
            Ok(()) => self.response_error = None,
            Err(error) => {
                response.clear();
                self.response_error = Some(error.to_string());
            }
        }
        std::mem::swap(&mut self.response, &mut self.response_buffer);
        self.request_realized(cx);
    }

    /// Graph FIR nodes plot the finite kernel next to its parametric target.
    /// Kernel design costs up to tens of milliseconds, so it runs off the UI
    /// thread: one job at a time, and only the latest request publishes. A
    /// superseded result keeps the previous curve but hides deviation marks.
    fn request_realized(&mut self, cx: &mut Context<Self>) {
        self.realized_generation = self.realized_generation.wrapping_add(1);
        self.realized_current = false;
        let Some(request) = self.realized_inputs() else {
            self.realized_task = None;
            if !self.realized.is_empty() {
                self.realized = Arc::new(Vec::new());
            }
            return;
        };
        if self.realized_task.is_some() {
            // The running job notices the newer generation and restarts.
            return;
        }
        let (config, sample_rate, channels, channel, taps) = request;
        let config = config.clone();
        let generation = self.realized_generation;
        let frequencies = self.frequencies;
        let job = cx.background_executor().spawn(async move {
            let mut realized = vec![0.; frequencies.len()];
            rivu_dsp::equalizer::fir::FirEqualizer::sample_response_db(
                &config,
                sample_rate,
                channels,
                channel,
                taps,
                &frequencies,
                &mut realized,
            )
            .map(|()| realized)
        });
        self.realized_task = Some(cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| {
                this.realized_task = None;
                if this.realized_generation != generation {
                    this.request_realized(cx);
                    return;
                }
                // A failed design hides only the realized curve, never the target.
                this.realized = Arc::new(result.unwrap_or_default());
                this.realized_current = true;
                cx.notify();
            });
        }));
    }

    fn uses_response_preview(&self) -> bool {
        self.drag.is_some()
            // A released node keeps its final response until the snapshot takes over.
            || self.released_band.is_some()
            || matches!(
                self.field_drag,
                Some(FieldDrag {
                    key: EqField::Band(..),
                    value: Some(_),
                    ..
                })
            )
    }

    fn realized_inputs(&self) -> Option<(&EqualizerConfig, u32, usize, usize, usize)> {
        let taps = target_fir_taps(&self.state, self.target)?;
        if !self.active || self.response_error.is_some() || self.response.is_empty() {
            return None;
        }
        let format = self.format?;
        let config = if self.uses_response_preview() {
            &self.preview_config
        } else {
            &self.config
        };
        Some((
            config,
            format.known_sample_rate()?,
            format.channels,
            self.response_channel,
            taps,
        ))
    }

    fn schedule_drag_response(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.response_frame_pending || !self.response_dirty {
            return;
        }
        self.response_frame_pending = true;
        let epoch = self.drag_epoch;
        let entity = cx.weak_entity();
        window.on_next_frame(move |window, cx| {
            let _ = entity.update(cx, |this, cx| {
                // Ending, cancelling, hiding or replacing a gesture retires its
                // callback even if another drag starts before this frame arrives.
                if this.drag_epoch != epoch || !this.response_frame_pending {
                    return;
                }
                this.response_frame_pending = false;
                let valid = if this.field_drag.is_some() {
                    this.slider_geometry_valid(window, cx)
                } else {
                    this.node_geometry_valid(window, cx)
                };
                if valid {
                    if let Some(drag) = &this.field_drag
                        && let Some(value) = drag.value
                    {
                        this.update_preview_field(&drag.key, value, cx);
                    } else if let Some(drag) = &this.drag {
                        for (field, value) in [
                            (BandField::FrequencyHz, drag.frequency),
                            (BandField::GainDb, drag.gain),
                        ] {
                            this.update_preview_field(&EqField::Band(drag.band, field), value, cx);
                        }
                    }
                    if this.response_dirty {
                        this.update_response(cx);
                    }
                    cx.notify();
                }
            });
        });
    }

    fn frequency_x(&self, frequency: f64) -> f32 {
        let minimum = graph_minimum_frequency(self.maximum_frequency);
        slider_fraction(frequency, (minimum, self.maximum_frequency, true))
    }

    fn graph_has_focus(&self, window: &Window) -> bool {
        self.band_focus
            .iter()
            .flatten()
            .any(|focus| focus.handle.is_focused(window))
    }

    fn register_pointer_handlers(
        weak: WeakEntity<Self>,
        panel: u64,
        window: &mut Window,
        _cx: &mut App,
    ) {
        let entity = weak.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Capture {
                let _ = entity.update(cx, |this, cx| {
                    if this.field_drag.is_some() {
                        if !event.dragging() {
                            this.cancel_pointer(cx);
                        } else {
                            this.move_field_slider(event.position, window, cx);
                            this.schedule_drag_response(window, cx);
                        }
                        window.prevent_default();
                    }
                    if this.drag.as_ref().is_some_and(|d| d.panel == panel) {
                        if !event.dragging() {
                            this.cancel_pointer(cx);
                        } else if this.node_geometry_valid(window, cx) {
                            this.move_node(event.position);
                            this.schedule_drag_response(window, cx);
                        }
                        window.prevent_default();
                    }
                });
            }
        });
        let entity = weak.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                let _ = entity.update(cx, |this, cx| {
                    if this.field_drag.is_some() {
                        // Sample the release itself; the last scheduled preview
                        // frame may not have painted yet.
                        this.move_field_slider(event.position, window, cx);
                        this.finish_field_slider(cx);
                    }
                    if this.drag.as_ref().is_some_and(|d| d.panel == panel)
                        && this.node_geometry_valid(window, cx)
                    {
                        this.move_node(event.position);
                        if let Some(drag) = this.take_drag() {
                            if drag.moved {
                                this.release_node_position(drag, cx);
                            } else if drag.member_count > 1 {
                                let current = drag.members[..drag.member_count]
                                    .iter()
                                    .position(|index| *index == drag.band)
                                    .unwrap_or(0);
                                let index = drag.members[(current + 1) % drag.member_count];
                                this.focus_graph_band(index, window, cx);
                            }
                            cx.notify();
                        }
                    }
                });
            }
        });
        window.on_mouse_event(move |_: &MouseExitEvent, phase, _, cx| {
            if phase == DispatchPhase::Capture {
                let _ = weak.update(cx, |this, cx| this.cancel_pointer(cx));
            }
        });
    }

    fn release_node_position(&mut self, drag: NodeDrag, cx: &mut Context<Self>) {
        let band = &self.config.bands[drag.band];
        let changed = band.frequency_hz != drag.frequency || band.gain_db != drag.gain;
        let admitted = changed
            && self
                .owner
                .update(cx, |owner, owner_cx| {
                    owner.submit_target_equalizer(
                        (self.target, self.revision, &self.config, self.format),
                        EqualizerEdit::BandField {
                            index: drag.band,
                            field: EqBandEdit::Position {
                                frequency_hz: drag.frequency,
                                gain_db: drag.gain,
                            },
                        },
                        None,
                        owner_cx,
                    )
                })
                .unwrap_or(false);
        if admitted {
            self.released_band = Some(drag.band);
            let band = &mut self.preview_config.bands[drag.band];
            band.frequency_hz = drag.frequency;
            band.gain_db = drag.gain;
            for (field, value) in [
                (BandField::FrequencyHz, drag.frequency),
                (BandField::GainDb, drag.gain),
            ] {
                self.update_preview_field(&EqField::Band(drag.band, field), value, cx);
            }
        } else {
            self.restore_position_fields(drag.band, cx);
        }
        if self.response_dirty || !admitted {
            self.update_response(cx);
        }
    }

    fn graph(&mut self, panel: u64, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = rivu_ui::theme::palette(cx);
        let measured = Rc::clone(&self.bounds);
        let curve = Arc::clone(&self.response);
        let realized_current = self.realized_current;
        let realized = Arc::clone(&self.realized);
        let nodes = self
            .config
            .bands
            .iter()
            .take(MAX_BANDS)
            .enumerate()
            .filter(|_| {
                self.band_numeric_range(&EqField::Band(0, BandField::FrequencyHz))
                    .is_some()
            })
            .map(|(i, b)| {
                let (frequency, gain) = self.preview_position(i, b);
                (i, self.frequency_x(frequency), (0.5 - gain / 48.) as f32)
            })
            .collect::<Vec<_>>();
        let selected = self.band;
        let bounds_copy = measured.clone();
        let weak = cx.entity().downgrade();
        let geometry_owner = weak.clone();
        let geometry_epoch = self.geometry_epoch;
        let ui_scale = self.state.system.config.ui_scale;
        let graph_epoch = self.graph_epoch;
        let revision = self.revision;
        let graph_focused = self.graph_has_focus(window);
        let mut controls = Vec::with_capacity(nodes.len());
        for &(index, x, y) in nodes
            .iter()
            .filter(|(index, _, _)| *index != selected)
            .chain(nodes.iter().filter(|(index, _, _)| *index == selected))
        {
            let focus = self.band_focus_handle(index, window, cx);
            let band = &self.config.bands[index];
            let (frequency, gain) = self.preview_position(index, band);
            let boundary = graph_frequency_boundary(frequency, self.maximum_frequency);
            let boundary_hint = boundary.map(|key| self.tr(key));
            let node_value = format!("{frequency:.1} Hz, {gain:.2} dB");
            let node_hint = match &boundary_hint {
                Some(hint) => format!("{node_value} · {hint}"),
                None => node_value.clone(),
            };
            let mut stack_count = 0usize;
            let mut representative = index;
            for &(other, other_x, other_y) in &nodes {
                let overlaps = if let Some((bounds, _)) = measured.get() {
                    let dx = f32::from(bounds.size.width) * (x - other_x);
                    let dy = f32::from(bounds.size.height) * (y - other_y);
                    dx * dx + dy * dy < 225.
                } else {
                    x == other_x && y == other_y
                };
                if overlaps {
                    stack_count += 1;
                    if other == selected || (representative != selected && other < representative) {
                        representative = other;
                    }
                }
            }
            controls.push(
                div()
                    .id(SharedString::from(format!("eq-node-{panel}-{index}")))
                    .debug_selector(move || format!("eq-node-{panel}-{index}"))
                    .absolute()
                    .left(relative(x))
                    .top(relative(y))
                    .ml(-px(11.))
                    .mt(-px(11.))
                    .size(px(22.))
                    .tab_index(0)
                    .tab_stop(!self.blocked)
                    .track_focus(&focus)
                    .role(Role::Slider)
                    .aria_label(SharedString::from(format!(
                        "{} {}: {}",
                        self.context.i18n.text("processing-node"),
                        index + 1,
                        boundary_hint
                            .clone()
                            .unwrap_or_else(|| self.tr("processing-node-help"))
                    )))
                    .aria_value(SharedString::from(node_value))
                    .tooltip(rivu_ui::text_tooltip(node_hint))
                    .border_2()
                    .rounded_full()
                    .border_color(rgb(if index == selected {
                        theme.accent
                    } else {
                        theme.muted
                    }))
                    .bg(rgb(if band.enabled {
                        if index == selected {
                            theme.accent
                        } else {
                            theme.secondary
                        }
                    } else {
                        theme.bg
                    }))
                    .text_color(rgb(if band.enabled {
                        theme.bg
                    } else if index == selected {
                        theme.accent
                    } else {
                        theme.muted
                    }))
                    .text_xs()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(match boundary {
                        Some("processing-frequency-below-graph") => format!("‹{}", index + 1),
                        Some(_) => format!("{}›", index + 1),
                        None => (index + 1).to_string(),
                    })
                    .opacity(
                        if boundary.is_some() || graph_focused || self.drag.is_some() {
                            1.
                        } else {
                            0.
                        },
                    )
                    .group_hover("eq-curve", |style| style.opacity(1.))
                    .focus(|style| style.opacity(1.).border_color(rgb(theme.accent)))
                    .when(stack_count > 1 && representative == index, |node| {
                        node.child(
                            div()
                                .absolute()
                                .left(px(14.))
                                .top(-px(14.))
                                .px_1()
                                .rounded_sm()
                                .bg(rgb(theme.panel))
                                .text_color(rgb(if index == selected {
                                    theme.accent
                                } else {
                                    theme.text
                                }))
                                .text_xs()
                                .whitespace_nowrap()
                                .child(self.context.i18n.format(
                                    "processing-overlap-count",
                                    &[("count", stack_count.into()), ("band", (index + 1).into())],
                                ))
                                .id(SharedString::from(format!("eq-stack-{panel}-{index}")))
                                .tooltip(rivu_ui::text_tooltip(self.tr("processing-overlap-help"))),
                        )
                    })
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                        if this.band_focus[index]
                            .as_ref()
                            .is_some_and(|current| current.handle == focus)
                            && focus.is_focused(window)
                            && this.active
                            && graph_epoch == this.graph_epoch
                            && revision == this.revision
                            && geometry_epoch == this.geometry_epoch
                            && this.controls_current(cx)
                            && this.bounds.get().is_some_and(|(_, geometry)| {
                                geometry
                                    == WindowGeometry::current(
                                        window,
                                        this.context.snapshot().system.config.ui_scale,
                                    )
                            })
                        {
                            this.node_key(index, event, cx);
                        }
                    }))
                    .into_any_element(),
            );
        }
        div()
            .id(("eq-graph", panel))
            .debug_selector(move || format!("eq-graph-{panel}"))
            .group("eq-curve")
            .relative()
            .w_full()
            .h(rems(12.))
            .flex_shrink_0()
            .bg(rgb(theme.bg).alpha(crate::gui::appearance::material::plot_background_alpha(cx)))
            .border_1()
            .border_color(rgb(theme.border))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    if !this.active
                        || this.blocked
                        || graph_epoch != this.graph_epoch
                        || revision != this.revision
                        || !this.controls_current(cx)
                    {
                        return;
                    }
                    let Some((bounds, geometry)) = measured.get() else {
                        return;
                    };
                    if geometry_epoch != this.geometry_epoch
                        || geometry
                            != WindowGeometry::current(
                                window,
                                this.context.snapshot().system.config.ui_scale,
                            )
                    {
                        return;
                    }
                    let mut members = [0; MAX_BANDS];
                    let mut member_count = 0;
                    let mut nearest = None;
                    let mut nearest_distance = f32::INFINITY;
                    for (index, band) in this.config.bands.iter().take(MAX_BANDS).enumerate() {
                        let x = bounds.origin.x
                            + bounds.size.width * this.frequency_x(band.frequency_hz);
                        let y = bounds.origin.y
                            + bounds.size.height * ((0.5 - band.gain_db / 48.) as f32);
                        let dx = f32::from(x - event.position.x);
                        let dy = f32::from(y - event.position.y);
                        let distance = dx * dx + dy * dy;
                        if distance < 225. {
                            members[member_count] = index;
                            member_count += 1;
                            if distance < nearest_distance {
                                nearest = Some(index);
                                nearest_distance = distance;
                            }
                        }
                    }
                    let target = if members[..member_count].contains(&this.band) {
                        Some(this.band)
                    } else {
                        nearest
                    };
                    if let Some(index) = target {
                        let Some(b) = this.config.bands.get(index) else {
                            return;
                        };
                        let frequency = b.frequency_hz;
                        let gain = b.gain_db;
                        this.focus_graph_band(index, window, cx);
                        if this.pointer_locked(cx) {
                            cx.notify();
                            return;
                        }
                        let subscriptions = [
                            cx.observe_window_activation(window, |this, window, cx| {
                                if !window.is_window_active() {
                                    this.cancel_pointer(cx)
                                }
                            }),
                            cx.observe_window_visibility(window, |this, visibility, _, cx| {
                                if !matches!(visibility, WindowVisibility::Visible) {
                                    this.cancel_pointer(cx)
                                }
                            }),
                        ];
                        this.cancel_pointer(cx);
                        this.copy_preview_config();
                        this.pointer_count.set(this.pointer_count.get() + 1);
                        this.drag = Some(NodeDrag {
                            panel,
                            band: index,
                            members,
                            member_count,
                            press_position: event.position,
                            moved: false,
                            original_frequency: frequency,
                            original_gain: gain,
                            bounds,
                            geometry,
                            geometry_epoch,
                            frequency,
                            gain,
                            _subscriptions: subscriptions,
                        });
                        cx.stop_propagation();
                        cx.notify();
                    }
                }),
            )
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let geometry = WindowGeometry::current(window, ui_scale);
                        let _ = geometry_owner.update(cx, |this, cx| {
                            if geometry_epoch != this.geometry_epoch {
                                return;
                            }
                            if bounds_copy.get() != Some((bounds, geometry)) {
                                cx.notify();
                            }
                            bounds_copy.set(Some((bounds, geometry)));
                            if this.drag.as_ref().is_some_and(|d| {
                                d.panel == panel && (d.bounds != bounds || d.geometry != geometry)
                            }) {
                                this.cancel_pointer(cx);
                            }
                        });
                        bounds
                    },
                    move |bounds, _, window, cx| {
                        Self::register_pointer_handlers(weak.clone(), panel, window, cx);
                        let mut grid = PathBuilder::stroke(px(1.));
                        for fraction in [0., 0.25, 0.5, 0.75, 1.] {
                            let y = bounds.origin.y + bounds.size.height * fraction;
                            grid.move_to(point(bounds.origin.x, y));
                            grid.line_to(point(bounds.right(), y));
                        }
                        for fraction in [0., 0.25, 0.5, 0.75, 1.] {
                            let x = bounds.origin.x + bounds.size.width * fraction;
                            grid.move_to(point(x, bounds.origin.y));
                            grid.line_to(point(x, bounds.bottom()));
                        }
                        if let Ok(path) = grid.build() {
                            window.paint_path(path, rgb(theme.border));
                        }
                        let x = |i: usize| bounds.origin.x + bounds.size.width * (i as f32 / 256.);
                        let y = |db: f64| {
                            bounds.origin.y
                                + bounds.size.height * (0.5 - db.clamp(-24., 24.) as f32 / 48.)
                        };
                        let line = |values: &[f64], builder: PathBuilder| {
                            let mut path = builder;
                            for (i, &db) in values.iter().enumerate() {
                                if i == 0 {
                                    path.move_to(point(x(i), y(db)));
                                } else {
                                    path.line_to(point(x(i), y(db)));
                                }
                            }
                            path.build().ok()
                        };
                        if realized.len() == curve.len() && !curve.is_empty() {
                            // Shade only visible gaps, and only when both curves
                            // describe the same edit; one quad per sample keeps
                            // the path bounded by the 257-point frequency grid.
                            let mut gap = PathBuilder::fill();
                            let mut any = false;
                            for i in (1..curve.len()).filter(|_| realized_current) {
                                let deviates =
                                    |j: usize| (realized[j] - curve[j]).abs() >= FIR_DEVIATION_DB;
                                if !deviates(i - 1) && !deviates(i) {
                                    continue;
                                }
                                any = true;
                                gap.move_to(point(x(i - 1), y(curve[i - 1])));
                                gap.line_to(point(x(i), y(curve[i])));
                                gap.line_to(point(x(i), y(realized[i])));
                                gap.line_to(point(x(i - 1), y(realized[i - 1])));
                                gap.close();
                            }
                            if any && let Ok(path) = gap.build() {
                                window.paint_path(path, rgb(theme.warning).alpha(0.35));
                            }
                            let dash = PathBuilder::stroke(px(1.5)).dash_array(&[px(5.), px(4.)]);
                            if let Some(path) = line(&curve, dash) {
                                window.paint_path(path, rgb(theme.muted));
                            }
                            if let Some(path) = line(&realized, PathBuilder::stroke(px(2.))) {
                                window.paint_path(path, rgb(theme.accent));
                            }
                        } else if !curve.is_empty()
                            && let Some(path) = line(&curve, PathBuilder::stroke(px(2.)))
                        {
                            window.paint_path(path, rgb(theme.accent));
                        }
                    },
                )
                .size_full(),
            )
            .children(controls)
            .when_some(self.fir_deviation_caption(), |graph, text| {
                // Painted text only: no id or listeners, so presses fall through
                // to the graph's node hit-testing underneath.
                graph.child(
                    div()
                        .absolute()
                        .bottom(px(2.))
                        .right(px(4.))
                        .px_1()
                        .rounded_sm()
                        .bg(rgb(theme.bg).alpha(0.75))
                        .text_xs()
                        .text_color(rgb(theme.muted))
                        .debug_selector(move || format!("eq-fir-caption-{panel}"))
                        .child(text),
                )
            })
            .into_any_element()
    }

    /// Compact in-plot legend and largest realized-vs-target FIR deviation.
    fn fir_deviation_caption(&self) -> Option<String> {
        if !self.realized_current
            || self.realized.len() != self.response.len()
            || self.response.is_empty()
        {
            return None;
        }
        let (index, deviation) = self
            .realized
            .iter()
            .zip(self.response.iter())
            .map(|(realized, target)| realized - target)
            .enumerate()
            .filter(|(_, deviation)| deviation.is_finite())
            .fold((0, 0.0_f64), |best, (index, deviation)| {
                if deviation.abs() > best.1.abs() {
                    (index, deviation)
                } else {
                    best
                }
            });
        Some(self.context.i18n.format(
            "processing-fir-deviation",
            &[
                ("deviation", format!("{deviation:+.1}").into()),
                (
                    "frequency",
                    format!("{:.0}", self.frequencies[index]).into(),
                ),
                ("threshold", format!("{FIR_DEVIATION_DB}").into()),
            ],
        ))
    }

    fn node_key(&mut self, index: usize, event: &KeyDownEvent, cx: &mut Context<Self>) {
        if !self.active || self.blocked || event.keystroke.modifiers != Modifiers::default() {
            return;
        }
        if event.keystroke.key == "escape" {
            self.cancel_pointer(cx);
            cx.stop_propagation();
            return;
        }
        let Some(band) = self.config.bands.get(index) else {
            return;
        };
        if event.keystroke.key == "delete" {
            if self.config_locked() {
                return;
            }
            self.cancel_pointer(cx);
            self.band = index;
            self.sync_fields(cx);
            self.eq(EqualizerEdit::RemoveBand { index }, cx);
            cx.stop_propagation();
            return;
        }
        // These are explicit control actions, not numeric input events.
        let (field, value) = match event.keystroke.key.as_str() {
            "left" | "right" => {
                let key = EqField::Band(index, BandField::FrequencyHz);
                let Some((minimum, maximum, _)) = self.band_numeric_range(&key) else {
                    return;
                };
                let steps = if event.keystroke.key == "left" {
                    -1.
                } else {
                    1.
                };
                let minimum = minimum.max(graph_minimum_frequency(self.maximum_frequency));
                let maximum = maximum.min(self.maximum_frequency).max(minimum);
                let current = self.live_number(&key, cx).unwrap_or(band.frequency_hz);
                (
                    key,
                    (current * 2.0_f64.powf(steps / 12.)).clamp(minimum, maximum),
                )
            }
            "up" | "down"
                if matches!(
                    band.kind,
                    FilterKind::Peak | FilterKind::LowShelf | FilterKind::HighShelf
                ) =>
            {
                let key = EqField::Band(index, BandField::GainDb);
                let step = if event.keystroke.key == "up" {
                    0.5
                } else {
                    -0.5
                };
                let current = self.live_number(&key, cx).unwrap_or(band.gain_db);
                (key, (current + step).clamp(-24., 24.))
            }
            "enter" | "space" => {
                self.band = index;
                self.sync_fields(cx);
                cx.notify();
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        if self.pointer_locked(cx) {
            return;
        }
        self.cancel_pointer(cx);
        self.band = index;
        self.sync_fields(cx);
        self.submit_numeric_step(&field, value, cx);
        cx.stop_propagation();
    }

    /// The current draft, not the last render, is the base for repeated steps.
    fn live_number(&self, key: &EqField, cx: &App) -> Option<f64> {
        let field = self.fields.get(key).filter(|field| field.dirty)?;
        let value = field.input.read(cx).text().trim().parse::<f64>().ok()?;
        value.is_finite().then_some(value)
    }

    fn move_node(&mut self, position: Point<Pixels>) {
        let frequency_range = self.band_numeric_range(&EqField::Band(0, BandField::FrequencyHz));
        if let Some(drag) = self.drag.as_mut() {
            if drag.bounds.size.width <= px(0.) || drag.bounds.size.height <= px(0.) {
                return;
            }
            let delta = position - drag.press_position;
            let dx = f32::from(delta.x);
            let dy = f32::from(delta.y);
            if !drag.moved && dx * dx + dy * dy < 9. {
                return;
            }
            let previous = (drag.frequency, drag.gain);
            drag.moved = true;
            drag.frequency = if delta.x == px(0.) || frequency_range.is_none() {
                drag.original_frequency
            } else {
                let minimum = graph_minimum_frequency(self.maximum_frequency);
                let original_x = (drag.original_frequency / minimum).ln()
                    / (self.maximum_frequency / minimum).ln();
                let x = (original_x + (delta.x / drag.bounds.size.width) as f64).clamp(0., 1.);
                minimum * (self.maximum_frequency / minimum).powf(x)
            };
            let kind = self.config.bands[drag.band].kind;
            if matches!(
                kind,
                FilterKind::Peak | FilterKind::LowShelf | FilterKind::HighShelf
            ) {
                drag.gain = (drag.original_gain - (delta.y / drag.bounds.size.height) as f64 * 48.)
                    .clamp(-24., 24.);
            }
            if previous != (drag.frequency, drag.gain) {
                self.response_dirty = true;
            }
        }
    }

    fn choose_response_channel(&mut self, index: usize, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(channel) = self.channel_choices.item(index).map(|item| item.value) {
            self.response_channel = channel;
            self.update_response(cx);
        }
        self.channel_choices.close();
        cx.notify();
    }

    fn dismiss_response_channels(
        &mut self,
        _: &MouseDownEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.channel_choices.close();
        cx.notify();
        true
    }

    fn equalizer_view(&mut self, panel: u64, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let theme = rivu_ui::theme::palette(cx);
        let graph = self.graph(panel, window, cx);
        let count_control = row()
            .gap_1()
            .flex_shrink_0()
            .child(caption(theme, self.tr("processing-band-count-label")))
            .child(
                div()
                    .w(rems(3.))
                    .id(("eq-band-count", panel))
                    .debug_selector(move || format!("eq-band-count-{panel}"))
                    .tooltip(rivu_ui::text_tooltip(self.tr("processing-band-count-help")))
                    .child(self.fields[&EqField::BandCount].input.clone()),
            );
        let gains = row()
            .min_w_0()
            .flex_wrap()
            .gap_2()
            .child(self.field_view(
                &EqField::PreampDb,
                self.tr("processing-input-gain-short"),
                !self.input_locked(),
                cx,
            ))
            .child(self.field_view(
                &EqField::OutputGainDb,
                self.tr("processing-output-gain-short"),
                !self.input_locked(),
                cx,
            ));
        let mut controls = row()
            .min_w_0()
            .flex_wrap()
            .gap_2()
            .child(
                count_control
                    .pr_2()
                    .border_r_1()
                    .border_color(rgb(theme.border)),
            )
            .child(gains.flex_1().flex_basis(rems(17.)));
        let mut curve = column().gap_1().min_w_0();
        if let Some(EqualizerFormat {
            channels: channel_count,
            ..
        }) = self.format
            && channel_count > 1
        {
            let anchor = Rc::clone(&self.channel_anchor);
            let measure = canvas(
                move |bounds, _, _| {
                    anchor.set(Some(bounds));
                },
                |_, _, _, _| {},
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full();
            let response_label = self.tr("processing-response-channel");
            let trigger = rivu_ui::ChoiceSelect::new(
                ("eq-response-channel", panel),
                format!(
                    "{} {}",
                    self.tr("processing-response-channel"),
                    self.response_channel + 1
                ),
            )
            .surface(crate::gui::appearance::material::surface(cx))
            .build(
                self,
                |this| Some(&mut this.channel_choices),
                cx,
                move |this, _, cx| {
                    if this.channel_choices.is_open() {
                        this.channel_choices.close();
                    } else {
                        this.channel_choices.open(
                            (0..channel_count).map(|channel| {
                                rivu_ui::ChoiceItem::new(channel, (channel + 1).to_string())
                            }),
                            this.response_channel,
                        );
                    }
                    cx.notify();
                },
                Self::choose_response_channel,
                |this, _, cx| {
                    this.channel_choices.close();
                    cx.notify();
                },
            )
            .w_auto()
            .flex_shrink_0()
            .relative()
            .aria_label(response_label)
            .debug_selector(move || format!("eq-response-channel-{panel}"))
            .child(measure);
            controls = controls.child(trigger);
        }
        curve = curve.child(graph);
        if !self.response.is_empty() {
            let mut labels = row().justify_between().gap_1();
            for fraction in [0., 0.25, 0.5, 0.75, 1.] {
                let minimum = graph_minimum_frequency(self.maximum_frequency);
                let frequency = minimum * (self.maximum_frequency / minimum).powf(fraction);
                labels = labels.child(caption(
                    theme,
                    if frequency >= 1000. {
                        format!("{:.1}k", frequency / 1000.)
                    } else {
                        format!("{frequency:.0}")
                    },
                ));
            }
            curve = curve.child(labels);
        }
        if let Some(error) = &self.response_error {
            curve = curve.child(caption(theme, error.clone()).text_color(rgb(theme.error)));
        } else if self.format.is_none() {
            curve = curve.child(caption(theme, self.tr("processing-response-unknown")));
        }
        let mut precision = column().gap_1().min_w_0();
        let presets = row()
            .min_w_0()
            .items_start()
            .gap_2()
            .child(
                rivu_ui::IconButton::new(
                    ("eq-enable", panel),
                    "󰓃",
                    self.tr(if self.config.enabled {
                        "processing-eq-disable"
                    } else {
                        "processing-eq-enable"
                    }),
                )
                .surface(crate::gui::appearance::material::surface(cx))
                .toggled(self.config.enabled)
                .enabled(!self.blocked && self.pending == 0)
                .build(
                    rivu_ui::IconButtonStyle::Quiet,
                    rivu_ui::IconButtonDensity::Compact,
                    cx,
                    |this, _, cx| this.eq(EqualizerEdit::Enabled(!this.config.enabled), cx),
                )
                .debug_selector(move || format!("eq-enable-{panel}")),
            )
            .when(self.target == EqTarget::Monitor, |view| {
                let preset = self
                    .owner
                    .update(cx, |owner, cx| owner.preset_view(panel, window, cx))
                    .ok();
                view.child(div().flex_1().max_w_full().min_w_0().children(preset))
            });
        let restores_preset = self.target == EqTarget::Monitor
            && self
                .owner
                .upgrade()
                .is_some_and(|owner| owner.read(cx).equalizer_editors.loaded_preset.is_some());
        let reset_controls = row()
            .gap_1()
            .flex_shrink_0()
            .child(
                rivu_ui::IconButton::new(
                    ("eq-reset", panel),
                    "󰑓",
                    self.tr(if matches!(self.target, EqTarget::Node(_)) {
                        "processing-eq-reset-node"
                    } else if restores_preset {
                        "processing-eq-restore-preset"
                    } else {
                        "processing-eq-clear-parameters"
                    }),
                )
                .surface(crate::gui::appearance::material::surface(cx))
                .enabled(!self.reset_locked(cx))
                .build(
                    rivu_ui::IconButtonStyle::Quiet,
                    rivu_ui::IconButtonDensity::Compact,
                    cx,
                    |this, _, cx| {
                        let owner = this.owner.clone();
                        let target = this.target;
                        let revision = this.revision;
                        let format = this.format;
                        // Release the initiating editor before retiring all
                        // unsubmitted parameter drafts across this target's panels.
                        cx.defer(move |cx| {
                            let _ = owner.update(cx, |owner, cx| {
                                owner.reset_target_equalizer(target, revision, format, cx);
                            });
                        });
                    },
                )
                .debug_selector(move || format!("eq-reset-{panel}")),
            )
            .child(
                rivu_ui::icon("", cx)
                    .text_color(rgb(theme.secondary))
                    .id(("eq-help", panel))
                    .tooltip(rivu_ui::text_tooltip(self.tr("processing-graph-help"))),
            );
        let tools = row()
            .min_w_0()
            .flex_wrap()
            .gap_2()
            .child(presets.flex_shrink_0())
            .child(
                row()
                    .min_w_0()
                    .flex_1()
                    .flex_wrap()
                    .gap_1()
                    .justify_end()
                    .id(("eq-bank-tools", panel))
                    .child(reset_controls),
            );
        let eq = &self.config;
        if let Some(band) = eq.bands.get(self.band) {
            let index = self.band;
            let enabled_control = self.field_control(EqField::Band(index, BandField::Channels));
            let solo_control = enabled_control.clone();
            let remove_control = enabled_control.clone();
            let frequency = self
                .drag
                .as_ref()
                .filter(|drag| drag.band == index)
                .map_or(band.frequency_hz, |drag| drag.frequency);
            if let Some(boundary) = graph_frequency_boundary(frequency, self.maximum_frequency) {
                precision = precision.child(
                    caption(
                        theme,
                        self.context.i18n.format(
                            "processing-frequency-boundary",
                            &[
                                ("band", (index + 1).into()),
                                ("frequency", format!("{frequency:.1}").into()),
                                ("boundary", self.tr(boundary).to_string().into()),
                            ],
                        ),
                    )
                    .id(("eq-frequency-boundary", panel))
                    .debug_selector(move || format!("eq-frequency-boundary-{panel}"))
                    .text_color(rgb(theme.accent)),
                );
            }
            let kind_key = match band.kind {
                FilterKind::Peak => "processing-peak",
                FilterKind::LowShelf => "processing-low-shelf",
                FilterKind::HighShelf => "processing-high-shelf",
                FilterKind::LowPass => "processing-low-pass",
                FilterKind::HighPass => "processing-high-pass",
                FilterKind::BandPass => "processing-band-pass",
                FilterKind::Notch => "processing-notch",
            };
            let title = self.context.i18n.format(
                "processing-band-properties",
                &[
                    ("band", (index + 1).into()),
                    ("kind", self.tr(kind_key).to_string().into()),
                ],
            );
            let title = if band.enabled {
                title.to_string()
            } else {
                format!("{title} · {}", self.tr("processing-band-disabled"))
            };
            precision = precision.child(
                row()
                    .min_w_0()
                    .gap_2()
                    .id(("eq-band-properties", panel))
                    .debug_selector(move || format!("eq-band-properties-{panel}"))
                    .pb_1()
                    .border_b_1()
                    .border_color(rgb(theme.border))
                    .child(
                        div()
                            .text_xs()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_color(rgb(theme.accent))
                            .id(("eq-band-title", panel))
                            .child(rivu_ui::truncated_label("eq-band-title-text", title)),
                    )
                    .child(
                        row()
                            .gap_1()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .child(checkbox(
                                ("band-enabled", panel),
                                self.tr("processing-enabled"),
                                band.enabled,
                                !self.config_locked(),
                                crate::gui::appearance::material::surface(cx),
                                cx,
                                move |this, value, cx| {
                                    if this.field_control_current(&enabled_control, cx) {
                                        this.band_edit(index, EqBandEdit::Enabled(value), cx);
                                    }
                                },
                            ))
                            .child(checkbox(
                                ("band-solo", panel),
                                self.tr("processing-solo"),
                                band.solo,
                                !self.config_locked(),
                                crate::gui::appearance::material::surface(cx),
                                cx,
                                move |this, value, cx| {
                                    if this.field_control_current(&solo_control, cx) {
                                        this.band_edit(index, EqBandEdit::Solo(value), cx);
                                    }
                                },
                            ))
                            .child(
                                rivu_ui::IconButton::new(
                                    ("remove-band", panel),
                                    "󰆴",
                                    self.tr("processing-remove-band"),
                                )
                                .surface(crate::gui::appearance::material::surface(cx))
                                .enabled(!self.config_locked())
                                .build(
                                    rivu_ui::IconButtonStyle::Quiet,
                                    rivu_ui::IconButtonDensity::Compact,
                                    cx,
                                    move |this, window, cx| {
                                        if this.field_control_valid(&remove_control, window, cx) {
                                            this.eq(EqualizerEdit::RemoveBand { index }, cx);
                                        }
                                    },
                                ),
                            ),
                    ),
            );
            let mut types = row().flex_wrap().gap_1();
            for (kind, key) in [
                (FilterKind::Peak, "processing-peak"),
                (FilterKind::LowShelf, "processing-low-shelf"),
                (FilterKind::HighShelf, "processing-high-shelf"),
                (FilterKind::LowPass, "processing-low-pass"),
                (FilterKind::HighPass, "processing-high-pass"),
                (FilterKind::BandPass, "processing-band-pass"),
                (FilterKind::Notch, "processing-notch"),
            ] {
                let identity = self.field_control(EqField::Band(index, BandField::Channels));
                types = types.child(disabled_control(
                    theme,
                    crate::gui::appearance::material::button(
                        SharedString::from(format!("band-kind-{kind:?}")),
                        self.tr(key),
                        cx,
                        move |this, window, cx| {
                            if this.field_control_valid(&identity, window, cx) {
                                this.band_edit(index, EqBandEdit::Kind(kind), cx);
                            }
                        },
                    )
                    .map(|view| {
                        rivu_ui::active_control(
                            theme,
                            view,
                            kind == band.kind,
                            crate::gui::appearance::material::surface(cx),
                        )
                    })
                    .when(kind == band.kind, |view| {
                        view.border_color(rgb(theme.accent))
                    }),
                    self.config_locked(),
                ));
            }
            precision = precision.child(types);
            for (name, key, applicable) in [
                (BandField::FrequencyHz, "processing-frequency", true),
                (
                    BandField::GainDb,
                    "processing-gain",
                    matches!(
                        band.kind,
                        FilterKind::Peak | FilterKind::LowShelf | FilterKind::HighShelf
                    ),
                ),
                (
                    BandField::Q,
                    "processing-q",
                    !matches!(band.kind, FilterKind::LowShelf | FilterKind::HighShelf),
                ),
                (
                    BandField::ShelfSlope,
                    "processing-shelf-slope",
                    matches!(band.kind, FilterKind::LowShelf | FilterKind::HighShelf),
                ),
                (
                    BandField::Stages,
                    "processing-stages",
                    !matches!(
                        band.kind,
                        FilterKind::Peak | FilterKind::LowShelf | FilterKind::HighShelf
                    ),
                ),
                (BandField::Channels, "processing-channels", true),
            ] {
                if applicable {
                    precision = precision.child(self.field_view(
                        &EqField::Band(index, name),
                        self.tr(key),
                        !self.input_locked(),
                        cx,
                    ));
                }
            }
        }
        let body = column()
            .min_w_0()
            .gap_2()
            .child(curve)
            .when(!eq.bands.is_empty(), |view| view.child(precision));
        column()
            .min_w_0()
            .gap_2()
            .child(tools)
            .child(controls)
            .child(body)
            .when(self.channel_choices.is_open(), |view| {
                if let Some(anchor) = self.channel_anchor.get() {
                    view.child(
                        rivu_ui::ChoicePopup::new(
                            ("eq-channel-choice", panel),
                            ("eq-channel-scroll", panel),
                            anchor,
                        )
                        .render(
                            self,
                            |this| &this.channel_choices,
                            Self::choose_response_channel,
                            Self::dismiss_response_channels,
                            window,
                            cx,
                        ),
                    )
                } else {
                    view
                }
            })
    }
}

impl Drop for EqualizerEditor {
    fn drop(&mut self) {
        self.take_drag();
        self.take_field_drag();
    }
}

impl Render for EqualizerEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.active {
            return div();
        }
        let panel = self.panel;
        self.equalizer_view(panel, window, cx)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape"
                    && (this.drag.is_some() || this.field_drag.is_some())
                {
                    this.cancel_pointer(cx);
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .when(self.blocked, |view| view.opacity(0.5))
            .when_some(self.error.clone(), |view, error| {
                view.child(
                    caption(rivu_ui::theme::palette(cx), error)
                        .text_color(rgb(rivu_ui::theme::palette(cx).error)),
                )
            })
    }
}

fn target_config(state: &GuiSnapshot, target: EqTarget) -> Option<&EqualizerConfig> {
    match target {
        EqTarget::Monitor => Some(&state.system.config.equalizer),
        EqTarget::Node(id) => state
            .system
            .config
            .processing_graph
            .nodes
            .iter()
            .find_map(|node| {
                if node.id != id {
                    return None;
                }
                match &node.kind {
                    GraphNodeKind::Equalizer { config, .. } => Some(config),
                    _ => None,
                }
            }),
    }
}

fn target_fir_taps(state: &GuiSnapshot, target: EqTarget) -> Option<usize> {
    let EqTarget::Node(id) = target else {
        return None;
    };
    state
        .system
        .config
        .processing_graph
        .nodes
        .iter()
        .find_map(|node| match &node.kind {
            GraphNodeKind::Equalizer {
                implementation: EqImplementation::LinearPhase { taps },
                ..
            } if node.id == id => Some(*taps),
            _ => None,
        })
}

impl AudioProcessing {
    fn reset_target_equalizer(
        &mut self,
        target: EqTarget,
        revision: u64,
        format: EqFormat,
        cx: &mut Context<Self>,
    ) {
        // Replace is bank-wide: never construct it ahead of an in-flight edit.
        if self.pending > 0 || matches!(target, EqTarget::Node(_)) && self.graph_busy() {
            return;
        }
        let state = self.context.snapshot();
        let Some(config) = target_config(&state, target).filter(|config| config.enabled) else {
            return;
        };
        if state.equalizer_format() != format
            || matches!(target, EqTarget::Node(_))
                && (state.system.config.processing_graph.revision != revision
                    || self.state.system.config.processing_graph.revision != revision)
        {
            self.error = Some(self.tr("processing-editor-stale").to_string());
            cx.notify();
            return;
        }
        let config = config.clone();
        if let EqTarget::Node(id) = target {
            self.discard_graph_node(id, cx);
        }
        if let Some(editor) = self.equalizer_editors.editors.get(&target) {
            editor.update(cx, |editor, cx| {
                editor.cancel_pointer(cx);
                for field in editor.fields.values_mut() {
                    field.dirty = false;
                    field.draft_revision = None;
                    field.generation = field.generation.wrapping_add(1);
                    let text = field.committed.clone();
                    field.input.update(cx, |input, cx| input.set_text(text, cx));
                }
                editor.prune_inputs();
                cx.notify();
            });
        }
        let next = if target == EqTarget::Monitor {
            self.equalizer_editors
                .loaded_preset
                .clone()
                .map(|mut preset| {
                    preset.enabled = config.enabled;
                    preset
                })
        } else {
            None
        }
        .unwrap_or_else(|| reset_equalizer_config(&config));
        match target {
            EqTarget::Monitor => {
                self.submit_target_equalizer(
                    (target, revision, &config, format),
                    EqualizerEdit::Replace { config: next },
                    None,
                    cx,
                );
            }
            EqTarget::Node(id) => {
                let mut submission = NodeEqualizerSubmission {
                    config: next,
                    field_submit: false,
                    revision,
                    node: id,
                    fields: Vec::new(),
                };
                let config = std::mem::take(&mut submission.config);
                self.equalizer_editors.pending_node_focus_reset = Some((id, revision));
                self.graph_edit_equalizer(
                    GraphEdit::Replace {
                        id,
                        kind: GraphNodeKind::Equalizer {
                            config,
                            implementation: Default::default(),
                        },
                    },
                    Some(submission),
                    cx,
                );
            }
        }
    }

    pub(super) fn eq(&mut self, edit: EqualizerEdit, cx: &mut Context<Self>) {
        if !self.context.snapshot().system.config.equalizer.enabled
            && !matches!(edit, EqualizerEdit::Enabled(_))
        {
            return;
        }
        self.send(
            Command::EqualizerEdit {
                expected_revision: self.context.snapshot().revisions.configuration,
                edit,
            },
            cx,
        );
    }

    fn equalizer_blocked(&self, target: EqTarget) -> bool {
        matches!(target, EqTarget::Node(_)) && (self.graph_busy() || self.graph_has_drafts())
    }

    fn collecting_equalizer_target(&self) -> Option<(EqTarget, u64)> {
        if self.graph_has_drafts() {
            return None;
        }
        self.graph_collecting_equalizer_input()
            .map(|(id, revision)| (EqTarget::Node(id), revision))
    }

    fn submit_target_equalizer(
        &mut self,
        source: (EqTarget, u64, &EqualizerConfig, EqFormat),
        edit: EqualizerEdit,
        submitted: Option<SubmittedField>,
        cx: &mut Context<Self>,
    ) -> bool {
        let releases_node = matches!(
            edit,
            EqualizerEdit::BandField {
                field: EqBandEdit::Position { .. },
                ..
            }
        );
        if releases_node && self.pending != 0 {
            return false;
        }
        let (target, revision, expected, expected_format) = source;
        let snapshot = self.context.snapshot();
        if target_config(&snapshot, target) != Some(expected)
            || snapshot.equalizer_format() != expected_format
            || matches!(target, EqTarget::Node(_))
                && (self.equalizer_blocked(target)
                    || snapshot.system.config.processing_graph.revision != revision
                    || self.state.system.config.processing_graph.revision != revision)
        {
            self.error = Some(self.context.i18n.text("processing-editor-stale").to_owned());
            cx.notify();
            return false;
        }
        if matches!(target, EqTarget::Node(_))
            && let EqualizerEdit::RemoveBand { index } = &edit
        {
            self.equalizer_editors
                .removing
                .insert(target, (expected.clone(), *index));
        }
        match target {
            EqTarget::Monitor => self.enqueue_submission(
                Submission {
                    command: Command::EqualizerEdit {
                        expected_revision: snapshot.revisions.configuration,
                        edit,
                    },
                    field: None,
                    equalizer_field: submitted,
                },
                cx,
            ),
            EqTarget::Node(id) => {
                let Some(node) = snapshot
                    .system
                    .config
                    .processing_graph
                    .nodes
                    .iter()
                    .find(|node| node.id == id)
                else {
                    return false;
                };
                let GraphNodeKind::Equalizer {
                    config,
                    implementation,
                } = &node.kind
                else {
                    return false;
                };
                let mut next = config.clone();
                let sample_rate = expected_format.map(|format| format.sample_rate);
                let field_submit = submitted.is_some();
                let replaces_band_identity = replaces_band_identity(&edit);
                match edit.apply_config(&mut next, sample_rate) {
                    Ok(None) => {
                        let mut submission = NodeEqualizerSubmission {
                            config: next,
                            field_submit: field_submit && !replaces_band_identity,
                            revision,
                            node: id,
                            fields: submitted.into_iter().collect(),
                        };
                        let config = std::mem::take(&mut submission.config);
                        if replaces_band_identity {
                            self.equalizer_editors.pending_node_focus_reset = Some((id, revision));
                        }
                        self.graph_edit_equalizer(
                            GraphEdit::Replace {
                                id,
                                kind: GraphNodeKind::Equalizer {
                                    config,
                                    implementation: *implementation,
                                },
                            },
                            Some(submission),
                            cx,
                        );
                    }
                    Ok(Some(_)) => {
                        self.error = Some(
                            self.context
                                .i18n
                                .text("processing-editor-monitor-only")
                                .to_owned(),
                        );
                        cx.notify();
                        return false;
                    }
                    Err(error) => {
                        self.error = Some(error.to_string());
                        cx.notify();
                        return false;
                    }
                }
            }
        }
        if releases_node {
            // Releases require an empty queue: the very next completion owns this preview.
            self.equalizer_editors.released_target = Some(target);
        }
        true
    }

    pub(super) fn finish_released_equalizer_position(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.equalizer_editors.released_target.take() else {
            return;
        };
        if let Some(editor) = self.equalizer_editors.editors.get(&target) {
            editor.update(cx, |editor, cx| {
                if editor.retire_node_preview(cx) {
                    editor.response_dirty = true;
                    if editor.active {
                        editor.update_response(cx);
                    }
                    cx.notify();
                }
            });
        }
    }

    fn equalizer_editor(
        &mut self,
        panel: u64,
        target: EqTarget,
        config: &EqualizerConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<EqualizerEditor> {
        self.bind_panel(panel, cx);
        if self.equalizer_editors.active != Some((panel, target)) {
            if let Some((previous, _)) = self.equalizer_editors.active {
                self.deactivate_equalizer_panel(previous, window, cx);
            }
            self.equalizer_editors.active = Some((panel, target));
        }
        if let Some(editor) = self.equalizer_editors.editors.get(&target) {
            let editor = editor.clone();
            let availability = EqAvailability {
                blocked: self.equalizer_blocked(target),
                pending: self.pending,
                format: self.state.equalizer_format(),
                collecting_revision: self
                    .collecting_equalizer_target()
                    .filter(|(pending_target, _)| *pending_target == target)
                    .map(|(_, revision)| revision),
            };
            editor.update(cx, |editor, cx| {
                editor.panel = panel;
                editor.reconcile(
                    Rc::clone(&self.state),
                    config,
                    availability,
                    self.geometry_epoch,
                    cx,
                );
                if !editor.active {
                    editor.active = true;
                    editor.sync_fields(cx);
                    if editor.response_dirty {
                        editor.update_response(cx);
                    }
                }
            });
            return editor;
        }
        let owner = cx.entity().downgrade();
        let editor = cx.new(|cx| EqualizerEditor::new(owner, target, panel, self, config, cx));
        self.equalizer_editors
            .editors
            .insert(target, editor.clone());
        editor
    }

    pub(super) fn equalizer_view(
        &mut self,
        panel: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let state = Rc::clone(&self.state);
        let editor = self.equalizer_editor(
            panel,
            EqTarget::Monitor,
            &state.system.config.equalizer,
            window,
            cx,
        );
        column().child(editor)
    }

    pub(super) fn node_equalizer_view(
        &mut self,
        panel: u64,
        node_id: u64,
        config: &EqualizerConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let target = EqTarget::Node(node_id);
        let editor = self.equalizer_editor(panel, target, config, window, cx);
        let theme = rivu_ui::theme::palette(cx);
        column()
            .gap_3()
            .child(caption(theme, self.tr("processing-editor-node")))
            .when(
                self.equalizer_blocked(target)
                    && !self
                        .collecting_equalizer_target()
                        .is_some_and(|(pending_target, _)| pending_target == target),
                |view| view.child(caption(theme, self.tr("processing-editor-drafts-block"))),
            )
            .child(editor)
    }

    pub(super) fn notify_preset_panel(&self, panel: u64, cx: &mut Context<Self>) {
        if self.equalizer_editors.active == Some((panel, EqTarget::Monitor))
            && let Some(editor) = self.equalizer_editors.editors.get(&EqTarget::Monitor)
        {
            editor.update(cx, |_, cx| cx.notify());
        }
    }

    pub(super) fn notify_preset_labels(&self, cx: &mut Context<Self>) {
        if let Some((panel, EqTarget::Monitor)) = self.equalizer_editors.active {
            self.notify_preset_panel(panel, cx);
        }
    }

    pub(super) fn reconcile_equalizers(&mut self, cx: &mut Context<Self>) {
        let (graph_pending, graph_drafts) = self.graph_editor.equalizer_dependencies();
        let inputs = EqualizerReconcileInputs {
            config: Arc::clone(&self.state.system.config),
            format: self.state.equalizer_format(),
            pending: self.pending,
            command_active: self.command_active,
            graph_pending,
            graph_drafts,
            collecting: self.graph_collecting_equalizer_input(),
            geometry_epoch: self.geometry_epoch,
            reset_band_focus: self.equalizer_editors.reset_band_focus,
        };
        let unchanged = self
            .equalizer_editors
            .reconciled
            .as_ref()
            .is_some_and(|previous| inputs.unchanged_from(previous));
        let format = inputs.format;
        self.equalizer_editors.reconciled = Some(inputs);
        if unchanged {
            return;
        }
        let state = Rc::clone(&self.state);
        let blocked = self.equalizer_blocked(EqTarget::Node(0));
        let collecting = self.collecting_equalizer_target();
        let removals = &self.equalizer_editors.removing;
        let reset_band_focus = self.equalizer_editors.reset_band_focus;
        let command_active = self.command_active;
        self.equalizer_editors.editors.retain(|target, editor| {
            let Some(config) = target_config(&state, *target) else {
                editor.update(cx, |editor, cx| editor.deactivate(cx));
                return false;
            };
            editor.update(cx, |editor, cx| {
                if reset_band_focus == Some(*target)
                    && (!command_active || editor.config.bands != config.bands)
                {
                    editor.retire_band_focus();
                    cx.notify();
                }
                if editor.config.bands.len() != config.bands.len()
                    && let Some((previous, index)) = removals.get(target)
                {
                    editor.removing_band = Some((previous.clone(), *index));
                }
                editor.reconcile(
                    Rc::clone(&state),
                    config,
                    EqAvailability {
                        blocked: matches!(target, EqTarget::Node(_)) && blocked,
                        pending: self.pending,
                        format,
                        collecting_revision: collecting
                            .filter(|(pending_target, _)| pending_target == target)
                            .map(|(_, revision)| revision),
                    },
                    self.geometry_epoch,
                    cx,
                );
            });
            true
        });
        if self
            .equalizer_editors
            .active
            .is_some_and(|(_, target)| target_config(&state, target).is_none())
        {
            self.equalizer_editors.active = None;
        }
        self.equalizer_editors
            .removing
            .retain(|target, (previous, _)| {
                target_config(&state, *target).is_some_and(|config| config.bands == previous.bands)
            });
        if !command_active {
            self.equalizer_editors.reset_band_focus = None;
        }
    }

    pub(super) fn cancel_equalizer_pointer(&mut self, cx: &mut Context<Self>) -> bool {
        let mut cancelled = false;
        for editor in self.equalizer_editors.editors.values() {
            editor.update(cx, |editor, cx| {
                cancelled |= editor.drag.is_some() || editor.field_drag.is_some();
                editor.cancel_pointer(cx);
            });
        }
        cancelled
    }

    pub(super) fn invalidate_equalizer_geometry(&mut self, cx: &mut Context<Self>) {
        for editor in self.equalizer_editors.editors.values() {
            editor.update(cx, |editor, cx| {
                editor.geometry_epoch = self.geometry_epoch;
                editor.bounds.set(None);
                editor.cancel_pointer(cx);
            });
        }
    }

    pub(super) fn equalizer_pointer_active(&self) -> bool {
        self.equalizer_editors.pointer_count.get() > 0
    }

    pub(super) fn equalizer_input_focused(&self, window: &Window, cx: &App) -> bool {
        self.equalizer_editors.active.is_some_and(|(_, target)| {
            self.equalizer_editors
                .editors
                .get(&target)
                .is_some_and(|editor| {
                    let editor = editor.read(cx);
                    editor.active
                        && editor
                            .fields
                            .values()
                            .any(|field| field.input.read(cx).is_focused(window))
                })
        })
    }

    pub(super) fn retain_equalizer_panels(
        &mut self,
        layout: &super::super::workspace::WorkspacePanels,
        visible: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some((panel, target)) = self.equalizer_editors.active
            && (!visible || !layout.is_panel_active(panel))
        {
            self.equalizer_editors.active = None;
            if let Some(editor) = self.equalizer_editors.editors.get(&target) {
                editor.update(cx, |editor, cx| editor.deactivate(cx));
            }
        }
    }
}

fn apply_equalizer_draft_edits(
    config: &mut EqualizerConfig,
    edits: impl IntoIterator<Item = EqualizerEdit>,
    sample_rate: Option<u32>,
) -> Result<(), String> {
    let mut resize = None;
    for edit in edits {
        if let EqualizerEdit::ResizeBands { count } = edit {
            resize = Some(count);
            continue;
        }
        let _ = edit
            .apply_config(config, sample_rate)
            .map_err(|error| error.to_string())?;
    }
    if let Some(count) = resize {
        EqualizerEdit::ResizeBands { count }
            .apply_config(config, sample_rate)
            .map_err(|error| error.to_string())?;
    }
    config.validate().map_err(|error| error.to_string())
}

impl AudioProcessing {
    pub(super) fn node_equalizer_dirty_count(&self, cx: &App) -> usize {
        self.equalizer_editors
            .editors
            .iter()
            .filter(|(target, _)| matches!(target, EqTarget::Node(_)))
            .map(|(_, editor)| {
                editor
                    .read(cx)
                    .fields
                    .values()
                    .filter(|field| field.dirty)
                    .count()
            })
            .sum()
    }

    pub(super) fn node_equalizer_dirty_count_for(&self, id: u64, cx: &App) -> usize {
        self.equalizer_editors
            .editors
            .get(&EqTarget::Node(id))
            .map_or(0, |editor| {
                editor
                    .read(cx)
                    .fields
                    .values()
                    .filter(|field| field.dirty)
                    .count()
            })
    }

    pub(super) fn prepare_node_equalizer_drafts(
        &self,
        id: u64,
        base: &EqualizerConfig,
        cx: &App,
    ) -> Result<Option<NodeEqualizerSubmission>, String> {
        let revision = self.state.system.config.processing_graph.revision;
        let Some(entity) = self.equalizer_editors.editors.get(&EqTarget::Node(id)) else {
            return Ok(None);
        };
        let editor = entity.read(cx);
        let mut edits = Vec::new();
        let mut fields = Vec::new();
        for (key, field) in &editor.fields {
            if !field.dirty {
                continue;
            }
            if field.draft_revision != Some(revision)
                || editor.revision != revision
                || &editor.config != base
            {
                return Err(self.context.i18n.text("processing-editor-stale").to_owned());
            }
            let text = field.input.read(cx).text().trim().to_owned();
            edits.push(editor.field_edit(key, &text)?);
            fields.push(SubmittedField {
                editor: entity.downgrade(),
                key: *key,
                identity: field.identity,
                generation: field.generation,
                text,
            });
        }
        if fields.is_empty() {
            return Ok(None);
        }
        let mut config = base.clone();
        let sample_rate = self
            .state
            .equalizer_format()
            .map(|format| format.sample_rate);
        apply_equalizer_draft_edits(&mut config, edits, sample_rate)?;
        Ok(Some(NodeEqualizerSubmission {
            config,
            field_submit: false,
            revision,
            node: id,
            fields,
        }))
    }

    pub(super) fn finish_node_equalizer_submission(
        &mut self,
        submitted: NodeEqualizerSubmission,
        success: bool,
        cx: &mut Context<Self>,
    ) {
        let revision = self.state.system.config.processing_graph.revision;
        if !success || submitted.revision.checked_add(1) != Some(revision) {
            if let Some(editor) = self
                .equalizer_editors
                .editors
                .get(&EqTarget::Node(submitted.node))
            {
                editor.update(cx, |editor, cx| editor.cancel_pointer(cx));
            }
            return;
        }
        for field in submitted.fields {
            self.finish_equalizer_field(field, true, cx);
        }
        cx.notify();
    }

    pub(super) fn discard_node_equalizer_drafts(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(editor) = self.equalizer_editors.editors.get(&EqTarget::Node(id)) {
            editor.update(cx, |editor, cx| {
                editor.cancel_pointer(cx);
                for field in editor.fields.values_mut().filter(|field| field.dirty) {
                    field.dirty = false;
                    field.draft_revision = None;
                    field.generation = field.generation.wrapping_add(1);
                    let text = field.committed.clone();
                    field.input.update(cx, |input, cx| input.set_text(text, cx));
                }
                editor.error = None;
                editor.prune_inputs();
                cx.notify();
            });
        }
        cx.notify();
    }
}

impl AudioProcessing {
    pub(super) fn finish_equalizer_field(
        &mut self,
        submitted: SubmittedField,
        success: bool,
        cx: &mut Context<Self>,
    ) {
        if !success {
            return;
        }
        let state = Rc::clone(&self.state);
        let pending = self.pending;
        let epoch = self.geometry_epoch;
        let format = state.equalizer_format();
        let collecting = self.collecting_equalizer_target();
        let _ = submitted.editor.update(cx, |editor, cx| {
            let Some(config) = target_config(&state, editor.target) else {
                return;
            };
            editor.reconcile(
                Rc::clone(&state),
                config,
                EqAvailability {
                    blocked: editor.blocked,
                    pending,
                    format,
                    collecting_revision: collecting
                        .filter(|(pending_target, _)| *pending_target == editor.target)
                        .map(|(_, revision)| revision),
                },
                epoch,
                cx,
            );
            let still_authoritative = editor
                .field_edit(&submitted.key, &submitted.text)
                .ok()
                .is_some_and(|edit| equalizer_field_matches_config(&edit, config));
            if let Some(field) = editor.fields.get_mut(&submitted.key)
                && field.identity == submitted.identity
                && field.generation == submitted.generation
                && field.input.read(cx).text().trim() == submitted.text
            {
                field.dirty = false;
                field.draft_revision = None;
                if !still_authoritative {
                    let text = field.committed.clone();
                    field.input.update(cx, |input, cx| input.set_text(text, cx));
                }
                cx.notify();
            }
            editor.prune_inputs();
        });
    }

    pub(super) fn deactivate_equalizer_panel(
        &mut self,
        panel: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((active_panel, target)) = self.equalizer_editors.active
            && active_panel == panel
            && let Some(editor) = self.equalizer_editors.editors.get(&target)
        {
            self.equalizer_editors.active = None;
            let focused = editor
                .read(cx)
                .fields
                .values()
                .any(|field| field.input.read(cx).is_focused(window));
            if focused {
                window.blur(cx);
            }
            editor.update(cx, |editor, cx| {
                editor.deactivate(cx);
            });
        }
    }
}

fn equalizer_field_matches_config(edit: &EqualizerEdit, config: &EqualizerConfig) -> bool {
    match edit {
        EqualizerEdit::PreampDb(value) => *value == config.preamp_db,
        EqualizerEdit::OutputGainDb(value) => *value == config.output_gain_db,
        EqualizerEdit::ResizeBands { count } => *count == config.bands.len(),
        EqualizerEdit::BandField { index, field } => {
            config.bands.get(*index).is_some_and(|band| match field {
                EqBandEdit::FrequencyHz(value) => *value == band.frequency_hz,
                EqBandEdit::GainDb(value) => *value == band.gain_db,
                EqBandEdit::Q(value) => *value == band.q,
                EqBandEdit::ShelfSlope(value) => *value == band.shelf_slope,
                EqBandEdit::Stages(value) => *value == band.stages,
                EqBandEdit::Channels(value) => value == &band.channels,
                _ => false,
            })
        }
        _ => false,
    }
}
fn equalizer_number_text(key: &EqField, value: f64) -> String {
    let precision = match key {
        EqField::Band(_, BandField::FrequencyHz) => 1,
        EqField::Band(_, BandField::Stages) => 0,
        EqField::Band(_, BandField::Q | BandField::ShelfSlope) => 3,
        _ => 2,
    };
    let mut text = format!("{value:.precision$}");
    if precision > 0 {
        text.truncate(text.trim_end_matches('0').trim_end_matches('.').len());
    }
    if text == "-0" {
        text.remove(0);
    }
    text
}

fn slider_fraction(value: f64, (minimum, maximum, logarithmic): (f64, f64, bool)) -> f32 {
    let value = value.clamp(minimum, maximum);
    if logarithmic {
        ((value / minimum).ln() / (maximum / minimum).ln()) as f32
    } else {
        ((value - minimum) / (maximum - minimum)) as f32
    }
}

fn slider_number(
    fraction: f32,
    (minimum, maximum, logarithmic): (f64, f64, bool),
    integer: bool,
) -> f64 {
    let fraction = f64::from(fraction.clamp(0., 1.));
    let value = if logarithmic {
        minimum * (maximum / minimum).powf(fraction)
    } else {
        minimum + (maximum - minimum) * fraction
    };
    if integer {
        value.round()
    } else {
        value.clamp(minimum, maximum)
    }
}

fn graph_minimum_frequency(maximum: f64) -> f64 {
    if maximum > 20. { 20. } else { 1. }
}

fn graph_frequency_boundary(frequency: f64, maximum: f64) -> Option<&'static str> {
    if frequency < graph_minimum_frequency(maximum) {
        Some("processing-frequency-below-graph")
    } else if frequency > maximum {
        Some("processing-frequency-above-graph")
    } else {
        None
    }
}

fn reset_equalizer_config(config: &EqualizerConfig) -> EqualizerConfig {
    EqualizerConfig {
        enabled: config.enabled,
        ..Default::default()
    }
}

impl AudioProcessing {
    pub(super) fn rebase_accepted_graph_equalizer_drafts(
        &self,
        before: &ProcessingGraph,
        target: Option<u64>,
        cx: &mut App,
    ) {
        let after = &self.state.system.config.processing_graph;
        for (&eq_target, editor) in &self.equalizer_editors.editors {
            let EqTarget::Node(id) = eq_target else {
                continue;
            };
            let eligible = target == Some(id)
                || matches!(
                    (
                        before.node(id).ok().map(|n| &n.kind),
                        after.node(id).ok().map(|n| &n.kind),
                    ),
                    (
                        Some(GraphNodeKind::Equalizer {
                            config: before_config,
                            ..
                        }),
                        Some(GraphNodeKind::Equalizer {
                            config: after_config,
                            ..
                        }),
                    ) if before_config == after_config
                );
            if eligible {
                editor.update(cx, |editor, _| {
                    for field in editor.fields.values_mut() {
                        if field.dirty && field.draft_revision == Some(before.revision) {
                            field.draft_revision = Some(after.revision);
                        }
                    }
                });
            }
        }
    }
}

fn replaces_band_identity(edit: &EqualizerEdit) -> bool {
    matches!(
        edit,
        EqualizerEdit::Band { .. }
            | EqualizerEdit::Replace { .. }
            | EqualizerEdit::LoadPreset { .. }
    )
}

impl AudioProcessing {
    pub(super) fn begin_equalizer_command(&mut self, command: &Command) {
        self.equalizer_editors.loading_preset = match command {
            Command::EqualizerEdit {
                edit: EqualizerEdit::LoadPreset { name },
                ..
            } => self
                .context
                .snapshot()
                .system
                .config
                .equalizer_presets
                .iter()
                .find(|preset| preset.name == *name)
                .map(|preset| preset.config.clone()),
            _ => None,
        };
        self.equalizer_editors.reset_band_focus = match command {
            Command::EqualizerEdit { edit, .. } if replaces_band_identity(edit) => {
                Some(EqTarget::Monitor)
            }
            Command::ProcessingGraphEdit {
                expected_revision,
                edit,
            } if matches!(
                edit.as_ref(),
                GraphEdit::Replace { id, .. }
                    if self.equalizer_editors.pending_node_focus_reset == Some((*id, *expected_revision))
            ) =>
            {
                self.equalizer_editors
                    .pending_node_focus_reset
                    .take()
                    .map(|(id, _)| EqTarget::Node(id))
            }
            _ => None,
        };
        if let Command::EqualizerEdit {
            edit: EqualizerEdit::RemoveBand { index },
            ..
        } = command
        {
            self.equalizer_editors.removing.insert(
                EqTarget::Monitor,
                (self.state.system.config.equalizer.clone(), *index),
            );
        }
    }

    pub(super) fn finish_equalizer_command(&mut self, success: bool) {
        if let Some(preset) = self.equalizer_editors.loading_preset.take()
            && success
        {
            self.equalizer_editors.loaded_preset = Some(preset);
        }
        if !success {
            self.equalizer_editors.removing.clear();
            self.equalizer_editors.reset_band_focus = None;
        }
    }
}
#[cfg(test)]
mod tests;
