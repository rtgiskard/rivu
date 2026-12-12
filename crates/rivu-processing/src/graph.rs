//! Block-streamed DAG evaluation. File-only native stages need no retained output PCM.
use super::render::{ProgressReporter, check_cancel, validate_output};
use super::*;
use anyhow::bail;
use rivu_dsp::denoise::{DenoiseMode, NoiseProfile, ProfileCollector};
use rivu_dsp::mix::{DelayLine, MixInput, mix_inputs};
use rivu_format::config::processing_graph::ValidatedGraph;
use std::collections::{BTreeMap, BTreeSet};

const BLOCK: usize = 256;

pub(super) struct ExecutionGraph<'a> {
    graph: &'a ProcessingGraph,
    target: GraphPort,
    order: Vec<u64>,
}

impl<'a> ExecutionGraph<'a> {
    pub(super) fn new(validated: &ValidatedGraph<'a>, target: GraphPort) -> Result<Self> {
        Ok(Self::from_order(
            validated.graph(),
            target,
            validated.ancestors(target)?,
        ))
    }

    /// `order` is the validated ancestor closure of `target` in this graph snapshot.
    pub(super) fn from_order(
        graph: &'a ProcessingGraph,
        target: GraphPort,
        order: Vec<u64>,
    ) -> Self {
        Self {
            graph,
            target,
            order,
        }
    }

    pub(super) fn native_only(&self) -> bool {
        self.order.iter().all(|&id| {
            self.graph.node(id).is_ok_and(|node| {
                !matches!(
                    node.kind,
                    GraphNodeKind::Speech { .. } | GraphNodeKind::Separate { .. }
                )
            })
        })
    }

    /// First model and required ports beyond it, if original PCM is consumed in one pass.
    fn first_model_streaming_cut(&self) -> Result<Option<(u64, BTreeSet<GraphPort>)>> {
        for &id in &self.order {
            match &self.graph.node(id)?.kind {
                // A separate profile pass reuses the retained source instead of re-decoding it.
                GraphNodeKind::Denoise { config, .. } if config.mode == DenoiseMode::Profile => {
                    return Ok(None);
                }
                GraphNodeKind::Speech { .. } | GraphNodeKind::Separate { .. } => {
                    // The first model must be the last consumer of original PCM. A walk
                    // cut at that model still finds any branch that needs the source later.
                    let mut needed = BTreeSet::new();
                    let source_reachable = visit_pcm_ports(
                        self.graph,
                        self.target,
                        &BTreeMap::new(),
                        &mut needed,
                        Some(id),
                    )?;
                    return Ok((!source_reachable).then_some((id, needed)));
                }
                _ => {}
            }
        }
        Ok(None)
    }
}

pub(super) fn prepare(
    validated: &ValidatedGraph<'_>,
    target: GraphPort,
    order: &[u64],
    mode: GraphExecutionMode,
    sample_rate: u32,
    channels: usize,
    cancel: &AtomicBool,
) -> Result<(
    GraphExecutionMode,
    Option<GraphPort>,
    Option<audio::GraphRunner>,
)> {
    check_cancel(cancel)?;
    let graph = validated.graph();
    if mode == GraphExecutionMode::Offline {
        return Ok((mode, None, None));
    }
    if matches!(
        mode,
        GraphExecutionMode::Auto | GraphExecutionMode::Realtime
    ) {
        match audio::GraphRunner::plan_validated(validated, target, None, sample_rate, channels)
            .and_then(audio::GraphPlan::prepare)
        {
            Ok(runner) => {
                check_cancel(cancel)?;
                return Ok((GraphExecutionMode::Realtime, None, Some(runner)));
            }
            Err(error) if mode == GraphExecutionMode::Realtime => return Err(error),
            Err(_) => {}
        }
    }
    for (index, &id) in order.iter().enumerate() {
        check_cancel(cancel)?;
        let kind = &graph.node(id)?.kind;
        if mode == GraphExecutionMode::Auto {
            if matches!(kind, GraphNodeKind::Source) {
                continue;
            }
            let useful_suffix = order[index + 1..].iter().any(|&id| {
                graph
                    .node(id)
                    .is_ok_and(|n| !matches!(n.kind, GraphNodeKind::Source | GraphNodeKind::Output))
            });
            if !useful_suffix {
                continue;
            }
        }
        for port in 0..kind.outputs() {
            let boundary = GraphPort {
                node: id,
                port: port as u16,
            };
            if let Ok(plan) = audio::GraphRunner::plan_validated(
                validated,
                target,
                Some(boundary),
                sample_rate,
                channels,
            ) {
                check_cancel(cancel)?;
                if let Ok(runner) = plan.prepare() {
                    check_cancel(cancel)?;
                    return Ok((GraphExecutionMode::Hybrid, Some(boundary), Some(runner)));
                }
            }
        }
    }
    ensure!(
        mode == GraphExecutionMode::Auto,
        "No supported exact-quality hybrid suffix exists"
    );
    Ok((GraphExecutionMode::Offline, None, None))
}

#[derive(Clone)]
struct GraphPcm {
    pcm: audio::PcmAudio,
    start_frame: i64,
}

// Attach node identity only to graph work, not decoder or PCM storage failures.
#[derive(Debug)]
struct EvaluatingNode(u64);

impl std::fmt::Display for EvaluatingNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Evaluating graph node {}", self.0)
    }
}

struct Node {
    id: u64,
    inputs: Vec<MixInput>,
    source: Option<audio::PcmAudio>,
    // None is an immutable source boundary or the streaming decoder input.
    processor: Option<audio::NativeProcessor>,
    output: Vec<f32>,
    output_node: usize,
    needs_sum: bool,
    latency: u64,
    frames: u64,
    input_frames: u64,
}

