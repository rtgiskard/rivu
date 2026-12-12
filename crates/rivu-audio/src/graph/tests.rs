use super::*;
use rivu_dsp::equalizer::iir::Equalizer;
use rivu_dsp::{
    denoise::DenoiseConfig,
    equalizer::config::{EqBand, EqualizerConfig, FilterKind, MAX_BANDS},
};
use rivu_format::config::processing_graph::{GraphEdge, GraphNode};

fn port(node: u64, port: u16) -> GraphPort {
    GraphPort { node, port }
}
fn chain_graph(kind: GraphNodeKind, processors: usize) -> ProcessingGraph {
    let mut kinds = vec![GraphNodeKind::Source];
    kinds.extend((0..processors).map(|_| kind.clone()));
    kinds.push(GraphNodeKind::Output);
    ProcessingGraph {
        revision: 0,
        next_id: processors as u64 + 3,
        nodes: kinds
            .into_iter()
            .enumerate()
            .map(|(index, kind)| GraphNode {
                id: index as u64 + 1,
                position: [0.0; 2],
                kind,
            })
            .collect(),
        edges: (1..processors as u64 + 2)
            .map(|id| GraphEdge {
                from: port(id, 0),
                to: port(id + 1, 0),
            })
            .collect(),
    }
}

fn denoise_chain(config: DenoiseConfig, processors: usize) -> ProcessingGraph {
    chain_graph(
        GraphNodeKind::Denoise {
            config,
            profile: None,
        },
        processors,
    )
}

fn assert_over_work_budget(plan: Result<GraphPlan<'_>>) {
    let error = plan
        .err()
        .expect("plan must exceed the arithmetic work budget");
    assert!(
        error.to_string().contains("arithmetic work budget"),
        "{error:#}"
    );
}

fn attenuated_sum_graph() -> ProcessingGraph {
    let mut graph = chain_graph(
        GraphNodeKind::Mix {
            gains_db: vec![-75.0, 0.0],
            muted: vec![false, true],
            solo: vec![false; 2],
        },
        3,
    );
    graph.nodes[3].kind = GraphNodeKind::Mix {
        gains_db: vec![0.0; 3],
        muted: vec![false; 3],
        solo: vec![false; 3],
    };
    graph.edges[2].from = port(1, 0);
    graph.edges.extend(
        [(1, 2, 1), (2, 3, 1), (3, 4, 1), (3, 4, 2)]
            .into_iter()
            .map(|(from, to, input)| GraphEdge {
                from: port(from, 0),
                to: port(to, input),
            }),
    );
    graph
}

#[test]
fn native_mix_rounds_once_after_two_small_contributions() {
    let graph = attenuated_sum_graph();
    let gain = 10.0_f64.powf(-75.0 / 20.0);
    let first = gain as f32;
    let tiny = (f64::from(first) * gain) as f32;
    let expected = (1.0 + f64::from(tiny) + f64::from(tiny)) as f32;
    assert_eq!(expected.to_bits(), 1.0_f32.to_bits() + 1);
    assert_eq!((1.0_f32 + tiny) + tiny, 1.0);
    let mut runner = GraphRunner::compile(&graph, port(5, 0), 48_000, 2).unwrap();
    for chunk_frames in [GRAPH_BLOCK_FRAMES, 37] {
        let mut samples: Vec<_> = (0..GRAPH_BLOCK_FRAMES * 2 + 17)
            .flat_map(|_| [1.0, -1.0])
            .collect();
        for chunk in samples.chunks_mut(chunk_frames * 2) {
            runner.process_interleaved(chunk).unwrap();
        }
        assert!(
            samples
                .as_chunks::<2>()
                .0
                .iter()
                .all(|frame| *frame == [expected, -expected])
        );
        assert_eq!(runner.finish_interleaved(&mut [0.0; 2]).unwrap(), 0);
        runner.reset();
    }
}

