//! GPUI owns the device, render targets and pipelines. Separate definitions
//! let a zero Bloom setting omit the glow texture and all downsampling passes.
use super::INPUT_BYTES;
use gpui::{GpuProgram, GpuProgramDraw};
use std::sync::{Arc, LazyLock};

pub(super) fn program(bloom: bool) -> &'static Arc<GpuProgram> {
    static BLOOM: LazyLock<Arc<GpuProgram>> = LazyLock::new(|| build(true));
    static DIRECT: LazyLock<Arc<GpuProgram>> = LazyLock::new(|| build(false));
    if bloom { &BLOOM } else { &DIRECT }
}

fn build(bloom: bool) -> Arc<GpuProgram> {
    crate::bloom::program(
        include_str!("../spectral_waves.wgsl"),
        INPUT_BYTES,
        vec![
            GpuProgramDraw {
                vertex: "wave",
                fragment: "light",
                vertices: 1922,
                instances: 96,
                additive: true,
            },
            GpuProgramDraw {
                vertex: "particle",
                fragment: "light",
                vertices: 4,
                instances: 9500,
                additive: true,
            },
        ],
        bloom,
    )
}
