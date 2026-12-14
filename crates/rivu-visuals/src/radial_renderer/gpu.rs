use super::{FANCY_BANDS, RadialState, band_value};
use gpui::{
    App, Bounds, GpuProgram, GpuProgramDraw, GpuProgramState, GpuSource, Pixels, Window, point, px,
    size,
};
use rivu_format::config::AudioVisualizerStyle;
use std::sync::{Arc, LazyLock};

type Inputs = [[f32; 4]; 7 + FANCY_BANDS / 4];

fn build(bloom: bool) -> Arc<GpuProgram> {
    crate::bloom::program(
        include_str!("radial.wgsl"),
        size_of::<Inputs>(),
        vec![
            GpuProgramDraw {
                vertex: "bar",
                fragment: "bar_light",
                vertices: 4,
                instances: (2 * FANCY_BANDS) as u32,
                additive: true,
            },
            GpuProgramDraw {
                vertex: "ring",
                fragment: "ring_light",
                vertices: 514,
                instances: 7,
                additive: true,
            },
        ],
        bloom,
    )
}

fn color(rgb: u32, w: f32) -> [f32; 4] {
    let [_, r, g, b] = rgb.to_be_bytes();
    [
        f32::from(r) / 255.,
        f32::from(g) / 255.,
        f32::from(b) / 255.,
        w,
    ]
}

// Keep one input per live panel. Different sizes and styles share analysis
// and compiled pipelines but cannot overwrite one another's output.
struct Surface {
    state: Arc<GpuProgramState>,
    inputs: Inputs,
}

pub(super) fn paint(
    data: &RadialState,
    panel_id: u64,
    style: AudioVisualizerStyle,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    static BLOOM: LazyLock<Arc<GpuProgram>> = LazyLock::new(|| build(true));
    static DIRECT: LazyLock<Arc<GpuProgram>> = LazyLock::new(|| build(false));
    let side = bounds.size.width.min(bounds.size.height);
    if side <= px(8.) {
        return;
    }
    let panel = side / px(1.);
    // Include maximum bass excursion and a fixed glow margin, so the target
    // never resizes with the music.
    let diameter = (data.inner_diameter * panel * 0.5).max(4.);
    let side = if style == AudioVisualizerStyle::Rings {
        side.min(px(diameter + panel * 0.05 + 64.))
    } else {
        side
    };
    let logical = side / px(1.);
    // A square output avoids shading empty margins. Align the three glow levels.
    let extent = ((logical * window.scale_factor()).ceil() as u32)
        .clamp(16, 2048)
        .next_multiple_of(16);
    let scale = extent as f32 / logical;
    let mut inputs = [[0.; 4]; 7 + FANCY_BANDS / 4];
    inputs[0] = [
        extent as f32,
        scale,
        diameter * 0.5 * scale,
        data.displayed.len() as f32,
    ];
    inputs[1] = [
        data.bar_rotation(),
        data.time,
        data.bar_width,
        data.ring_opacity,
    ];
    inputs[2] = color(
        data.primary_color,
        f32::from(style != AudioVisualizerStyle::Rings),
    );
    inputs[3] = color(
        data.secondary_color,
        f32::from(style != AudioVisualizerStyle::Bars),
    );
    inputs[4] = color(data.background, data.bloom_intensity);
    inputs[5] = [0.05, 0.30, 0.60, 0.90].map(|f| band_value(data, f));
    inputs[6 + FANCY_BANDS / 4] = [panel * scale, 0., 0., 0.];
    for (dst, value) in inputs[6..]
        .as_flattened_mut()
        .iter_mut()
        .zip(&data.displayed)
    {
        *dst = (*value * data.sensitivity).clamp(0., 1.);
    }
    let program: &Arc<GpuProgram> = if data.bloom_intensity > 0. {
        &BLOOM
    } else {
        &DIRECT
    };
    let slot = window.use_keyed_state(("radial", panel_id), cx, |_, _| None::<Surface>);
    let state = slot.update(cx, |slot, _| {
        if let Some(previous) = slot
            && previous.inputs == inputs
        {
            return Some(previous.state.clone());
        }
        let state = slot
            .as_ref()
            .filter(|s| Arc::ptr_eq(s.state.program(), program))
            .map_or_else(
                || GpuProgramState::new(program.clone()),
                |s| s.state.clone(),
            );
        if let Err(error) = state.publish([extent; 2], bytemuck::bytes_of(&inputs).into()) {
            eprintln!("Radial publication: {error}");
            return None;
        }
        *slot = Some(Surface {
            inputs,
            state: state.clone(),
        });
        Some(state)
    });
    let origin = point(
        bounds.left() + (bounds.size.width - side) * 0.5,
        bounds.top() + (bounds.size.height - side) * 0.5,
    );
    if let Some(state) = state
        && let Err(error) = window.paint_gpu(
            Bounds::new(origin, size(side, side)),
            GpuSource::Program(state),
        )
    {
        eprintln!("Radial paint: {error}");
    }
}