#[test]
fn native_mix_uses_wide_db_gain_before_rounding_to_pcm() {
    for gain_db in [-119.75, -75.03125, -6.0206, 0.125, 23.75] {
        let mut graph = chain_graph(
            GraphNodeKind::Mix {
                gains_db: vec![gain_db, 0.0],
                muted: vec![false, true],
                solo: vec![false; 2],
            },
            1,
        );
        graph.edges.push(GraphEdge {
            from: port(1, 0),
            to: port(2, 1),
        });
        let gain = 10.0_f64.powf(f64::from(gain_db) / 20.0);
        let mut samples: Vec<_> = (1..=513).map(|i| i as f32 / 513.0).collect();
        let expected: Vec<_> = samples
            .iter()
            .map(|sample| (f64::from(*sample) * gain) as f32)
            .collect();
        let mut runner = GraphRunner::compile(&graph, port(3, 0), 48_000, 1).unwrap();
        runner.process_interleaved(&mut samples).unwrap();
        assert_eq!(samples, expected, "gain {gain_db} dB");
    }
}

#[test]
fn wide_mix_scratch_is_shared_and_charged_with_work_admission() {
    let graph = attenuated_sum_graph();
    let runner = GraphRunner::compile(&graph, port(5, 0), 48_000, 2).unwrap();
    assert_eq!(runner.sum.len(), GRAPH_BLOCK_FRAMES * 2);
    assert_eq!(
        runner.estimated_state_bytes(),
        GRAPH_BLOCK_FRAMES * 2 * (5 * size_of::<f32>() + size_of::<f64>())
    );
    let work = 2 * ((2 * 2 + 3) * 2 + (3 * 2 + 3) + 1);
    assert_eq!(runner.estimated_work_per_frame(), work);
    let rate = (MAX_WORK_PER_SECOND / work) as u32;
    assert!(GraphRunner::plan(&graph, port(5, 0), None, rate, 2).is_ok());
    assert!(GraphRunner::plan(&graph, port(5, 0), None, rate + 1, 2).is_err());
}

#[test]
fn delay_lines_keep_wide_contributions_and_reset_history() {
    let tiny = 4.0e-8_f32;
    let mut delayed = DelayLine::new(1);
    let mut sum = [0.0];
    delayed.add(&[tiny], &mut sum, 1.0);
    assert_eq!(sum, [0.0]);
    sum[0] = 1.0;
    delayed.add(&[0.0], &mut sum, 1.0);
    assert_eq!(sum, [1.0 + f64::from(tiny)]);
    DelayLine::new(0).add(&[tiny], &mut sum, 1.0);
    assert_eq!((sum[0] as f32).to_bits(), 1.0_f32.to_bits() + 1);
    delayed.add(&[tiny], &mut [0.0], 1.0);
    delayed.reset();
    sum.fill(0.0);
    delayed.add(&[0.0], &mut sum, 1.0);
    assert_eq!(sum, [0.0]);
}

#[test]
fn six_off_denoisers_keep_only_edge_and_output_costs() {
    let graph = denoise_chain(DenoiseConfig::default(), 6);
    let mut runner = GraphRunner::compile(&graph, port(8, 0), 48_000, 2).unwrap();
    assert_eq!(runner.latency_frames(), 0);
    assert_eq!(runner.tail_frames(), 0);
    assert_eq!(
        runner.estimated_state_bytes(),
        8 * GRAPH_BLOCK_FRAMES * 2 * 4
    );
    assert_eq!(runner.estimated_work_per_frame(), 7 * 2);
    let original: Vec<_> = (0..2048)
        .flat_map(|frame| [(frame as f32 * 0.017).sin(), -0.0])
        .collect();
    for _ in 0..2 {
        let mut samples = original.clone();
        for chunk in samples.chunks_mut(74) {
            runner.process_interleaved(chunk).unwrap();
        }
        assert!(
            samples
                .iter()
                .zip(&original)
                .all(|(a, b)| a.to_bits() == b.to_bits())
        );
        assert_eq!(runner.finish_interleaved(&mut [0.0; 2]).unwrap(), 0);
        runner.reset();
    }
}