/// One block per physical native output, plus bounded causal delay queues.
/// Logical pass nodes retain timeline/identity while sharing upstream blocks.
/// Model outputs act as immutable sources, never a second implicit file protocol.
struct Engine {
    nodes: Vec<Node>,
    indices: BTreeMap<GraphPort, usize>,
    channels: usize,
    layout: Arc<[audio::Channel]>,
    rate: u32,
    source: Option<audio::PcmAudio>,
    streaming: bool,
    sum: Vec<f64>,
}
impl Engine {
    fn new(source: &audio::PcmAudio) -> Self {
        Self {
            nodes: Vec::new(),
            indices: BTreeMap::new(),
            channels: usize::from(source.channels()),
            layout: Arc::clone(source.layout()),
            rate: source.sample_rate(),
            source: Some(source.clone()),
            streaming: false,
            sum: Vec::new(),
        }
    }
    fn for_decoder(rate: u32, layout: Arc<[audio::Channel]>) -> Self {
        Self {
            nodes: Vec::new(),
            indices: BTreeMap::new(),
            channels: layout.len(),
            layout,
            rate,
            source: None,
            streaming: true,
            sum: Vec::new(),
        }
    }
    fn for_retained(
        source: Option<&audio::PcmAudio>,
        rate: u32,
        layout: Arc<[audio::Channel]>,
    ) -> Self {
        if let Some(source) = source {
            return Self::new(source);
        }
        let mut engine = Self::for_decoder(rate, layout);
        engine.streaming = false;
        engine
    }
    fn compile(
        &mut self,
        graph: &ProcessingGraph,
        port: GraphPort,
        boundaries: &BTreeMap<GraphPort, GraphPcm>,
        profiles: &BTreeMap<u64, NoiseProfile>,
        cancel: &AtomicBool,
    ) -> Result<usize> {
        if let Some(&index) = self.indices.get(&port) {
            return Ok(index);
        }
        check_cancel(cancel)?;
        self.compile_node(graph, port, boundaries, profiles, cancel)
            .map_err(|error| {
                if error.is::<EvaluatingNode>() {
                    error
                } else {
                    error.context(EvaluatingNode(port.node))
                }
            })
    }

