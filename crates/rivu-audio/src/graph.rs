//! Immutable, bounded worker-thread execution of a selected audio DAG closure.
//!
//! Each reachable node runs once per block, even with fan-out. Mix edges delay
//! their shorter paths to the longest path's declared algorithmic latency. There
//! is no limiter or normalization. Preparation and destruction belong on the
//! audio worker (or admission thread), never in the device callback.

use std::collections::{BTreeMap, BTreeSet};

use crate::processor::{NativeNodePlan, NativeProcessor};
use anyhow::{Context, Result, bail, ensure};
use rivu_dsp::denoise::{BlockDenoiser, DenoiseMode};
use rivu_dsp::mix::{DelayLine, MixInput, mix_inputs};
use rivu_format::config::processing_graph::{
    EqImplementation, GraphNodeKind, GraphPort, ProcessingGraph, ValidatedGraph,
};

pub const GRAPH_BLOCK_FRAMES: usize = 256;
const MAX_CALL_FRAMES: usize = 65_536;
const MAX_GRAPH_CHANNELS: usize = 32;
static SILENT_SOURCE: [f32; GRAPH_BLOCK_FRAMES * MAX_GRAPH_CHANNELS] =
    [0.0; GRAPH_BLOCK_FRAMES * MAX_GRAPH_CHANNELS];
const MAX_STATE_BYTES: usize = 64 * 1024 * 1024;
// Conservative arithmetic-work admission units, not a wall-clock deadline.
const MAX_WORK_PER_SECOND: u64 = 300_000_000;

struct Node {
    id: u64,
    inputs: Vec<MixInput>,
    // None is the source boundary; all downstream nodes own a native processor.
    processor: Option<NativeProcessor>,
    output: Vec<f32>,
    // Logical nodes retain identity/timing/counts; only physical owners store PCM.
    output_node: usize,
    needs_sum: bool,
    latency: usize,
    tail: usize,
    input_tail: usize,
    blocks: u64,
}

#[derive(Clone, Debug)]
pub struct GraphSnapshot {
    graph: std::sync::Arc<ProcessingGraph>,
    target: GraphPort,
    boundary: Option<GraphPort>,
    sample_rate: u32,
    channels: usize,
    source_start_frame: i64,
    published_frames: Option<u64>,
}

impl GraphSnapshot {
    pub(crate) fn source_context(&self) -> (usize, Option<u64>) {
        (
            self.source_start_frame.unsigned_abs() as usize,
            self.published_frames,
        )
    }

    pub fn prepare(&self) -> Result<GraphRunner> {
        let mut runner = GraphRunner::prepare(
            std::sync::Arc::clone(&self.graph),
            self.target,
            self.boundary,
            self.sample_rate,
            self.channels,
        )?;
        if let Some(frames) = self.published_frames {
            runner.set_source_context(self.source_start_frame, frames)?;
        }
        Ok(runner)
    }
}

struct PlannedNode<'a> {
    port: GraphPort,
    inputs: Vec<MixInput>,
    native: Option<NativeNodePlan<'a>>,
    needs_sum: bool,
    latency: usize,
    input_latency: usize,
    tail: usize,
    input_tail: usize,
}

/// Lightweight admission result. No DSP instances, delay lines, or PCM blocks
/// are allocated until the selected plan is prepared.
pub struct GraphPlan<'a> {
    graph: &'a ProcessingGraph,
    target: GraphPort,
    boundary: Option<GraphPort>,
    sample_rate: u32,
    channels: usize,
    nodes: Vec<PlannedNode<'a>>,
    state_bytes: usize,
    work_per_frame: u64,
}