#[test]
fn identity_suffix_preserves_validation_counts_and_eof() {
    let graph = denoise_chain(DenoiseConfig::default(), 2);
    let mut runner =
        GraphRunner::compile_from_boundary(&graph, port(4, 0), port(2, 0), 48_000, 2).unwrap();
    let mut samples = vec![-0.0; (MAX_CALL_FRAMES + 1) * 2];
    assert!(runner.process_interleaved(&mut samples[..1]).is_err());
    assert!(runner.process_interleaved(&mut samples).is_err());
    assert!(runner.finish_interleaved(&mut samples[..1]).is_err());
    assert!(runner.finish_interleaved(&mut samples).is_err());

    let samples = &mut samples[..(GRAPH_BLOCK_FRAMES + 1) * 2];
    let last = samples.len() - 1;
    samples[last] = f32::NAN;
    assert!(runner.process_interleaved(samples).is_err());
    assert!(runner.node_process_counts().eq([(2, 0), (3, 0), (4, 0)]));

    samples[last] = f32::MAX;
    runner.process_interleaved(samples).unwrap();
    assert!(
        samples[..last]
            .iter()
            .all(|s| s.to_bits() == (-0.0_f32).to_bits())
    );
    assert_eq!(samples[last], f32::MAX);
    assert!(runner.node_process_counts().eq([(2, 2), (3, 2), (4, 2)]));

    assert_eq!(runner.finish_interleaved(&mut []).unwrap(), 0);
    assert!(runner.process_interleaved(&mut []).is_err());
    let mut drain = [0.75, -0.0];
    assert_eq!(runner.finish_interleaved(&mut drain).unwrap(), 0);
    assert_eq!(drain.map(f32::to_bits), [0.75_f32, -0.0].map(f32::to_bits));
    assert!(runner.node_process_counts().eq([(2, 2), (3, 2), (4, 2)]));

    runner.reset();
    runner.process_interleaved(&mut []).unwrap();
    assert!(runner.node_process_counts().eq([(2, 0), (3, 0), (4, 0)]));
    runner.process_interleaved(&mut drain).unwrap();
    assert!(runner.node_process_counts().eq([(2, 1), (3, 1), (4, 1)]));
}

#[test]
fn wet_zero_bypasses_but_off_hum_and_repair_remain_active() {
    let mut config = DenoiseConfig::default();
    config.hum.enabled = true;
    config.impulse.enabled = true;
    config.mode = DenoiseMode::Stationary;
    config.wet = 0.0;
    let graph = denoise_chain(config, 1);
    let mut runner = GraphRunner::compile(&graph, port(3, 0), 48_000, 2).unwrap();
    assert_eq!(runner.latency_frames(), 0);
    let mut samples = [0.5, -0.25];
    runner.process_interleaved(&mut samples).unwrap();
    assert_eq!(samples, [0.5, -0.25]);

    for repair in [false, true] {
        let mut config = DenoiseConfig::default();
        config.hum.enabled = !repair;
        config.impulse.enabled = repair;
        let graph = denoise_chain(config, 1);
        let runner = GraphRunner::compile(&graph, port(3, 0), 48_000, 2).unwrap();
        assert_eq!(runner.latency_frames() > 0, repair);
        assert!(runner.estimated_work_per_frame() > 4);
    }
}