    fn compile_node(
        &mut self,
        graph: &ProcessingGraph,
        port: GraphPort,
        boundaries: &BTreeMap<GraphPort, GraphPcm>,
        profiles: &BTreeMap<u64, NoiseProfile>,
        cancel: &AtomicBool,
    ) -> Result<usize> {
        let kind = &graph.node(port.node)?.kind;
        let mut inputs = Vec::new();
        let mut latency = 0;
        let mut frames = self.source.as_ref().map_or(0, audio::PcmAudio::frames);
        let source;
        let processor;
        let mut timing = (0, 0);
        if let Some(boundary) = boundaries.get(&port) {
            ensure!(boundary.start_frame <= 0, "Invalid causal graph boundary");
            latency = boundary.start_frame.unsigned_abs();
            frames = boundary.pcm.frames();
            source = Some(boundary.pcm.clone());
            processor = None;
        } else if matches!(kind, GraphNodeKind::Source) {
            source = self.source.clone();
            if source.is_none() {
                ensure!(
                    self.streaming,
                    "Original graph source was released while reachable"
                );
            }
            processor = None;
        } else {
            for (input_port, gain) in kind.input_gains().enumerate() {
                let edge = graph
                    .edges
                    .iter()
                    .find(|edge| {
                        edge.to
                            == GraphPort {
                                node: port.node,
                                port: input_port as u16,
                            }
                    })
                    .context("Disconnected graph input")?;
                let node = self.compile(graph, edge.from, boundaries, profiles, cancel)?;
                latency = latency.max(self.nodes[node].latency);
                inputs.push(MixInput {
                    node,
                    gain,
                    delay: DelayLine::new(0),
                });
            }
            frames = 0;
            for edge in &mut inputs {
                let delay = latency - self.nodes[edge.node].latency;
                frames = frames.max(
                    self.nodes[edge.node]
                        .frames
                        .checked_add(delay)
                        .context("Graph timeline overflow")?,
                );
                let samples = usize::try_from(delay)?
                    .checked_mul(self.channels)
                    .context("Graph delay overflow")?;
                // DSP state is bounded separately from chunked retained PCM.
                ensure!(
                    samples <= 16 * 1024 * 1024,
                    "Graph delay exceeds 64 MiB state bound"
                );
                edge.delay = DelayLine::new(samples);
            }
            if matches!(
                kind,
                GraphNodeKind::Speech { .. } | GraphNodeKind::Separate { .. }
            ) {
                bail!("Missing prepared neural boundary");
            }
            let plan = audio::NativeNodePlan::new(kind, self.rate, self.channels)?;
            timing = plan.timing_frames();
            source = None;
            processor = Some(plan.prepare(profiles.get(&port.node), BLOCK)?);
        }
        let input_frames = frames;
        let (delay, tail) = (timing.0 as u64, timing.1 as u64);
        latency = latency
            .checked_add(delay)
            .context("Graph latency overflow")?;
        frames = frames.checked_add(tail).context("Graph length overflow")?;
        let index = self.nodes.len();
        let needs_sum = processor.is_some()
            && !(inputs.len() == 1 && inputs[0].gain == 1.0 && inputs[0].delay.is_empty());
        if needs_sum && self.sum.is_empty() {
            self.sum.resize(BLOCK * self.channels, 0.0);
        }
        let output_node = if processor
            .as_ref()
            .is_some_and(audio::NativeProcessor::is_pass)
            && !needs_sum
        {
            self.nodes[inputs[0].node].output_node
        } else {
            index
        };
        let owns_output = output_node == index && (source.is_some() || processor.is_some());
        self.nodes.push(Node {
            id: port.node,
            inputs,
            source,
            processor,
            output: if owns_output {
                vec![0.0; BLOCK * self.channels]
            } else {
                Vec::new()
            },
            output_node,
            needs_sum,
            latency,
            frames,
            input_frames,
        });
        self.indices.insert(port, index);
        Ok(index)
    }
    fn round(
        &mut self,
        position: u64,
        count: usize,
        decoder: Option<&[f32]>,
        source_eof: Option<u64>,
        cancel: &AtomicBool,
    ) -> Result<()> {
        check_cancel(cancel)?;
        let streaming = self.streaming;
        for index in 0..self.nodes.len() {
            let (previous, rest) = self.nodes.split_at_mut(index);
            let node = &mut rest[0];
            if node.output_node != index || (node.source.is_none() && node.processor.is_none()) {
                continue;
            }
            let end = if streaming {
                source_eof.and_then(|source| source.checked_add(node.frames))
            } else {
                Some(node.frames)
            };
            let input_end = if streaming {
                source_eof.and_then(|source| source.checked_add(node.input_frames))
            } else {
                Some(node.input_frames)
            };
            let frames = end.map_or(count, |end| {
                end.saturating_sub(position).min(count as u64) as usize
            });
            // Downstream nodes may outlive this node, but only read this round's
            // count. Every processor below writes its complete active prefix.
            node.output[frames * self.channels..count * self.channels].fill(0.0);
            let output = &mut node.output[..frames * self.channels];
            match (&node.source, &mut node.processor) {
                (Some(pcm), _) => {
                    let read = pcm.read_frames(position, output);
                    output[read * self.channels..].fill(0.0);
                }
                (None, None) => unreachable!("decoder source uses a borrowed block"),
                (None, Some(processor)) => {
                    let samples = |index: usize| {
                        let node = &previous[previous[index].output_node];
                        if node.source.is_none() && node.processor.is_none() {
                            decoder.expect("decoder source block")
                        } else {
                            node.output.as_slice()
                        }
                    };
                    if !mix_inputs(
                        &mut node.inputs,
                        node.needs_sum,
                        &mut self.sum,
                        output,
                        samples,
                    ) {
                        return Err(anyhow::anyhow!("Nonfinite graph output")
                            .context(EvaluatingNode(node.id)));
                    }
                    let input_frames = input_end.map_or(frames, |end| {
                        end.saturating_sub(position).min(frames as u64) as usize
                    });
                    processor
                        .process(
                            output,
                            input_frames * self.channels,
                            input_end.is_some_and(|end| position + count as u64 >= end),
                            &mut || cancel.load(Ordering::Acquire),
                        )
                        .with_context(|| EvaluatingNode(node.id))?;
                }
            }
        }
        Ok(())
    }
    /// Exclusive end on the causal output timeline, including upstream latency.
    /// Input lengths remain real: only actual EOF can trigger a processor flush.
    fn stream(
        &mut self,
        target: usize,
        prefix_end: Option<u64>,
        cancel: &AtomicBool,
        mut consume: impl FnMut(u64, &[f32]) -> Result<()>,
    ) -> Result<()> {
        let total = prefix_end.map_or(self.nodes[target].frames, |end| {
            end.min(self.nodes[target].frames)
        });
        let mut position = 0;
        while position < total {
            let count = (total - position).min(BLOCK as u64) as usize;
            self.round(position, count, None, None, cancel)?;
            consume(
                position,
                &self.nodes[self.nodes[target].output_node].output[..count * self.channels],
            )?;
            position += count as u64;
        }
        Ok(())
    }
    /// Returns the source frames traversed, or the exact length after real EOF.
    /// A bounded prefix therefore still proves any earlier source selection fits.
    /// Consumers receive exact source length on every tail block, never an estimate.
    fn decode(
        &mut self,
        target: usize,
        mut renderer: audio::SourceRenderer,
        prefix_end: Option<u64>,
        cancel: &AtomicBool,
        mut consume: impl FnMut(u64, &[f32], Option<u64>) -> Result<()>,
    ) -> Result<u64> {
        ensure!(
            self.streaming,
            "Decoder engine cannot contain a retained source"
        );
        ensure!(
            renderer.format().sample_rate == self.rate && renderer.format().layout == self.layout,
            "Source format changed during graph decoding"
        );
        let mut position = 0_u64;
        let output_node = self.nodes[target].output_node;
        loop {
            if prefix_end.is_some_and(|end| position >= end) {
                // A requested prefix is not EOF. Keep the real input used by
                // causal FIR/STFT lookahead, but do not synthesize a DSP flush.
                renderer.finish(cancel)?;
                return Ok(position);
            }
            let Some(decoded) = renderer.next_block(cancel)? else {
                break;
            };
            ensure!(
                decoded.len().is_multiple_of(self.channels),
                "Incomplete graph source frame"
            );
            for block in decoded.chunks(BLOCK * self.channels) {
                if prefix_end.is_some_and(|end| position >= end) {
                    renderer.finish(cancel)?;
                    return Ok(position);
                }
                let count = block.len() / self.channels;
                let count =
                    prefix_end.map_or(count, |end| (end - position).min(count as u64) as usize);
                let source = &block[..count * self.channels];
                self.round(position, count, Some(source), None, cancel)?;
                let node = &self.nodes[output_node];
                let output = if node.processor.is_none() && node.source.is_none() {
                    source
                } else {
                    &node.output[..source.len()]
                };
                consume(position, output, None)?;
                position = position
                    .checked_add(count as u64)
                    .context("Decoded source length overflow")?;
            }
        }
        let frames = position;
        self.round(position, 0, Some(&[]), Some(frames), cancel)?;
        let total = frames
            .checked_add(self.nodes[target].frames)
            .context("Graph tail length overflow")?;
        let total = prefix_end.map_or(total, |end| end.min(total));
        let silence = vec![0.0; ((total - position).min(BLOCK as u64) as usize) * self.channels];
        while position < total {
            let count = (total - position).min(BLOCK as u64) as usize;
            self.round(position, count, Some(&silence), Some(frames), cancel)?;
            consume(
                position,
                &self.nodes[output_node].output[..count * self.channels],
                Some(frames),
            )?;
            position += count as u64;
        }
        renderer.finish(cancel)?;
        Ok(frames)
    }
    fn alias(&self, target: usize) -> Option<&audio::PcmAudio> {
        self.nodes[self.nodes[target].output_node].source.as_ref()
    }
    fn decode_pcm(
        mut self,
        target: usize,
        renderer: audio::SourceRenderer,
        budget: Arc<audio::PcmBudget>,
        cancel: &AtomicBool,
        on_processing: impl FnOnce(),
    ) -> Result<(GraphPcm, u64)> {
        let node = &self.nodes[target];
        let start_frame = -i64::try_from(node.latency)?;
        let physical = &self.nodes[node.output_node];
        if self.streaming && physical.processor.is_none() && physical.source.is_none() {
            // The compiled prefix aliases the decoder. Preserve its original PCM
            // fast path (including renderers backed by already-retained PCM).
            let pcm = renderer.render_pcm(budget, cancel)?;
            let frames = pcm.frames();
            return Ok((GraphPcm { pcm, start_frame }, frames));
        }
        renderer.finish(cancel)?;
        on_processing();
        let expected_frames = renderer
            .format()
            .estimated_frames()
            .map(|frames| frames.saturating_add(node.frames));
        let mut builder = audio::PcmBuilder::with_expected_frames(
            self.rate,
            Arc::clone(&self.layout),
            budget,
            expected_frames,
        )?;
        let frames = self.decode(target, renderer, None, cancel, |_, block, _| {
            builder.push(block)
        })?;
        Ok((
            GraphPcm {
                pcm: builder.finish()?,
                start_frame,
            },
            frames,
        ))
    }
    fn render(
        mut self,
        target: usize,
        budget: Arc<audio::PcmBudget>,
        cancel: &AtomicBool,
    ) -> Result<GraphPcm> {
        let start_frame = -i64::try_from(self.nodes[target].latency)?;
        if let Some(pcm) = self.alias(target).cloned() {
            return Ok(GraphPcm { pcm, start_frame });
        }
        let mut builder = audio::PcmBuilder::with_expected_frames(
            self.rate,
            Arc::clone(&self.layout),
            budget,
            Some(self.nodes[target].frames),
        )?;
        self.stream(target, None, cancel, |_, block| builder.push(block))?;
        Ok(GraphPcm {
            pcm: builder.finish()?,
            start_frame,
        })
    }
}