impl GraphPlan<'_> {
    pub fn prepare(self) -> Result<GraphRunner> {
        let graph = std::sync::Arc::new(self.graph.clone());
        self.prepare_owned(graph)
    }

    fn prepare_owned(self, graph: std::sync::Arc<ProcessingGraph>) -> Result<GraphRunner> {
        let needs_sum = self.nodes.iter().any(|node| node.needs_sum);
        let mut nodes: Vec<Node> = Vec::with_capacity(self.nodes.len());
        for mut planned in self.nodes {
            let processor = planned
                .native
                .map(|native| native.prepare(None, GRAPH_BLOCK_FRAMES))
                .transpose()?;
            for input in &mut planned.inputs {
                input.delay = DelayLine::new(
                    (planned.input_latency - nodes[input.node].latency) * self.channels,
                );
            }
            let output_node =
                if processor.as_ref().is_some_and(NativeProcessor::is_pass) && !planned.needs_sum {
                    nodes[planned.inputs[0].node].output_node
                } else {
                    nodes.len()
                };
            nodes.push(Node {
                id: planned.port.node,
                inputs: planned.inputs,
                processor,
                output: Vec::new(),
                output_node,
                needs_sum: planned.needs_sum,
                latency: planned.latency,
                tail: planned.tail,
                input_tail: planned.input_tail,
                blocks: 0,
            });
        }
        let output = nodes.last().context("empty realtime graph")?;
        // Aliases are created only for a prepared Pass with a single,
        // undelayed unity input. If every output aliases the source (or cached
        // boundary), no node in the selected closure needs a PCM block.
        let is_identity = nodes[0].processor.is_none()
            && output.tail == 0
            && nodes.iter().all(|node| node.output_node == 0);
        let (latency, tail) = (output.latency, output.tail);
        for (index, node) in nodes.iter_mut().enumerate() {
            if node.processor.is_some() && node.output_node == index {
                node.output = vec![0.0; GRAPH_BLOCK_FRAMES * self.channels];
            }
        }
        Ok(GraphRunner {
            latency,
            tail,
            is_identity,
            nodes,
            sum: if needs_sum {
                vec![0.0; GRAPH_BLOCK_FRAMES * self.channels]
            } else {
                Vec::new()
            },
            channels: self.channels,
            sample_rate: self.sample_rate,
            estimated_state_bytes: self.state_bytes,
            estimated_work_per_frame: self.work_per_frame,
            processed_frames: 0,
            source_frames: None,
            source_start_frame: 0,
            published_frames: None,
            graph,
            target: self.target,
            boundary: self.boundary,
        })
    }
}

/// A prepared immutable graph snapshot, including a cached-prefix boundary when
/// requested. `process_interleaved` has zero steady-state allocations. Input and
/// output remain native-rate, native-layout, unclipped PCM. Calls are bounded to
/// 65,536 frames; internal node rounds contain at most 256 frames.
pub struct GraphRunner {
    nodes: Vec<Node>,
    // Nodes execute serially, so all weighted/delayed inputs share one scratch block.
    sum: Vec<f64>,
    is_identity: bool,
    channels: usize,
    sample_rate: u32,
    latency: usize,
    tail: usize,
    estimated_state_bytes: usize,
    estimated_work_per_frame: u64,
    processed_frames: u64,
    source_frames: Option<u64>,
    source_start_frame: i64,
    published_frames: Option<u64>,
    graph: std::sync::Arc<ProcessingGraph>,
    target: GraphPort,
    boundary: Option<GraphPort>,
}

impl std::fmt::Debug for GraphRunner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GraphRunner")
            .field("nodes", &self.nodes.len())
            .field("sample_rate", &self.sample_rate)
            .field("channels", &self.channels)
            .field("latency_frames", &self.latency)
            .field("tail_frames", &self.tail)
            .field("estimated_state_bytes", &self.estimated_state_bytes)
            .field("estimated_work_per_frame", &self.estimated_work_per_frame)
            .finish_non_exhaustive()
    }
}
impl GraphRunner {
    pub fn compile(
        graph: &ProcessingGraph,
        target: GraphPort,
        sample_rate: u32,
        channels: usize,
    ) -> Result<Self> {
        Self::plan(graph, target, None, sample_rate, channels)?.prepare()
    }

    /// The supplied PCM is the source-aligned cached output of `boundary`.
    /// Every path to the target must cross that exact output port. Other source
    /// paths and a second output of the same separation node are rejected, not
    /// replaced with the wrong cached stream or silently rendered offline.
    pub fn compile_from_boundary(
        graph: &ProcessingGraph,
        target: GraphPort,
        boundary: GraphPort,
        sample_rate: u32,
        channels: usize,
    ) -> Result<Self> {
        Self::plan(graph, target, Some(boundary), sample_rate, channels)?.prepare()
    }