#[test]
fn denoise_plan_charges_owned_state_once_and_preserves_latency() {
    for (mode, wet, hum, repair, channels) in [
        (DenoiseMode::Off, 1.0, false, false, 1),
        (DenoiseMode::Adaptive, 0.0, true, true, 2),
        (DenoiseMode::Off, 1.0, true, false, 1),
        (DenoiseMode::Off, 1.0, false, true, 2),
        (DenoiseMode::Stationary, 0.5, false, false, 1),
        (DenoiseMode::Adaptive, 1.0, true, true, 2),
    ] {
        let mut config = DenoiseConfig {
            mode,
            fft_size: 256,
            wet,
            ..Default::default()
        };
        config.hum.enabled = hum;
        config.impulse.enabled = repair;
        let extra = if config.is_bypassed() {
            0
        } else {
            BlockDenoiser::estimated_state_bytes(&config, 48_000, channels, GRAPH_BLOCK_FRAMES)
                .unwrap()
        };
        let latency = config.lookahead_frames();
        let graph = denoise_chain(config, 1);
        let plan = GraphRunner::plan(&graph, port(3, 0), None, 48_000, channels).unwrap();
        assert_eq!(
            plan.state_bytes,
            3 * GRAPH_BLOCK_FRAMES * channels * size_of::<f32>() + extra
        );
        assert_eq!(plan.prepare().unwrap().latency_frames(), latency);
    }
}

#[test]
fn denoise_harmonics_control_realtime_work_admission() {
    for (harmonics, wet, enabled, admitted) in [
        (1, 1.0, true, true),
        (32, 1.0, true, false),
        (32, 0.0, true, true),
        (32, 1.0, false, true),
    ] {
        let mut config = DenoiseConfig {
            wet,
            ..Default::default()
        };
        config.hum.enabled = enabled;
        config.hum.harmonics = harmonics;
        let bypassed = config.is_bypassed();
        let graph = denoise_chain(config, 2);
        let plan = GraphRunner::plan(&graph, port(4, 0), None, 48_000, 18);
        if admitted {
            let mut runner = plan.unwrap().prepare().unwrap();
            let mut samples = vec![0.25; GRAPH_BLOCK_FRAMES * 18];
            runner.process_interleaved(&mut samples).unwrap();
            if bypassed {
                assert!(samples.iter().all(|sample| *sample == 0.25));
            }
        } else {
            assert_over_work_budget(plan);
        }
    }
}

#[test]
fn denoise_repair_width_controls_realtime_work_admission() {
    for (max_width, wet, enabled, admitted) in [
        (1, 1.0, true, true),
        (8, 1.0, true, false),
        (8, 0.0, true, true),
        (8, 1.0, false, true),
    ] {
        let mut config = DenoiseConfig {
            wet,
            ..Default::default()
        };
        config.impulse.enabled = enabled;
        config.impulse.max_width = max_width;
        let graph = denoise_chain(config, 6);
        let plan = GraphRunner::plan(&graph, port(8, 0), None, 48_000, 2);
        if admitted {
            plan.unwrap();
        } else {
            assert_over_work_budget(plan);
        }
    }
}

#[test]
fn inactive_restoration_controls_preserve_spectral_work_admission() {
    for (hum, repair, admitted) in [
        (false, false, true),
        (true, false, false),
        (false, true, false),
    ] {
        let mut config = DenoiseConfig {
            mode: DenoiseMode::Stationary,
            ..Default::default()
        };
        config.hum.enabled = hum;
        config.hum.harmonics = 32;
        config.impulse.enabled = repair;
        config.impulse.max_width = 8;
        let graph = denoise_chain(config, 2);
        let plan = GraphRunner::plan(&graph, port(4, 0), None, 48_000, 4);
        if admitted {
            plan.unwrap();
        } else {
            assert_over_work_budget(plan);
        }
    }
}