fn input_port(graph: &ProcessingGraph, node: u64) -> Result<GraphPort> {
    graph
        .edges
        .iter()
        .find(|edge| edge.to == GraphPort { node, port: 0 })
        .map(|edge| edge.from)
        .context("Disconnected graph input")
}

/// Visit the required ports without crossing a PCM boundary; report whether they need the source.
fn visit_pcm_ports(
    graph: &ProcessingGraph,
    port: GraphPort,
    boundaries: &BTreeMap<GraphPort, GraphPcm>,
    visited: &mut BTreeSet<GraphPort>,
    stop_at: Option<u64>,
) -> Result<bool> {
    if !visited.insert(port) || stop_at == Some(port.node) || boundaries.contains_key(&port) {
        return Ok(false);
    }
    let node = graph.node(port.node)?;
    let mut source_reachable = matches!(node.kind, GraphNodeKind::Source);
    for input in 0..node.kind.inputs() {
        let from = graph
            .edges
            .iter()
            .find(|edge| {
                edge.to
                    == GraphPort {
                        node: port.node,
                        port: input as u16,
                    }
            })
            .context("Disconnected graph input")?
            .from;
        source_reachable |= visit_pcm_ports(graph, from, boundaries, visited, stop_at)?;
    }
    Ok(source_reachable)
}

fn release_unreachable_pcm(
    graph: &ProcessingGraph,
    target: GraphPort,
    boundaries: &mut BTreeMap<GraphPort, GraphPcm>,
    stop_at: Option<u64>,
    input: &mut Option<audio::PcmAudio>,
) -> Result<BTreeSet<GraphPort>> {
    let mut visited = BTreeSet::new();
    let source_reachable = visit_pcm_ports(graph, target, boundaries, &mut visited, stop_at)?;
    // The stopped model's ports are needed as outputs, not as existing PCM.
    boundaries.retain(|port, _| stop_at != Some(port.node) && visited.contains(port));
    if !source_reachable {
        *input = None;
    }
    Ok(visited)
}

fn model_output_retention(
    needed: &BTreeSet<GraphPort>,
    node: u64,
    operation: ProcessingOperation,
) -> Result<ModelOutputRetention> {
    let first = needed.contains(&GraphPort { node, port: 0 });
    if operation == ProcessingOperation::Speech {
        ensure!(first, "Speech output is not required by graph target");
        return Ok(ModelOutputRetention::Speech);
    }
    match (first, needed.contains(&GraphPort { node, port: 1 })) {
        (true, true) => Ok(ModelOutputRetention::BothStems),
        (true, false) => Ok(ModelOutputRetention::Vocals),
        (false, true) => Ok(ModelOutputRetention::Accompaniment),
        (false, false) => bail!("Separation output is not required by graph target"),
    }
}

pub(super) fn prepare_models(
    execution: &ExecutionGraph<'_>,
    status: &mut ProcessingTaskStatus,
    sample_rate: u32,
    layout: &[audio::Channel],
    cancel: &AtomicBool,
    tx: &Sender<Event>,
) -> Result<BTreeMap<u64, neural::PreparedModel>> {
    let graph = execution.graph;
    let mut models = BTreeMap::new();
    for &id in &execution.order {
        check_cancel(cancel)?;
        let mut provenance = ModelProvenance::default();
        let model = {
            let (operation, config) = match &graph.node(id)?.kind {
                GraphNodeKind::Speech { config } => (ProcessingOperation::Speech, config),
                GraphNodeKind::Separate { config } => (ProcessingOperation::Separate, config),
                _ => continue,
            };
            neural::prepare(
                operation,
                config,
                sample_rate,
                layout,
                &mut provenance,
                cancel,
            )
        };
        let entry = status
            .graph_nodes
            .iter_mut()
            .find(|entry| entry.node == id)
            .context("Missing graph node status")?;
        entry.model_id = provenance.id;
        entry.model_sha256 = provenance.sha256;
        // Preparation learns identity before decoding or inference. Preserve the
        // current phase while reliably handing that fact to the task owner.
        let _ = tx.send_blocking(Event::GraphNode {
            id: status.id,
            status: entry.clone(),
        });
        match model {
            Ok(model) => {
                models.insert(id, model);
            }
            Err(error) => {
                node_event(status, id, ProcessingPhase::Processing, None, tx);
                node_failure(status, id, &error, cancel, tx);
                return Err(error);
            }
        }
    }
    Ok(models)
}

// Keep the single owned decoder on the worker stack.
#[allow(clippy::large_enum_variant)]
pub(super) enum GraphInput {
    Retained(audio::PcmAudio),
    Decoder(audio::SourceRenderer),
}