    fn prepare(
        graph: std::sync::Arc<ProcessingGraph>,
        target: GraphPort,
        boundary: Option<GraphPort>,
        sample_rate: u32,
        channels: usize,
    ) -> Result<Self> {
        Self::plan(&graph, target, boundary, sample_rate, channels)?
            .prepare_owned(std::sync::Arc::clone(&graph))
    }

    /// Admit topology, capability, latency, and budgets without constructing DSP.
    /// Numerical DSP preparation errors can still be returned by `GraphPlan::prepare`.
    pub fn plan(
        graph: &ProcessingGraph,
        target: GraphPort,
        boundary: Option<GraphPort>,
        sample_rate: u32,
        channels: usize,
    ) -> Result<GraphPlan<'_>> {
        Self::plan_validated(&graph.validated()?, target, boundary, sample_rate, channels)
    }

    /// Admit a candidate using a full-graph validation proof for this immutable borrow.
    /// Boundary dominance, format, capability, and resource admission remain per candidate.
    pub fn plan_validated<'a>(
        validated: &ValidatedGraph<'a>,
        target: GraphPort,
        boundary: Option<GraphPort>,
        sample_rate: u32,
        channels: usize,
    ) -> Result<GraphPlan<'a>> {
        let graph = validated.graph();
        ensure!(
            sample_rate > 0 && channels > 0 && channels <= MAX_GRAPH_CHANNELS,
            "realtime graph requires a nonzero sample rate and 1..={MAX_GRAPH_CHANNELS} channels"
        );
        if let Some(boundary) = boundary {
            ensure!(
                (boundary.port as usize) < graph.node(boundary.node)?.kind.outputs(),
                "invalid cached graph boundary port"
            );
        }
        let mut ordered = Vec::new();
        visit(graph, target, boundary, &mut BTreeSet::new(), &mut ordered)?;
        let mut indices: BTreeMap<GraphPort, usize> = BTreeMap::new();
        let mut nodes: Vec<PlannedNode<'a>> = Vec::with_capacity(ordered.len());
        let mut state_bytes = 0usize;
        let mut work_per_frame = 0u64;
        let mut has_sum = false;
        for port in ordered {
            let graph_node = graph.node(port.node)?;
            let is_source =
                boundary == Some(port) || matches!(graph_node.kind, GraphNodeKind::Source);
            let mut inputs = Vec::new();
            let mut upstream_latency = 0;
            let mut upstream_tail = 0;
            if !is_source {
                for input_port in 0..graph_node.kind.inputs() {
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
                        .context("realtime graph has a disconnected input")?;
                    let index = *indices
                        .get(&edge.from)
                        .context("graph input was not compiled")?;
                    upstream_latency = upstream_latency.max(nodes[index].latency);
                    inputs.push(MixInput {
                        node: index,
                        gain: 1.0,
                        delay: DelayLine::new(0),
                    });
                }
                for (input, gain) in inputs.iter_mut().zip(graph_node.kind.input_gains()) {
                    let delay = upstream_latency - nodes[input.node].latency;
                    state_bytes = state_bytes.saturating_add(delay * channels * 4);
                    ensure!(
                        state_bytes <= MAX_STATE_BYTES,
                        "realtime graph exceeds 64 MiB state budget"
                    );
                    upstream_tail = upstream_tail.max(nodes[input.node].tail + delay);
                    input.gain = gain;
                }
            }
            let native = if is_source {
                None
            } else {
                match &graph_node.kind {
                    GraphNodeKind::Denoise { config, .. } => ensure!(
                        config.mode != DenoiseMode::Profile,
                        "profile denoise requires offline profile capture; use a cached prefix in Hybrid mode"
                    ),
                    GraphNodeKind::Speech { .. } | GraphNodeKind::Separate { .. } => bail!(
                        "node {} requires model inference and is unsupported realtime; select Hybrid or Offline execution",
                        port.node
                    ),
                    _ => {}
                }
                Some(NativeNodePlan::new(
                    &graph_node.kind,
                    sample_rate,
                    channels,
                )?)
            };
            let needs_sum = !is_source
                && !(inputs.len() == 1
                    && inputs[0].gain == 1.0
                    && nodes[inputs[0].node].latency == upstream_latency);
            if needs_sum && !has_sum {
                state_bytes =
                    state_bytes.saturating_add(GRAPH_BLOCK_FRAMES * channels * size_of::<f64>());
                has_sum = true;
            }
            // Bound cumulative state and work before preparing any processor.
            let (extra_state, extra_work) =
                if native.as_ref().is_none_or(NativeNodePlan::is_bypassed) {
                    (0, 0)
                } else {
                    estimate(&graph_node.kind, sample_rate, channels)?
                };
            state_bytes =
                state_bytes.saturating_add(extra_state + GRAPH_BLOCK_FRAMES * channels * 4);
            // Keep output admission conservative even for aliased logical nodes.
            // Wide sums charge multiply/add per edge plus clearing, rounding,
            // and finite validation per output sample; unity copies stay cheap.
            let input_work = if needs_sum {
                inputs.len() as u64 * 2 + 3
            } else {
                inputs.len() as u64
            };
            work_per_frame =
                work_per_frame.saturating_add(extra_work + input_work * channels as u64);
            ensure!(
                state_bytes <= MAX_STATE_BYTES,
                "realtime graph exceeds 64 MiB state budget"
            );
            ensure!(
                work_per_frame.saturating_mul(u64::from(sample_rate)) <= MAX_WORK_PER_SECOND,
                "realtime graph exceeds arithmetic work budget; use Hybrid or Offline execution"
            );
            let (latency, tail) = native
                .as_ref()
                .map_or((0, 0), NativeNodePlan::timing_frames);
            let latency = upstream_latency + latency;
            ensure!(
                latency <= sample_rate as usize * 2,
                "realtime graph latency exceeds two seconds; use Offline execution"
            );
            indices.insert(port, nodes.len());
            nodes.push(PlannedNode {
                port,
                inputs,
                native,
                needs_sum,
                latency,
                input_latency: upstream_latency,
                tail: upstream_tail + tail,
                input_tail: upstream_tail,
            });
        }
        ensure!(!nodes.is_empty(), "empty realtime graph");
        Ok(GraphPlan {
            graph,
            target,
            boundary,
            sample_rate,
            channels,
            nodes,
            state_bytes,
            work_per_frame,
        })
    }

    pub fn snapshot(&self) -> GraphSnapshot {
        GraphSnapshot {
            graph: std::sync::Arc::clone(&self.graph),
            target: self.target,
            boundary: self.boundary,
            sample_rate: self.sample_rate,
            channels: self.channels,
            source_start_frame: self.source_start_frame,
            published_frames: self.published_frames,
        }
    }
    pub(crate) fn source_lead_frames(&self) -> usize {
        self.source_start_frame.unsigned_abs() as usize
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    pub fn channels(&self) -> usize {
        self.channels
    }
    pub fn latency_frames(&self) -> usize {
        self.latency + self.source_start_frame.unsigned_abs() as usize
    }
    pub fn tail_frames(&self) -> usize {
        self.tail
    }
    pub fn estimated_state_bytes(&self) -> usize {
        self.estimated_state_bytes
    }
    pub fn estimated_work_per_frame(&self) -> u64 {
        self.estimated_work_per_frame
    }
    /// No allocation: each entry identifies a shared node and its block count.
    pub fn node_process_counts(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.nodes.iter().map(|node| (node.id, node.blocks))
    }
    /// Describe a full guarded cached prefix. Its first frame may precede the
    /// selected source; only the original source timeline is published.
    pub fn set_source_context(&mut self, start_frame: i64, frames: u64) -> Result<()> {
        ensure!(
            start_frame <= 0,
            "cached graph context starts after the source"
        );
        let preguard = usize::try_from(start_frame.unsigned_abs())
            .context("cached graph preguard exceeds addressable frame count")?;
        self.latency
            .checked_add(preguard)
            .context("cached graph latency exceeds addressable frame count")?;
        self.source_start_frame = start_frame;
        self.published_frames = Some(frames);
        Ok(())
    }
    pub fn published_frames(&self) -> Option<u64> {
        self.published_frames
    }
    pub fn reset(&mut self) {
        self.processed_frames = 0;
        self.source_frames = None;
        for node in &mut self.nodes {
            node.output.fill(0.0);
            node.blocks = 0;
            for input in &mut node.inputs {
                input.delay.reset();
            }
            if let Some(native) = &mut node.processor {
                native.reset();
            }
        }
    }
    fn validate_input(&self, samples: &[f32], max_frames: usize) -> Result<usize> {
        ensure!(
            self.source_frames.is_none(),
            "graph source already finished"
        );
        ensure!(
            samples.len().is_multiple_of(self.channels),
            "incomplete graph input frame"
        );
        let frames = samples.len() / self.channels;
        ensure!(
            frames <= max_frames,
            "graph call exceeds {max_frames} frames"
        );
        ensure!(
            samples.iter().all(|value| value.is_finite()),
            "graph input is not finite"
        );
        Ok(frames)
    }

    pub fn process_interleaved(&mut self, samples: &mut [f32]) -> Result<()> {
        let frames = self.validate_input(samples, MAX_CALL_FRAMES)?;
        let chunks = samples.chunks_mut(GRAPH_BLOCK_FRAMES * self.channels);
        if self.is_identity {
            let blocks = chunks.len() as u64;
            if blocks != 0 {
                for node in &mut self.nodes {
                    node.blocks = node.blocks.saturating_add(blocks);
                }
                self.processed_frames += frames as u64;
            }
            return Ok(());
        }
        for chunk in chunks {
            let target = self.process_chunk(chunk)?;
            chunk.copy_from_slice(&self.nodes[target].output[..chunk.len()]);
        }
        Ok(())
    }

    /// Run one decoder block while the original source PCM is still borrowed.
    pub(crate) fn process_block<'a>(&'a mut self, source: &'a [f32]) -> Result<&'a [f32]> {
        self.validate_input(source, GRAPH_BLOCK_FRAMES)?;
        if source.is_empty() {
            return Ok(source);
        }
        let target = self.process_chunk(source)?;
        Ok(if target == 0 {
            source
        } else {
            &self.nodes[target].output[..source.len()]
        })
    }

    /// Drain actual per-node tails after source EOF. Padding is never admitted
    /// as source input to a denoiser; each is finished at its upstream EOF.
    pub fn finish_interleaved(&mut self, samples: &mut [f32]) -> Result<usize> {
        ensure!(
            samples.len().is_multiple_of(self.channels),
            "incomplete graph output frame"
        );
        ensure!(
            samples.len() / self.channels <= MAX_CALL_FRAMES,
            "graph drain exceeds work bound"
        );
        let frames = self.finish_frames(samples.len() / self.channels);
        for chunk in
            samples[..frames * self.channels].chunks_mut(GRAPH_BLOCK_FRAMES * self.channels)
        {
            chunk.copy_from_slice(self.drain_chunk(chunk.len())?);
        }
        Ok(frames)
    }

    /// Drain one graph block and borrow its output until the next graph call.
    pub(crate) fn finish_block(&mut self) -> Result<&[f32]> {
        let frames = self.finish_frames(GRAPH_BLOCK_FRAMES);
        if frames == 0 {
            return Ok(&[]);
        }
        self.drain_chunk(frames * self.channels)
    }

    fn finish_frames(&mut self, max_frames: usize) -> usize {
        let source_frames = *self.source_frames.get_or_insert(self.processed_frames);
        let remaining = (source_frames + self.tail as u64).saturating_sub(self.processed_frames);
        remaining.min(max_frames as u64) as usize
    }

    fn drain_chunk(&mut self, len: usize) -> Result<&[f32]> {
        let target = self.process_chunk(&SILENT_SOURCE[..len])?;
        Ok(&self.nodes[target].output[..len])
    }

    fn process_chunk(&mut self, source: &[f32]) -> Result<usize> {
        let frames = source.len() / self.channels;
        for index in 0..self.nodes.len() {
            let (previous, remaining) = self.nodes.split_at_mut(index);
            let node = &mut remaining[0];
            if index == 0 || node.output_node != index {
                node.blocks = node.blocks.saturating_add(1);
                continue;
            }
            let output_frames = self.source_frames.map_or(frames, |source| {
                (source + node.tail as u64)
                    .saturating_sub(self.processed_frames)
                    .min(frames as u64) as usize
            });
            node.output[output_frames * self.channels..source.len()].fill(0.0);
            let output = &mut node.output[..output_frames * self.channels];
            if let Some(native) = &mut node.processor {
                let samples = |index: usize| {
                    let index = previous[index].output_node;
                    if index == 0 {
                        source
                    } else {
                        &previous[index].output
                    }
                };
                ensure!(
                    mix_inputs(
                        &mut node.inputs,
                        node.needs_sum,
                        &mut self.sum,
                        output,
                        samples
                    ),
                    "graph node {} produced non-finite PCM",
                    node.id
                );
                let input_frames = self.source_frames.map_or(output_frames, |source| {
                    (source + node.input_tail as u64)
                        .saturating_sub(self.processed_frames)
                        .min(output_frames as u64) as usize
                });
                let eof = self.source_frames.is_some_and(|source| {
                    self.processed_frames + frames as u64 >= source + node.input_tail as u64
                });
                native.process(output, input_frames * self.channels, eof, &mut || false)?;
            }
            node.blocks = node.blocks.saturating_add(1);
        }
        let target = self.nodes.last().expect("compiled target").output_node;
        self.processed_frames += frames as u64;
        Ok(target)
    }
}