#[test]
fn denoise_adapter_state_participates_in_memory_admission_before_preparation() {
    const CHANNELS: usize = 32;
    const RATE: u32 = 8000;
    let config = DenoiseConfig {
        mode: DenoiseMode::Stationary,
        fft_size: 8192,
        ..Default::default()
    };
    let extra =
        BlockDenoiser::estimated_state_bytes(&config, RATE, CHANNELS, GRAPH_BLOCK_FRAMES).unwrap();
    let block_bytes = GRAPH_BLOCK_FRAMES * CHANNELS * size_of::<f32>();
    let delay_bytes = config.lookahead_frames() * CHANNELS * size_of::<f32>();
    let base = extra + 3 * block_bytes + GRAPH_BLOCK_FRAMES * CHANNELS * size_of::<f64>();
    let admitted_mixes = (MAX_STATE_BYTES - base) / (block_bytes + delay_bytes);
    assert!((1..60).contains(&admitted_mixes));
    for mixes in [admitted_mixes, admitted_mixes + 1] {
        let mut graph = denoise_chain(config.clone(), mixes + 1);
        // Each mix combines the preceding delayed path with the original
        // source. Its source edge owns another full denoiser delay line.
        for index in 0..mixes {
            let id = index as u64 + 3;
            graph.nodes[index + 2].kind = GraphNodeKind::Mix {
                gains_db: vec![0.0; 2],
                muted: vec![false; 2],
                solo: vec![false; 2],
            };
            graph.edges.push(GraphEdge {
                from: port(1, 0),
                to: port(id, 1),
            });
        }
        let result = GraphRunner::plan(&graph, port(mixes as u64 + 3, 0), None, RATE, CHANNELS);
        if mixes == admitted_mixes {
            assert_eq!(
                result.unwrap().state_bytes,
                base + mixes * (block_bytes + delay_bytes)
            );
        } else {
            assert!(result.err().unwrap().to_string().contains("state budget"));
        }
    }
}

#[test]
fn bypass_preserves_denoise_validation_and_profile_rejection() {
    let graph = denoise_chain(DenoiseConfig::default(), 1);
    assert!(GraphRunner::compile(&graph, port(3, 0), 4_000, 2).is_err());
    let mut config = DenoiseConfig {
        wet: 0.0,
        ..Default::default()
    };
    config.hum.enabled = true;
    config.hum.fundamental_hz = 1000.0;
    config.hum.harmonics = 32;
    let graph = denoise_chain(config, 1);
    assert!(GraphRunner::compile(&graph, port(3, 0), 48_000, 2).is_err());
    let graph = denoise_chain(
        DenoiseConfig {
            mode: DenoiseMode::Profile,
            wet: 0.0,
            ..Default::default()
        },
        1,
    );
    assert!(GraphRunner::compile(&graph, port(3, 0), 48_000, 2).is_err());
}

#[test]
fn disabled_equalizers_use_pass_without_applying_gains() {
    for implementation in [
        EqImplementation::Iir,
        EqImplementation::LinearPhase { taps: 513 },
    ] {
        let graph = chain_graph(
            GraphNodeKind::Equalizer {
                config: EqualizerConfig {
                    enabled: false,
                    preamp_db: 12.0,
                    output_gain_db: 6.0,
                    bands: vec![EqBand {
                        frequency_hz: 96_000.0,
                        ..Default::default()
                    }],
                },
                implementation,
            },
            1,
        );
        let mut runner = GraphRunner::compile(&graph, port(3, 0), 4_000, 2).unwrap();
        assert_eq!(runner.latency_frames(), 0);
        assert_eq!(runner.tail_frames(), 0);
        let mut samples = [0.75, -0.0];
        runner.process_interleaved(&mut samples).unwrap();
        assert_eq!(
            samples.map(f32::to_bits),
            [0.75_f32, -0.0].map(f32::to_bits)
        );
    }
}