impl From<audio::PcmAudio> for GraphInput {
    fn from(input: audio::PcmAudio) -> Self {
        Self::Retained(input)
    }
}

impl From<audio::SourceRenderer> for GraphInput {
    fn from(renderer: audio::SourceRenderer) -> Self {
        Self::Decoder(renderer)
    }
}

fn validate_profile_end(kind: &GraphNodeKind, rate: u32, frames: u64) -> Result<()> {
    if let GraphNodeKind::Denoise {
        profile: Some(selection),
        ..
    } = kind
    {
        ensure!(
            (selection.end_seconds * f64::from(rate)).floor() <= frames as f64,
            "Noise profile selection lies outside the source"
        );
    }
    Ok(())
}

pub(super) fn execute(
    execution: &ExecutionGraph<'_>,
    input: impl Into<GraphInput>,
    budget: Arc<audio::PcmBudget>,
    status: &mut ProcessingTaskStatus,
    cancellation: &Cancellation,
    progress: &mut ProgressReporter<'_>,
    mut models: BTreeMap<u64, neural::PreparedModel>,
) -> Result<GraphRender> {
    let cancel = cancellation.flag();
    let tx = progress.sender;
    let graph = execution.graph;
    let target = execution.target;
    let order = &execution.order;
    let (mut input, decoder) = match input.into() {
        GraphInput::Retained(pcm) => (Some(pcm), None),
        GraphInput::Decoder(renderer) => match execution.first_model_streaming_cut()? {
            Some((model, needed)) => (None, Some((renderer, model, needed))),
            None => (
                Some(renderer.render_pcm(Arc::clone(&budget), cancel)?),
                None,
            ),
        },
    };
    let (rate, layout, frames) = if let Some((renderer, _, _)) = &decoder {
        let format = renderer.format();
        (format.sample_rate, Arc::clone(&format.layout), None)
    } else {
        let pcm = input.as_ref().context("Missing original PCM")?;
        (
            pcm.sample_rate(),
            Arc::clone(pcm.layout()),
            Some(pcm.frames()),
        )
    };
    status.frames = frames;
    let channels = layout.len();
    let mut boundaries = BTreeMap::new();
    let mut profiles = BTreeMap::new();
    // Decode before model execution. Only failures from compiled graph work
    // carry node identity; source and PCM allocation failures stay task-level.
    let mut streamed_input = if let Some((renderer, model, needed)) = decoder {
        let outcome = (|| {
            let mut engine = Engine::for_decoder(rate, Arc::clone(&layout));
            let upstream = engine.compile(
                graph,
                input_port(graph, model)?,
                &boundaries,
                &profiles,
                cancel,
            )?;
            engine.decode_pcm(upstream, renderer, Arc::clone(&budget), cancel, || {
                progress.report(ProcessingPhase::Processing, 0, Some(order.len() as u64));
            })
        })();
        let (upstream, frames) = outcome.inspect_err(|error| {
            if let Some(&EvaluatingNode(node)) = error.downcast_ref::<EvaluatingNode>() {
                node_event(status, node, ProcessingPhase::Processing, None, tx);
                node_failure(status, node, error, cancel, tx);
            }
        })?;
        status.frames = Some(frames);
        Some((upstream, needed))
    } else {
        None
    };
    for (index, &id) in order.iter().enumerate() {
        check_cancel(cancel)?;
        progress.report(
            ProcessingPhase::Processing,
            index as u64,
            Some(order.len() as u64),
        );
        node_event(status, id, ProcessingPhase::Processing, None, tx);
        let outcome = (|| -> Result<()> {
            let kind = &graph.node(id)?.kind;
            if let Some(frames) = status.frames {
                validate_profile_end(kind, rate, frames)?;
            }
            match kind {
                GraphNodeKind::Denoise { config, profile }
                    if config.mode == DenoiseMode::Profile =>
                {
                    let (start, end) = parse_profile_range(*profile, rate)?;
                    let frames = status
                        .frames
                        .context("Missing decoded source frame count")?;
                    ensure!(
                        start < end && end <= frames,
                        "Noise profile selection lies outside the source"
                    );
                    let mut engine =
                        Engine::for_retained(input.as_ref(), rate, Arc::clone(&layout));
                    let upstream = engine.compile(
                        graph,
                        input_port(graph, id)?,
                        &boundaries,
                        &profiles,
                        cancel,
                    )?;
                    let mut window = ProfileWindow::new(
                        rate,
                        channels,
                        config.fft_size,
                        start,
                        end,
                        engine.nodes[upstream].latency,
                    )?;
                    engine.stream(
                        upstream,
                        Some(window.finish),
                        cancel,
                        |position, samples| window.push(position, samples, cancel),
                    )?;
                    profiles.insert(id, window.collect()?);
                }
                GraphNodeKind::Speech { config } | GraphNodeKind::Separate { config } => {
                    let operation = if matches!(kind, GraphNodeKind::Speech { .. }) {
                        ProcessingOperation::Speech
                    } else {
                        ProcessingOperation::Separate
                    };
                    let (upstream, needed) = if let Some(streamed) = streamed_input.take() {
                        streamed
                    } else {
                        let mut engine =
                            Engine::for_retained(input.as_ref(), rate, Arc::clone(&layout));
                        let upstream = engine.compile(
                            graph,
                            input_port(graph, id)?,
                            &boundaries,
                            &profiles,
                            cancel,
                        )?;
                        let upstream = engine.render(upstream, Arc::clone(&budget), cancel)?;
                        // Drop graph PCM that won't be needed after this model before
                        // inference allocates its output. Bypass aliases keep their storage.
                        let needed = release_unreachable_pcm(
                            graph,
                            target,
                            &mut boundaries,
                            Some(id),
                            &mut input,
                        )?;
                        (upstream, needed)
                    };
                    let retain = model_output_retention(&needed, id, operation)?;
                    let outcome = neural::run(
                        ModelRequest {
                            task_id: status.id,
                            operation,
                            retain,
                            input: &upstream.pcm,
                            config,
                            budget: Arc::clone(&budget),
                            cancel: cancellation,
                        },
                        models.remove(&id).context("Missing admitted model")?,
                        progress,
                    );
                    let entry = status
                        .graph_nodes
                        .iter_mut()
                        .find(|entry| entry.node == id)
                        .context("Missing graph node status")?;
                    entry.model_id = outcome.provenance.id;
                    entry.model_sha256 = outcome.provenance.sha256;
                    let result = outcome.result?;
                    let retained = retain.streams();
                    for (index, pcm) in [result.denoised, result.vocals, result.accompaniment]
                        .into_iter()
                        .enumerate()
                    {
                        if !retained[index] {
                            continue;
                        }
                        let pcm = pcm.context("Missing requested model output")?;
                        validate_output(&pcm, rate, &layout, upstream.pcm.frames(), cancel)?;
                        let port = if operation == ProcessingOperation::Speech {
                            0
                        } else {
                            index - 1
                        };
                        boundaries.insert(
                            GraphPort {
                                node: id,
                                port: port as u16,
                            },
                            GraphPcm {
                                pcm,
                                start_frame: upstream.start_frame,
                            },
                        );
                    }
                    node_event(status, id, ProcessingPhase::Complete, None, tx);
                }
                _ => {}
            }
            Ok(())
        })();
        if let Err(error) = outcome {
            node_failure(status, id, &error, cancel, tx);
            return Err(error);
        }
        if matches!(
            graph.node(id)?.kind,
            GraphNodeKind::Speech { .. } | GraphNodeKind::Separate { .. }
        ) {
            // Boundaries terminate every future PCM traversal, but profile
            // validation still uses the immutable original format and length.
            release_unreachable_pcm(graph, target, &mut boundaries, None, &mut input)?;
        }
    }
    let frames = status
        .frames
        .context("Missing decoded source frame count")?;
    enum FinalStage {
        Graph,
        Export,
        Rendered,
    }
    let mut stage = FinalStage::Graph;
    let outcome = (|| {
        let mut engine = Engine::for_retained(input.as_ref(), rate, Arc::clone(&layout));
        let index = engine.compile(graph, target, &boundaries, &profiles, cancel)?;
        // The final engine owns all PCM still needed to produce the target.
        drop(boundaries);
        drop(profiles);
        drop(input);
        if let Some(request) = offline_export(&status.settings)
            && engine.alias(index).is_none()
        {
            let mut timeline = ExportTimeline::new(engine.channels, engine.nodes[index].latency);
            let causal_frames = engine.nodes[index].frames;
            let channels = engine.channels;
            stage = FinalStage::Export;
            let pending = super::export::prepare_streaming_encoded_export(
                rate,
                &layout,
                request,
                cancel,
                |writer| {
                    stage = FinalStage::Graph;
                    progress.report(ProcessingPhase::Processing, 0, Some(frames));
                    engine.stream(index, None, cancel, |position, samples| {
                        timeline
                            .write(writer, position, samples, Some(frames), progress)
                            .inspect_err(|_| {
                                // The consumer sees a block only after its DSP round succeeds.
                                // Count causal frames, not encoded frames: tails still need DSP.
                                stage = if causal_frames - position
                                    == (samples.len() / channels) as u64
                                {
                                    FinalStage::Rendered
                                } else {
                                    FinalStage::Export
                                };
                            })
                    })?;
                    drop(engine); // Release model boundaries before encoder finalization.
                    timeline.finish(frames)?;
                    stage = FinalStage::Rendered;
                    Ok(())
                },
            )?;
            return Ok(GraphRender {
                pending_export: Some(pending),
                ..Default::default()
            });
        }
        let output = engine.render(index, budget, cancel)?;
        Ok(GraphRender {
            outputs: publish(output, frames, target, order, status, tx)?,
            ..Default::default()
        })
    })();
    match stage {
        FinalStage::Rendered => complete_streamed_export(order, status, tx),
        FinalStage::Graph if let Err(error) = &outcome => {
            node_failure(status, target.node, error, cancel, tx);
        }
        _ => {}
    }
    outcome
}

