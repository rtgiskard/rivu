//! GPUI owns the device, render targets and pipelines. Separate definitions
//! let a zero Bloom setting omit the glow texture and all downsampling passes.
use super::INPUT_BYTES;
use gpui::{
    GpuProgram, GpuProgramDraw, GpuProgramFormat, GpuProgramInput, GpuProgramPass, GpuProgramTarget,
};
use std::sync::{Arc, LazyLock};

pub(super) fn program(bloom: bool) -> &'static Arc<GpuProgram> {
    static BLOOM: LazyLock<Arc<GpuProgram>> = LazyLock::new(|| build(true));
    static DIRECT: LazyLock<Arc<GpuProgram>> = LazyLock::new(|| build(false));
    if bloom { &BLOOM } else { &DIRECT }
}

fn build(bloom: bool) -> Arc<GpuProgram> {
    let hdr = GpuProgramTarget {
        divisor: 1,
        levels: 1,
        format: GpuProgramFormat::Rgba16Float,
    };
    let mut targets = vec![hdr];
    let light = GpuProgramInput {
        target: 0,
        level: None,
    };
    let mut passes = vec![GpuProgramPass {
        target: 0,
        inputs: vec![],
        draws: vec![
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
    }];
    let quad = |target, inputs, fragment| GpuProgramPass {
        target,
        inputs,
        draws: vec![GpuProgramDraw {
            vertex: "quad",
            fragment,
            vertices: 4,
            instances: 1,
            additive: false,
        }],
    };
    let mut inputs = vec![light];
    if bloom {
        let glow = targets.len();
        targets.push(GpuProgramTarget {
            divisor: 4,
            levels: 3,
            ..hdr
        });
        let mut source = light;
        for level in 0..3 {
            passes.push(quad(glow, vec![source], "downsample"));
            source = GpuProgramInput {
                target: glow,
                level: Some(level),
            };
        }
        inputs.push(GpuProgramInput {
            target: glow,
            level: None,
        });
    }
    passes.push(quad(
        targets.len(),
        inputs,
        if bloom { "composite" } else { "direct" },
    ));
    targets.push(GpuProgramTarget {
        format: GpuProgramFormat::Rgba8,
        ..hdr
    });
    GpuProgram::new(
        include_str!("../spectral_waves.wgsl"),
        INPUT_BYTES,
        targets,
        passes,
    )
    .expect("valid Spectral Waves pass schedule")
}