#[test]
fn iir_budget_and_pcm_ignore_disabled_and_non_solo_bands() {
    for excluded_by_solo in [false, true] {
        let active = EqBand {
            kind: FilterKind::LowPass,
            stages: 2,
            solo: excluded_by_solo,
            ..Default::default()
        };
        let reference = EqualizerConfig {
            enabled: true,
            preamp_db: 3.0,
            output_gain_db: 2.0,
            bands: vec![active],
        };
        let mut config = reference.clone();
        config.bands.extend((1..MAX_BANDS).map(|_| EqBand {
            enabled: excluded_by_solo,
            solo: !excluded_by_solo,
            kind: FilterKind::LowPass,
            frequency_hz: 96_000.0,
            stages: 4,
            ..Default::default()
        }));
        let graph = chain_graph(
            GraphNodeKind::Equalizer {
                config,
                implementation: EqImplementation::Iir,
            },
            6,
        );
        let mut runner = GraphRunner::compile(&graph, port(8, 0), 48_000, 2).unwrap();
        assert_eq!(runner.estimated_work_per_frame(), 6 * 2 * 2 * 12 + 7 * 2);
        assert_eq!(
            runner.estimated_state_bytes(),
            6 * 2 * 2 * 16 * 3 + 8 * GRAPH_BLOCK_FRAMES * 2 * 4
        );
        let mut expected: Vec<_> = (0..2048).map(|i| (i as f32 * 0.017).sin() * 0.1).collect();
        let mut samples = expected.clone();
        for _ in 0..6 {
            Equalizer::new(&reference, 48_000, 2)
                .unwrap()
                .process(&mut expected)
                .unwrap();
        }
        runner.process_interleaved(&mut samples).unwrap();
        assert_eq!(samples, expected);
    }
}

#[test]
fn identity_iir_bands_still_apply_enabled_gains() {
    let config = EqualizerConfig {
        enabled: true,
        preamp_db: 6.0,
        output_gain_db: 3.0,
        bands: vec![EqBand::default(); MAX_BANDS],
    };
    let graph = chain_graph(
        GraphNodeKind::Equalizer {
            config: config.clone(),
            implementation: EqImplementation::Iir,
        },
        1,
    );
    let mut runner = GraphRunner::compile(&graph, port(3, 0), 48_000, 2).unwrap();
    assert_eq!(runner.estimated_work_per_frame(), 4);
    let mut samples = [0.1, -0.2];
    let mut expected = samples;
    Equalizer::new(&config, 48_000, 2)
        .unwrap()
        .process(&mut expected)
        .unwrap();
    runner.process_interleaved(&mut samples).unwrap();
    assert_eq!(samples, expected);
    assert!(samples[0] > 0.1);
}

#[test]
fn effective_denoise_and_iir_work_still_exceed_the_budget() {
    for kind in [
        GraphNodeKind::Denoise {
            config: DenoiseConfig {
                mode: DenoiseMode::Stationary,
                ..Default::default()
            },
            profile: None,
        },
        GraphNodeKind::Equalizer {
            config: EqualizerConfig {
                enabled: true,
                bands: vec![
                    EqBand {
                        kind: FilterKind::LowPass,
                        stages: 4,
                        ..Default::default()
                    };
                    MAX_BANDS
                ],
                ..Default::default()
            },
            implementation: EqImplementation::Iir,
        },
    ] {
        let graph = chain_graph(kind, 6);
        assert!(GraphRunner::compile(&graph, port(8, 0), 48_000, 2).is_err());
    }
}