fn publish(
    output: GraphPcm,
    frames: u64,
    target: GraphPort,
    order: &[u64],
    status: &mut ProcessingTaskStatus,
    tx: &Sender<Event>,
) -> Result<BTreeMap<GraphPort, GraphAudioOutput>> {
    ensure!(
        output.start_frame <= 0
            && output.pcm.frames()
                >= output
                    .start_frame
                    .unsigned_abs()
                    .checked_add(frames)
                    .context("Graph output timeline overflow")?,
        "Graph output does not cover source timeline"
    );
    let pcm = output
        .pcm
        .slice_frames(output.start_frame.unsigned_abs(), frames)?;
    let context =
        (output.start_frame != 0 || output.pcm.frames() != frames).then_some(GraphAudioContext {
            pcm: output.pcm,
            start_frame: output.start_frame,
        });
    status.graph_outputs = vec![GraphNodeOutput {
        port: target,
        context: context.as_ref().map(|context| GraphOutputContext {
            start_frame: context.start_frame,
        }),
    }];
    if let (Some(plan), Some(context)) = (&mut status.graph_plan, &context) {
        plan.latency_frames = plan
            .latency_frames
            .checked_add(context.start_frame.unsigned_abs())
            .context("Hybrid graph latency overflow")?;
    }
    for &id in order {
        node_event(status, id, ProcessingPhase::Complete, None, tx);
    }
    Ok(BTreeMap::from([(
        target,
        GraphAudioOutput { pcm, context },
    )]))
}

#[derive(Default)]
pub(super) struct GraphRender {
    pub(super) outputs: BTreeMap<GraphPort, GraphAudioOutput>,
    pub(super) denoised: Option<audio::PcmAudio>,
    pub(super) pending_export: Option<(tempfile::NamedTempFile, PathBuf)>,
}

fn offline_export(settings: &ProcessingSettings) -> Option<&AudioExportRequest> {
    settings
        .audio_export
        .as_ref()
        .filter(|_| settings.graph_mode == Some(GraphExecutionMode::Offline))
}