fn visit(
    graph: &ProcessingGraph,
    port: GraphPort,
    boundary: Option<GraphPort>,
    seen: &mut BTreeSet<GraphPort>,
    ordered: &mut Vec<GraphPort>,
) -> Result<()> {
    let node = graph.node(port.node)?;
    ensure!(
        (port.port as usize) < node.kind.outputs(),
        "invalid realtime graph output port"
    );
    if !seen.insert(port) {
        return Ok(());
    }
    if boundary != Some(port) {
        ensure!(
            boundary.is_none_or(|cut| cut.node != port.node),
            "cached prefix contains only one output port; the suffix requires a second stream"
        );
        ensure!(
            !(boundary.is_some() && matches!(node.kind, GraphNodeKind::Source)),
            "cached prefix does not dominate target; another live source path remains"
        );
        for input in 0..node.kind.inputs() {
            let edge = graph
                .edges
                .iter()
                .find(|edge| {
                    edge.to
                        == GraphPort {
                            node: port.node,
                            port: input as u16,
                        }
                })
                .context("realtime graph has a disconnected input")?;
            visit(graph, edge.from, boundary, seen, ordered)?;
        }
    }
    ordered.push(port);
    Ok(())
}

fn estimate(kind: &GraphNodeKind, sample_rate: u32, channels: usize) -> Result<(usize, u64)> {
    let (state, work) = match kind {
        GraphNodeKind::Equalizer {
            config,
            implementation,
        } if config.enabled => match implementation {
            EqImplementation::Iir => {
                let stages = config.effective_section_count();
                (
                    stages * channels * 16 * 3,
                    stages as u64 * channels as u64 * 12,
                )
            }
            EqImplementation::LinearPhase { taps } => {
                let partitions = taps.div_ceil(GRAPH_BLOCK_FRAMES);
                (
                    channels * partitions * 512 * 16 + channels * 256 * 8 + 512 * 24,
                    channels as u64 * (partitions as u64 * 16 + 288),
                )
            }
        },
        GraphNodeKind::Denoise { config, .. } => {
            let state = BlockDenoiser::estimated_state_bytes(
                config,
                sample_rate,
                channels,
                GRAPH_BLOCK_FRAMES,
            )?;
            let spectral = config.mode != DenoiseMode::Off;
            let fft_size = if spectral { config.fft_size } else { 0 };
            // A hum notch has five multiplies and four adds/subtracts; use the
            // IIR stage allowance (12 units) to include validation and conversion.
            let hum = if config.hum.enabled {
                config.hum.harmonics as u64 * 12
            } else {
                0
            };
            let repair = if config.impulse.enabled {
                let width = config.impulse.max_width as u64;
                let radius = width + 2;
                let differences = width + 3;
                // Per-channel context movement/differences, quadratic allowance
                // for the small median sort, and worst-case search/interpolation.
                4 * radius + differences * differences + 24 * width + 32
            } else {
                0
            };
            let work = channels as u64
                * (fft_size.checked_ilog2().unwrap_or(0) as u64 * 32 + 128 + hum + repair)
                + if spectral {
                    config.smoothing_bins as u64 * 16
                } else {
                    0
                }
                + 256;
            (state, work)
        }
        _ => (0, 0),
    };
    Ok((state, work))
}

#[cfg(test)]
mod tests;