fn branch_graph() -> ProcessingGraph {
    ProcessingGraph {
        revision: 0,
        next_id: 6,
        nodes: vec![
            GraphNode {
                id: 1,
                position: [0.0; 2],
                kind: GraphNodeKind::Source,
            },
            GraphNode {
                id: 2,
                position: [0.0; 2],
                kind: GraphNodeKind::Equalizer {
                    config: EqualizerConfig {
                        enabled: true,
                        ..Default::default()
                    },
                    implementation: EqImplementation::LinearPhase { taps: 513 },
                },
            },
            GraphNode {
                id: 3,
                position: [0.0; 2],
                kind: GraphNodeKind::Equalizer {
                    config: EqualizerConfig::default(),
                    implementation: EqImplementation::Iir,
                },
            },
            GraphNode {
                id: 4,
                position: [0.0; 2],
                kind: GraphNodeKind::Mix {
                    gains_db: vec![0.0; 2],
                    muted: vec![false; 2],
                    solo: vec![false; 2],
                },
            },
            GraphNode {
                id: 5,
                position: [0.0; 2],
                kind: GraphNodeKind::Output,
            },
        ],
        edges: [
            (port(1, 0), port(2, 0)),
            (port(1, 0), port(3, 0)),
            (port(2, 0), port(4, 0)),
            (port(3, 0), port(4, 1)),
            (port(4, 0), port(5, 0)),
        ]
        .into_iter()
        .map(|(from, to)| GraphEdge { from, to })
        .collect(),
    }
}
#[test]
fn branches_align_without_limiter_and_fanout_is_shared() {
    let graph = branch_graph();
    let mut runner = GraphRunner::compile(&graph, port(5, 0), 48_000, 2).unwrap();
    let mut input = vec![0.0; 2048 * 2];
    input[0] = 0.9;
    input[1] = -0.7;
    let mut output = Vec::with_capacity(input.len());
    for block in input.chunks(GRAPH_BLOCK_FRAMES * 2) {
        output.extend_from_slice(runner.process_block(block).unwrap());
    }
    let delay = runner.latency_frames();
    assert_eq!(delay, (513 - 1) / 2 + GRAPH_BLOCK_FRAMES);
    assert_eq!(runner.tail_frames(), 513 - 1 + GRAPH_BLOCK_FRAMES);
    assert!((output[delay * 2] - 1.8).abs() < 2e-6);
    assert!((output[delay * 2 + 1] + 1.4).abs() < 2e-6);
    for (index, sample) in output.iter().enumerate() {
        if index / 2 != delay {
            assert!(sample.abs() < 2e-6);
        }
    }
    assert!(runner.node_process_counts().all(|(_, count)| count == 8));
}

#[test]
fn transparent_suffix_preserves_fir_eof_tail_and_reset() {
    let mut graph = chain_graph(
        GraphNodeKind::Equalizer {
            config: EqualizerConfig {
                enabled: true,
                ..Default::default()
            },
            implementation: EqImplementation::LinearPhase { taps: 513 },
        },
        3,
    );
    graph.nodes[2].kind = GraphNodeKind::Equalizer {
        config: EqualizerConfig::default(),
        implementation: EqImplementation::LinearPhase { taps: 513 },
    };
    graph.nodes[3].kind = GraphNodeKind::Denoise {
        config: DenoiseConfig::default(),
        profile: None,
    };
    let mut direct = GraphRunner::compile(&graph, port(2, 0), 48_000, 1).unwrap();
    let mut suffix = GraphRunner::compile(&graph, port(5, 0), 48_000, 1).unwrap();
    assert_eq!(suffix.latency_frames(), direct.latency_frames());
    assert_eq!(suffix.tail_frames(), direct.tail_frames());
    for _ in 0..2 {
        let mut expected: Vec<_> = (0..37).map(|i| (i as f32 * 0.1).sin()).collect();
        let mut actual = expected.clone();
        direct.process_interleaved(&mut expected).unwrap();
        suffix.process_interleaved(&mut actual).unwrap();
        loop {
            let mut left = [0.0; 43];
            let mut right = [0.0; 43];
            let count = direct.finish_interleaved(&mut left).unwrap();
            assert_eq!(suffix.finish_interleaved(&mut right).unwrap(), count);
            if count == 0 {
                break;
            }
            expected.extend_from_slice(&left[..count]);
            actual.extend_from_slice(&right[..count]);
        }
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 37 + suffix.tail_frames());
        direct.reset();
        suffix.reset();
    }
}