fn complete_streamed_export(order: &[u64], status: &mut ProcessingTaskStatus, tx: &Sender<Event>) {
    status.graph_outputs.clear();
    for &id in order {
        node_event(status, id, ProcessingPhase::Complete, None, tx);
    }
}

struct ExportTimeline {
    channels: usize,
    latency: u64,
    written: u64,
}

impl ExportTimeline {
    fn new(channels: usize, latency: u64) -> Self {
        Self {
            channels,
            latency,
            written: 0,
        }
    }

    fn write(
        &mut self,
        writer: &mut super::export::ExportWriter<'_>,
        position: u64,
        samples: &[f32],
        source_frames: Option<u64>,
        progress: &mut ProgressReporter<'_>,
    ) -> Result<()> {
        let block = causal_export_block(
            position,
            samples,
            self.channels,
            self.latency,
            source_frames,
        )?;
        writer.write_frames(block)?;
        self.written = self
            .written
            .checked_add((block.len() / self.channels) as u64)
            .context("Graph export length overflow")?;
        progress.report(ProcessingPhase::Processing, self.written, source_frames);
        Ok(())
    }

    fn finish(self, source_frames: u64) -> Result<()> {
        ensure!(
            self.written == source_frames,
            "Graph export does not cover source timeline"
        );
        Ok(())
    }
}

fn causal_export_block(
    position: u64,
    samples: &[f32],
    channels: usize,
    latency: u64,
    source_frames: Option<u64>,
) -> Result<&[f32]> {
    let block_end = position
        .checked_add((samples.len() / channels) as u64)
        .context("Graph export block timeline overflow")?;
    let begin = position.max(latency);
    // Before EOF every block ends at or before N, hence also before latency+N.
    // Tail blocks require the exact EOF, especially when N is below latency.
    let end = source_frames.map_or(Ok(block_end), |frames| {
        latency
            .checked_add(frames)
            .map(|end| end.min(block_end))
            .context("Graph export timeline overflow")
    })?;
    if begin >= end {
        return Ok(&samples[..0]);
    }
    Ok(&samples[(begin - position) as usize * channels..(end - position) as usize * channels])
}

pub(super) fn execute_native(
    execution: Option<&ExecutionGraph<'_>>,
    renderer: audio::SourceRenderer,
    mut reopen: impl FnMut() -> Result<audio::SourceRenderer>,
    budget: Arc<audio::PcmBudget>,
    status: &mut ProcessingTaskStatus,
    cancel: &AtomicBool,
    progress: &mut ProgressReporter<'_>,
) -> Result<GraphRender> {
    let tx = progress.sender;
    let standalone = status.operation == ProcessingOperation::Denoise;
    let standalone_graph;
    let standalone_execution;
    let execution = if standalone {
        let source = GraphPort { node: 1, port: 0 };
        let target = GraphPort { node: 3, port: 0 };
        let graph = ProcessingGraph {
            revision: 0,
            next_id: 4,
            nodes: vec![
                GraphNode {
                    id: source.node,
                    kind: GraphNodeKind::Source,
                    position: [0.0; 2],
                },
                GraphNode {
                    id: target.node,
                    kind: GraphNodeKind::Denoise {
                        config: status.settings.denoise.clone(),
                        profile: status.settings.profile,
                    },
                    position: [0.0; 2],
                },
            ],
            edges: vec![GraphEdge {
                from: source,
                to: target,
            }],
        };
        standalone_graph = graph;
        standalone_execution = ExecutionGraph::new(&standalone_graph.validated()?, target)?;
        &standalone_execution
    } else {
        execution.context("Missing admitted graph execution")?
    };
    let graph = execution.graph;
    let target = execution.target;
    let order = &execution.order;
    let mut active_node = None;
    let outcome = (|| {
        let rate = renderer.format().sample_rate;
        let layout = Arc::clone(&renderer.format().layout);
        let channels = renderer.format().channels();
        let estimated_frames = renderer.format().estimated_frames();
        // Each decode consumes and drops its source before the next pass opens.
        // Without Profile passes the original decoder is the final output source.
        let mut renderer = Some(renderer);
        let mut profiles = BTreeMap::new();
        for (index, &id) in order.iter().enumerate() {
            active_node = None;
            check_cancel(cancel)?;
            if !standalone {
                progress.report(
                    ProcessingPhase::Processing,
                    index as u64,
                    Some(order.len() as u64),
                );
                node_event(status, id, ProcessingPhase::Processing, None, tx);
            }
            active_node = Some(id);
            if let GraphNodeKind::Denoise { config, profile } = &graph.node(id)?.kind
                && config.mode == DenoiseMode::Profile
            {
                let (start, end) = parse_profile_range(*profile, rate)?;
                ensure!(
                    start < end,
                    "Noise profile selection contains no source frames"
                );
                let mut engine = Engine::for_decoder(rate, Arc::clone(&layout));
                let upstream = engine.compile(
                    graph,
                    input_port(graph, id)?,
                    &BTreeMap::new(),
                    &profiles,
                    cancel,
                )?;
                let mut window = ProfileWindow::new(
                    rate,
                    usize::from(channels),
                    config.fft_size,
                    start,
                    end,
                    engine.nodes[upstream].latency,
                )?;
                let source_frames = engine.decode(
                    upstream,
                    match renderer.take() {
                        Some(renderer) => renderer,
                        None => reopen()?,
                    },
                    Some(window.finish),
                    cancel,
                    |position, samples, _| window.push(position, samples, cancel),
                )?;
                ensure!(
                    end <= source_frames,
                    "Noise profile selection lies outside the source"
                );
                profiles.insert(id, window.collect()?);
            }
        }
        // Compilation, decoding, and publication execute the requested output;
        // profile collection and validation instead belong to their own node.
        active_node = Some(target.node);
        let mut engine = Engine::for_decoder(rate, Arc::clone(&layout));
        let index = engine.compile(graph, target, &BTreeMap::new(), &profiles, cancel)?;
        let latency = engine.nodes[index].latency;
        drop(profiles);
        let renderer = match renderer.take() {
            Some(renderer) => renderer,
            None => reopen()?,
        };
        let request = offline_export(&status.settings);
        let (frames, output, pending_export) = if let Some(request) = request {
            let mut frames = None;
            let mut timeline = ExportTimeline::new(engine.channels, latency);
            let pending = super::export::prepare_streaming_encoded_export(
                rate,
                &layout,
                request,
                cancel,
                |writer| {
                    let decoded = engine.decode(
                        index,
                        renderer,
                        None,
                        cancel,
                        |position, samples, source_frames| {
                            timeline.write(writer, position, samples, source_frames, progress)
                        },
                    )?;
                    frames = Some(decoded);
                    timeline.finish(decoded)
                },
            )?;
            (
                frames.context("Missing decoded source frame count")?,
                None,
                Some(pending),
            )
        } else {
            let start_frame = if standalone {
                0
            } else {
                -i64::try_from(latency)?
            };
            let tail = if standalone {
                0
            } else {
                engine.nodes[index].frames
            };
            let expected_frames = estimated_frames.map(|frames| frames.saturating_add(tail));
            let mut builder =
                audio::PcmBuilder::with_expected_frames(rate, layout, budget, expected_frames)?;
            let frames =
                engine.decode(index, renderer, None, cancel, |position, block, frames| {
                    if standalone {
                        let source_position = frames.unwrap_or_else(|| {
                            position + (block.len() / usize::from(channels)) as u64
                        });
                        progress.report(
                            ProcessingPhase::Processing,
                            source_position,
                            frames.or(estimated_frames),
                        );
                    }
                    let block = if standalone {
                        causal_export_block(
                            position,
                            block,
                            usize::from(channels),
                            latency,
                            frames,
                        )?
                    } else {
                        block
                    };
                    builder.push(block)
                })?;
            let output = GraphPcm {
                pcm: builder.finish()?,
                start_frame,
            };
            (frames, Some(output), None)
        };
        for &id in order {
            active_node = Some(id);
            if let GraphNodeKind::Denoise {
                profile: Some(selection),
                ..
            } = &graph.node(id)?.kind
            {
                selection.validate()?;
                ensure!(
                    (selection.end_seconds * f64::from(rate)).floor() <= frames as f64,
                    "Noise profile selection lies outside the source"
                );
            }
        }
        active_node = Some(target.node);
        status.frames = Some(frames);
        let mut denoised = None;
        let outputs = if standalone {
            let output = output.context("Missing standalone denoise output")?;
            ensure!(
                output.pcm.frames() == frames,
                "Denoise output length mismatch"
            );
            denoised = Some(output.pcm);
            BTreeMap::new()
        } else if let Some(output) = output {
            publish(output, frames, target, order, status, tx)?
        } else {
            complete_streamed_export(order, status, tx);
            BTreeMap::new()
        };
        Ok(GraphRender {
            outputs,
            denoised,
            pending_export,
        })
    })();
    if let Err(error) = &outcome
        && !standalone
        && let Some(id) = active_node
    {
        node_failure(status, id, error, cancel, tx);
    }
    outcome
}

