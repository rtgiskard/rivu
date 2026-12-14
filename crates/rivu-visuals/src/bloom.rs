//! Shared HDR light target, optional quarter-resolution glow chain and final composite.
use gpui::{
    GpuProgram, GpuProgramDraw, GpuProgramFormat, GpuProgramInput, GpuProgramPass, GpuProgramTarget,
};
use std::sync::Arc;

pub(crate) fn program(
    shader: &'static str,
    input_bytes: usize,
    draws: Vec<GpuProgramDraw>,
    bloom: bool,
) -> Arc<GpuProgram> {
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
        draws,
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
    GpuProgram::new(shader, input_bytes, targets, passes).expect("valid HDR pass schedule")
}