#[test]
fn finite_mix_overflow_is_rejected_before_pcm_is_published() {
    let mut graph = branch_graph();
    graph.nodes[1].kind = graph.nodes[2].kind.clone();
    let mut runner = GraphRunner::compile(&graph, port(5, 0), 48_000, 1).unwrap();
    let mut input = [f32::MAX * 0.75];
    let original = input;
    assert!(runner.process_interleaved(&mut input).is_err());
    assert_eq!(input, original);
    runner.reset();
    let mut input = [0.75, -0.75];
    runner.process_interleaved(&mut input).unwrap();
    assert_eq!(input, [1.5, -1.5]);
}
#[test]
fn planning_validates_disabled_controls_outside_the_selected_suffix() {
    let mut graph = branch_graph();
    graph.nodes[1].kind = GraphNodeKind::Equalizer {
        config: EqualizerConfig {
            enabled: false,
            preamp_db: f64::NAN,
            ..Default::default()
        },
        implementation: EqImplementation::Iir,
    };
    // Neither an unrelated preview nor an exact cached cut may hide invalid controls.
    for (target, boundary) in [(port(3, 0), None), (port(5, 0), Some(port(4, 0)))] {
        assert!(GraphRunner::plan(&graph, target, boundary, 48_000, 1).is_err());
    }
}

#[test]
fn preview_uses_only_ancestors_and_cached_boundary_is_exact() {
    let graph = branch_graph();
    let mut preview = GraphRunner::compile(&graph, port(3, 0), 48_000, 1).unwrap();
    assert_eq!(
        preview
            .node_process_counts()
            .map(|(id, _)| id)
            .collect::<Vec<_>>(),
        [1, 3]
    );
    let mut sample = [0.4];
    preview.process_interleaved(&mut sample).unwrap();
    assert_eq!(sample, [0.4]);
    assert!(GraphRunner::compile_from_boundary(&graph, port(5, 0), port(2, 0), 48_000, 1).is_err());
    let mut suffix =
        GraphRunner::compile_from_boundary(&graph, port(5, 0), port(4, 0), 48_000, 1).unwrap();
    suffix.process_interleaved(&mut sample).unwrap();
    assert_eq!(sample, [0.4]);
    assert_eq!(
        suffix
            .node_process_counts()
            .map(|(id, _)| id)
            .collect::<Vec<_>>(),
        [4, 5]
    );
}
#[test]
fn streaming_denoise_is_chunk_independent_and_reset_clears_lookahead() {
    let mut graph = branch_graph();
    graph.nodes[1].kind = GraphNodeKind::Denoise {
        config: DenoiseConfig {
            mode: DenoiseMode::Stationary,
            fft_size: 512,
            ..Default::default()
        },
        profile: None,
    };
    let mut one = GraphRunner::compile(&graph, port(2, 0), 48_000, 1).unwrap();
    let mut split = GraphRunner::compile(&graph, port(2, 0), 48_000, 1).unwrap();
    let mut input: Vec<_> = (0..4096).map(|i| (i as f32 * 0.017).sin() * 0.1).collect();
    let mut other = input.clone();
    one.process_interleaved(&mut input).unwrap();
    for chunk in other.chunks_mut(37) {
        split.process_interleaved(chunk).unwrap();
    }
    assert_eq!(input, other);
    one.reset();
    input.fill(0.0);
    one.process_interleaved(&mut input).unwrap();
    assert!(input.iter().all(|value| value.abs() < 1e-8));
}
#[test]
fn profile_and_unbounded_work_fail_explicitly() {
    let mut graph = branch_graph();
    graph.nodes[1].kind = GraphNodeKind::Denoise {
        config: DenoiseConfig {
            mode: DenoiseMode::Profile,
            ..Default::default()
        },
        profile: None,
    };
    assert!(GraphRunner::compile(&graph, port(2, 0), 48_000, 1).is_err());
    graph.nodes[1].kind = GraphNodeKind::Equalizer {
        config: EqualizerConfig {
            enabled: true,
            ..Default::default()
        },
        implementation: EqImplementation::LinearPhase { taps: 8193 },
    };
    assert!(GraphRunner::compile(&graph, port(2, 0), 768_000, 32).is_err());
}