fn node_failure(
    status: &mut ProcessingTaskStatus,
    node: u64,
    error: &anyhow::Error,
    cancel: &AtomicBool,
    tx: &Sender<Event>,
) {
    let node = error
        .downcast_ref::<EvaluatingNode>()
        .map_or(node, |failure| failure.0);
    node_event(
        status,
        node,
        if cancel.load(Ordering::Acquire) {
            ProcessingPhase::Cancelled
        } else {
            ProcessingPhase::Failed
        },
        Some(format!("{error:#}")),
        tx,
    );
}

fn node_event(
    status: &mut ProcessingTaskStatus,
    node: u64,
    phase: ProcessingPhase,
    error: Option<String>,
    tx: &Sender<Event>,
) {
    let entry = status
        .graph_nodes
        .iter_mut()
        .find(|entry| entry.node == node)
        .expect("admitted node");
    entry.phase = phase;
    entry.error = error;
    let event = Event::GraphNode {
        id: status.id,
        status: entry.clone(),
    };
    // Node events are stage transitions, never per-block progress snapshots.
    let _ = tx.send_blocking(event);
}

pub(super) fn plan_info(runner: &audio::GraphRunner) -> GraphPlanInfo {
    GraphPlanInfo {
        estimated_state_bytes: runner.estimated_state_bytes() as u64,
        estimated_work_per_frame: runner.estimated_work_per_frame(),
        latency_frames: runner.latency_frames() as u64,
        tail_frames: runner.tail_frames() as u64,
    }
}

fn parse_profile_range(
    profile: Option<rivu_format::config::processing_graph::NoiseSelection>,
    rate: u32,
) -> Result<(u64, u64)> {
    let selection =
        profile.context("Profile mode requires an explicit selected noise-only range")?;
    selection.validate()?;
    let start = (selection.start_seconds * f64::from(rate)).floor() as u64;
    let end = (selection.end_seconds * f64::from(rate)).floor() as u64;
    Ok((start, end))
}

struct ProfileWindow {
    begin: u64,
    finish: u64,
    channels: usize,
    collector: ProfileCollector,
}

impl ProfileWindow {
    fn new(
        rate: u32,
        channels: usize,
        fft_size: usize,
        start: u64,
        end: u64,
        offset: u64,
    ) -> Result<Self> {
        let frames = end
            .checked_sub(start)
            .context("Invalid noise profile window")?;
        let begin = start
            .checked_add(offset)
            .context("Profile offset overflow")?;
        let finish = end.checked_add(offset).context("Profile offset overflow")?;
        let collector = ProfileCollector::new(rate, channels, fft_size, frames)?;
        Ok(Self {
            begin,
            finish,
            channels,
            collector,
        })
    }

    fn push(&mut self, position: u64, samples: &[f32], cancel: &AtomicBool) -> Result<()> {
        let from = position.max(self.begin);
        let to = (position + (samples.len() / self.channels) as u64).min(self.finish);
        if from < to {
            self.collector.push_block(
                &samples[(from - position) as usize * self.channels
                    ..(to - position) as usize * self.channels],
                &mut || cancel.load(Ordering::Acquire),
            )?;
        }
        Ok(())
    }

    fn collect(self) -> Result<NoiseProfile> {
        self.collector.finish()
    }
}

#[cfg(test)]
mod tests;
