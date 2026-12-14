use super::{LightSegment, MIN_VISIBLE_STRENGTH};
use crate::{
    fractal_beams::SEGMENT_COUNT,
    fractal_flow::{MAX_EXTENT, MAX_SEGMENTS},
};
use gpui::{Bounds, GpuProgram, GpuProgramDraw, GpuProgramState, GpuSource, Pixels, Window, px};
use std::sync::{Arc, LazyLock, Weak};

// Uniform arrays have a fixed size. Specialize once per style so Beams
// neither uploads unused Flow history nor submits instances for it.
fn capacity(flow: bool) -> usize {
    if flow { MAX_SEGMENTS } else { SEGMENT_COUNT }
}

pub(super) struct Frame {
    pub(super) colors: [u32; 2],
    pub(super) bloom: f32,
    pub(super) lines: Vec<[u32; 2]>,
    flow: bool,
}

// Each endpoint uses 13 bits per axis. The remaining six bits in each word
// carry the low/high parts of a 10-bit intensity and a two-bit tone.
fn pack(s: &LightSegment, scale: f32) -> [u32; 2] {
    let axis = |v: f32| ((v * scale + 1.) * 4095.5 + 0.5) as u32;
    let point = |[x, y]: [f32; 2]| axis(x) | (axis(y) << 13);
    let power = (s.strength * 1023. + 0.5) as u32;
    [
        point(s.from) | (power << 26),
        point(s.to) | ((power >> 6) << 26) | ((s.tone as u32) << 30),
    ]
}

impl Frame {
    pub(super) fn new(
        flow: bool,
        segments: &[LightSegment],
        colors: [u32; 2],
        bloom: f32,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(bloom.is_finite(), "invalid fractal Bloom");
        let mut lines = Vec::with_capacity(segments.len());
        let scale = if flow { MAX_EXTENT.recip() } else { 1. };
        lines.extend(
            segments
                .iter()
                .filter(|s| s.strength >= MIN_VISIBLE_STRENGTH)
                .map(|s| pack(s, scale)),
        );
        anyhow::ensure!(
            lines.len() <= capacity(flow),
            "fractal segment capacity exceeded"
        );
        Ok(Self {
            flow,
            colors,
            bloom,
            lines,
        })
    }

    fn inputs(&self, target: Target, uniform_size: usize) -> Box<[u8]> {
        let mut bytes = Vec::with_capacity(uniform_size);
        let params = [
            target.size[0] as f32,
            target.size[1] as f32,
            self.lines.len() as f32,
            self.bloom,
        ];
        bytes.extend_from_slice(bytemuck::bytes_of(&params));
        let view = [
            target.aspect[0],
            target.aspect[1],
            if self.flow { MAX_EXTENT } else { 1. },
            0.,
        ];
        bytes.extend_from_slice(bytemuck::bytes_of(&view));
        for color in self.colors {
            let [_, r, g, b] = color.to_be_bytes();
            bytes.extend_from_slice(bytemuck::bytes_of(&[
                f32::from(r) / 255.,
                f32::from(g) / 255.,
                f32::from(b) / 255.,
                0.,
            ]));
        }
        bytes.extend_from_slice(bytemuck::cast_slice(&self.lines));
        bytes.resize(uniform_size, 0);
        bytes.into_boxed_slice()
    }
}

fn build(flow: bool, bloom: bool) -> Arc<GpuProgram> {
    // Keep the two WGSL array lengths in sync with the simulation bounds.
    const {
        assert!(SEGMENT_COUNT == 378 * 2 && MAX_SEGMENTS == 1656 * 2);
    }
    let shader = if flow {
        concat!("const FLOW = true;\n", include_str!("light.wgsl"))
    } else {
        concat!("const FLOW = false;\n", include_str!("light.wgsl"))
    };
    let segments = capacity(flow);
    let draw = |vertex, instances| GpuProgramDraw {
        vertex,
        fragment: "light",
        vertices: 4,
        instances,
        additive: true,
    };
    crate::bloom::program(
        shader,
        64 + segments * 8,
        vec![
            draw("stroke", segments as u32),
            draw("spark", if flow { 192 } else { 384 }),
        ],
        bloom,
    )
}

#[cfg(test)]
#[test]
fn peak_brightness_preserves_both_endpoints_and_tone() {
    let [a, b] = pack(
        &LightSegment {
            from: [-1., 1.],
            to: [1., -1.],
            strength: 1.,
            tone: 2,
        },
        1.,
    );
    let coords = |word: u32| [word & 8191, (word >> 13) & 8191];
    assert_eq!(coords(a), [0, 8191]);
    assert_eq!(coords(b), [8191, 0]);
    assert_eq!((a >> 26) | ((b >> 20) & 960), 1023);
    assert_eq!(b >> 30, 2);
}

// Keep projection independent of mip alignment, including during paused resize.
#[derive(Clone, Copy, PartialEq)]
struct Target {
    size: [u32; 2],
    aspect: [f32; 2],
}

impl Target {
    fn new([w, h]: [f32; 2], aspect: [f32; 2], flow: bool) -> Self {
        if !flow {
            let side = (w.ceil() as u32).clamp(16, 1536).next_multiple_of(16);
            return Self {
                size: [side; 2],
                aspect: [1.; 2],
            };
        }
        let scale = 1_f32
            .min(2048. / w.max(h))
            .min((1_500_000. / (w * h)).sqrt());
        // Round down so mip alignment cannot exceed the pixel budget.
        let size = [w, h].map(|v| ((v * scale) as u32 / 16).max(1) * 16);
        Self { size, aspect }
    }
}

#[cfg(test)]
#[test]
fn rectangular_targets_preserve_proportions_within_budget() {
    for dimensions in [[1600., 960.], [1440., 2560.], [5120., 1440.], [320., 2304.]] {
        let aspect = super::flow_aspect(dimensions);
        let target = Target::new(dimensions, aspect, true);
        let [x, y] = target.aspect;
        assert!(x.max(y) <= MAX_EXTENT);
        assert!(x.min(y) == 1. || x.max(y) == MAX_EXTENT);
        assert!((target.aspect[0] / target.aspect[1] - dimensions[0] / dimensions[1]).abs() < 1e-5);
        assert!(target.size.iter().all(|n| *n <= 2048 && *n >= 16));
        assert!(target.size[0] * target.size[1] <= 1_500_000);
    }
}

pub(super) struct Surface {
    state: Arc<GpuProgramState>,
    frame: Weak<Frame>,
    target: Target,
}

fn program(flow: bool, bloom: bool) -> &'static Arc<GpuProgram> {
    static FLOW: LazyLock<Arc<GpuProgram>> = LazyLock::new(|| build(true, true));
    static FLOW_DIRECT: LazyLock<Arc<GpuProgram>> = LazyLock::new(|| build(true, false));
    static BEAMS: LazyLock<Arc<GpuProgram>> = LazyLock::new(|| build(false, true));
    static BEAMS_DIRECT: LazyLock<Arc<GpuProgram>> = LazyLock::new(|| build(false, false));
    match (flow, bloom) {
        (true, true) => &FLOW,
        (true, false) => &FLOW_DIRECT,
        (false, true) => &BEAMS,
        (false, false) => &BEAMS_DIRECT,
    }
}

pub(super) fn paint(
    slot: &mut Option<Surface>,
    frame: &Arc<Frame>,
    bounds: Bounds<Pixels>,
    aspect: [f32; 2],
    window: &mut Window,
) -> anyhow::Result<()> {
    let target = Target::new(
        [bounds.size.width, bounds.size.height].map(|v| v / px(1.) * window.scale_factor()),
        aspect,
        frame.flow,
    );
    let state = if let Some(surface) = slot
        && surface.frame.as_ptr() == Arc::as_ptr(frame)
        && surface.target == target
    {
        surface.state.clone()
    } else {
        let program = program(frame.flow, frame.bloom > 0.);
        let state = slot
            .as_ref()
            .filter(|s| Arc::ptr_eq(s.state.program(), program))
            .map_or_else(
                || GpuProgramState::new(program.clone()),
                |s| s.state.clone(),
            );
        state.publish(target.size, frame.inputs(target, program.uniform_size()))?;
        *slot = Some(Surface {
            state: state.clone(),
            target,
            frame: Arc::downgrade(frame),
        });
        state
    };
    window.paint_gpu(bounds, GpuSource::Program(state))
}
