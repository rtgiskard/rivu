use super::*;

fn spectral_capacity(processor: &Denoiser) -> usize {
    processor.input.capacity()
        + processor.window.capacity()
        + processor.spectra.capacity()
        + processor.scratch.capacity()
        + processor.overlap.capacity()
        + processor.weights.capacity()
        + processor.power.capacity()
        + processor.smoothed_power.capacity()
        + processor.noise.capacity()
        + processor.local_energy.capacity()
        + processor.minimum.capacity()
        + processor.temporary_minimum.capacity()
        + processor.presence.capacity()
        + processor.previous_power.capacity()
        + processor.previous_clean.capacity()
        + processor.gain.capacity()
        + processor.target_gain.capacity()
}

#[test]
fn bypass_and_time_domain_paths_prepare_only_their_required_state() {
    let mut bypass_config = DenoiseConfig {
        mode: DenoiseMode::Adaptive,
        wet: 0.0,
        ..Default::default()
    };
    bypass_config.hum.enabled = true;
    bypass_config.impulse.enabled = true;
    for config in [DenoiseConfig::default(), bypass_config] {
        let mut processor = Denoiser::new(48_000, 2, config, None).unwrap();
        assert_eq!(spectral_capacity(&processor), 0);
        assert!(processor.forward.is_none() && processor.inverse.is_none());
        assert_eq!(processor.frame.capacity(), 0);
        assert_eq!(processor.hum.capacity(), 0);
        assert!(processor.impulse.is_none());
        assert_eq!(processor.dry.capacity(), 0);
        assert_eq!(processor.lookahead_frames(), 0);
        let input = [-0.0, 0.0, f32::MAX, -f32::MAX];
        let mut output = Vec::new();
        processor
            .process_block(&input, &mut output, &mut || false)
            .unwrap();
        processor.finish(&mut output, &mut || false).unwrap();
        assert_eq!(
            input.map(f32::to_bits).as_slice(),
            output.iter().map(|x| x.to_bits()).collect::<Vec<_>>()
        );
        assert_eq!(
            (processor.input_frames(), processor.output_frames()),
            (2, 2)
        );
        processor.reset();
        assert_eq!(
            (processor.input_frames(), processor.output_frames()),
            (0, 0)
        );
    }
    let config = DenoiseConfig {
        wet: 0.5,
        hum: HumConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let processor = Denoiser::new(48_000, 2, config.clone(), None).unwrap();
    assert_eq!(spectral_capacity(&processor), 0);
    assert!(processor.forward.is_none() && processor.inverse.is_none());
    assert_eq!(processor.frame.len(), 2);
    assert_eq!(
        processor
            .hum
            .iter()
            .map(|notch| notch.state.len())
            .sum::<usize>(),
        2 * config.hum.harmonics
    );
    assert_eq!(processor.dry.capacity(), 0);
    assert_eq!(processor.lookahead_frames(), 0);
    let repair_config = DenoiseConfig {
        impulse: ImpulseConfig {
            enabled: true,
            ..Default::default()
        },
        ..config
    };
    let mut processor = Denoiser::new(48_000, 2, repair_config, None).unwrap();
    assert_eq!(spectral_capacity(&processor), 0);
    let radius = processor.impulse.as_ref().unwrap().radius;
    assert_eq!(processor.lookahead_frames(), radius);
    assert_eq!(processor.dry.capacity(), (radius + 1) * 2);
    let capacity = processor.dry.capacity();
    let mut output = Vec::new();
    processor
        .process_block(&[0.125; 2000], &mut output, &mut || false)
        .unwrap();
    processor.finish(&mut output, &mut || false).unwrap();
    assert_eq!(output.len(), 2000);
    assert!(processor.dry.is_empty());
    assert_eq!(processor.dry.capacity(), capacity);
    assert_eq!(processor.analyzed, 0);
}

#[test]
fn prepared_emission_weights_match_chronological_overlap_add_bitwise() {
    for size in [256, 512, 1024, 2048, 4096, 8192] {
        let hop = size / 4;
        let window = window(size);
        let prepared = emission_weights(&window, hop);
        let mut rolling = vec![0.0_f32; size];
        for frame in 0..8 {
            for (weight, w) in rolling.iter_mut().zip(&window) {
                *weight += w * w;
            }
            if frame >= 2 {
                let offset = if frame == 2 { 0 } else { hop };
                for i in 0..hop {
                    assert_eq!(rolling[i].to_bits(), prepared[offset + i].to_bits());
                }
            }
            rolling.copy_within(hop.., 0);
            rolling[size - hop..].fill(0.0);
        }
    }
}

#[test]
fn spectral_modes_preserve_chunk_independent_output_and_reset() {
    let input = noise(4002, 135, 0.1);
    for mode in [
        DenoiseMode::Stationary,
        DenoiseMode::Profile,
        DenoiseMode::Adaptive,
    ] {
        let config = DenoiseConfig {
            mode,
            fft_size: 256,
            stationary_noise_dbfs: -37.0,
            ..Default::default()
        };
        let captured = (mode == DenoiseMode::Profile)
            .then(|| profile(&noise(1024, 271, 0.03), 48_000, 2, 256));
        let expected = run(config.clone(), 48_000, 2, &input, captured.clone(), 211);
        let mut processor = Denoiser::new(48_000, 2, config, captured).unwrap();
        let initial_noise = processor.noise.clone();
        for _ in 0..2 {
            let mut output = Vec::new();
            for block in input.chunks(74) {
                processor
                    .process_block(block, &mut output, &mut || false)
                    .unwrap();
            }
            processor.finish(&mut output, &mut || false).unwrap();
            assert_eq!(output, expected);
            if mode != DenoiseMode::Adaptive {
                assert_eq!(processor.noise, initial_noise);
            }
            processor.reset();
            assert_eq!(processor.noise, initial_noise);
        }
    }
}

#[test]
fn hum_only_is_immediate_and_matches_the_time_domain_reference() {
    let config = DenoiseConfig {
        wet: 0.25,
        hum: HumConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut processor = Denoiser::new(48_000, 2, config.clone(), None).unwrap();
    let mut reference: Vec<_> = (1..=config.hum.harmonics)
        .map(|harmonic| {
            HumNotch::new(
                48_000,
                2,
                config.hum.fundamental_hz * harmonic as f32,
                config.hum.q,
            )
        })
        .collect();
    let input = noise(2000, 135, 4.0);
    let expected: Vec<_> = input
        .as_chunks::<2>()
        .0
        .iter()
        .flat_map(|frame| {
            frame
                .iter()
                .enumerate()
                .map(|(ch, &dry)| {
                    let mut wet = dry;
                    for notch in &mut reference {
                        wet = notch.process(ch, wet);
                    }
                    (f64::from(dry) * 0.75 + f64::from(wet) * 0.25) as f32
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let mut output = Vec::new();
    for block in input.chunks(74) {
        let before = output.len();
        processor
            .process_block(block, &mut output, &mut || false)
            .unwrap();
        assert_eq!(output.len() - before, block.len());
    }
    assert_eq!(output, expected);
    processor.finish(&mut output, &mut || false).unwrap();
    assert_eq!(output, expected);
    assert_eq!(processor.analyzed, 0);
    processor.reset();
    output.clear();
    processor
        .process_block(&[0.0; 4], &mut output, &mut || false)
        .unwrap();
    assert_eq!(output, [0.0; 4]);
}

#[test]
fn hum_overflow_stops_at_the_last_finite_frame_and_reset_recovers() {
    let config = DenoiseConfig {
        hum: HumConfig {
            enabled: true,
            harmonics: 1,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut processor = Denoiser::new(48_000, 1, config, None).unwrap();
    let mut output = Vec::new();
    assert!(
        processor
            .process_block(&[f32::MAX, -f32::MAX], &mut output, &mut || false)
            .is_err()
    );
    assert_eq!(output.len(), 1);
    assert!(output[0].is_finite());
    assert!(processor.finish(&mut output, &mut || false).is_err());
    assert_eq!(output.len(), 1);
    processor.reset();
    output.clear();
    processor
        .process_block(&[0.0; 2], &mut output, &mut || false)
        .unwrap();
    processor.finish(&mut output, &mut || false).unwrap();
    assert_eq!(output, [0.0; 2]);
}

#[test]
fn partial_wet_convex_blend_does_not_overflow_its_difference() {
    let config = DenoiseConfig {
        wet: 0.5,
        hum: HumConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut processor = Denoiser::new(48_000, 2, config, None).unwrap();
    processor.frame.copy_from_slice(&[f32::MAX, -f32::MAX]);
    let mut output = Vec::new();
    processor
        .emit(0, 1.0, &mut output, Some(&[-f32::MAX, f32::MAX]))
        .unwrap();
    assert_eq!(output, [0.0; 2]);
    assert_eq!(processor.dry.capacity(), 0);
}

#[test]
fn zero_wet_still_requires_a_valid_explicit_profile() {
    let config = DenoiseConfig {
        mode: DenoiseMode::Profile,
        wet: 0.0,
        fft_size: 256,
        ..Default::default()
    };
    assert!(Denoiser::new(48_000, 1, config.clone(), None).is_err());
    let mut captured = NoiseProfile {
        sample_rate: 48_000,
        channels: 1,
        fft_size: 256,
        captured_frames: 1,
        power: vec![0.0; 129],
    };
    captured.power[0] = f32::INFINITY;
    assert!(Denoiser::new(48_000, 1, config.clone(), Some(captured.clone())).is_err());
    captured.power[0] = 0.0;
    let processor = Denoiser::new(48_000, 1, config, Some(captured)).unwrap();
    assert_eq!(spectral_capacity(&processor), 0);
    assert!(processor.forward.is_none() && processor.inverse.is_none());
}

#[test]
fn profile_state_does_not_retain_unbounded_caller_spare_capacity() {
    for capacity in [129, 16 * 129] {
        let mut power = Vec::with_capacity(capacity);
        power.resize(129, 0.25);
        let original = power.as_ptr();
        let profile = NoiseProfile {
            sample_rate: 48_000,
            channels: 1,
            fft_size: 256,
            captured_frames: 1,
            power,
        };
        let config = DenoiseConfig {
            mode: DenoiseMode::Profile,
            fft_size: 256,
            ..Default::default()
        };
        let mut processor = Denoiser::new(48_000, 1, config, Some(profile)).unwrap();
        assert_eq!(processor.noise.capacity(), 129);
        assert_eq!(processor.noise, [0.25; 129]);
        if capacity == 129 {
            assert_eq!(processor.noise.as_ptr(), original);
        }
        processor.reset();
        assert_eq!(processor.noise, [0.25; 129]);
    }
}

#[test]
fn numerical_errors_never_publish_invalid_audio_and_require_reset() {
    for mode in [DenoiseMode::Stationary, DenoiseMode::Adaptive] {
        for amplitude in [1.0e20, f32::MAX] {
            let config = DenoiseConfig {
                mode,
                fft_size: 256,
                ..Default::default()
            };
            let mut processor = Denoiser::new(48_000, 2, config, None).unwrap();
            let mut output = vec![0.125];
            assert!(
                processor
                    .process_block(&vec![amplitude; 512], &mut output, &mut || false)
                    .is_err()
            );
            assert_eq!(output, [0.125]);
            assert!(
                processor
                    .process_block(&[0.0; 2], &mut output, &mut || false)
                    .is_err()
            );
            assert!(processor.finish(&mut output, &mut || false).is_err());
            processor.reset();
            output.clear();
            processor
                .process_block(&[0.0; 14], &mut output, &mut || false)
                .unwrap();
            processor.finish(&mut output, &mut || false).unwrap();
            assert_eq!(output, [0.0; 14]);
            assert_eq!(
                (processor.input_frames(), processor.output_frames()),
                (7, 7)
            );
        }
    }
    let config = DenoiseConfig {
        impulse: ImpulseConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut processor = Denoiser::new(48_000, 1, config, None).unwrap();
    let input: Vec<_> = (0..64)
        .map(|i| if i % 2 == 0 { f32::MAX } else { -f32::MAX })
        .collect();
    let mut output = Vec::new();
    assert!(
        processor
            .process_block(&input, &mut output, &mut || false)
            .is_err()
    );
    assert!(output.iter().all(|sample| sample.is_finite()));
    let published = output.clone();
    assert!(processor.finish(&mut output, &mut || false).is_err());
    assert_eq!(output, published);
    processor.reset();
    output.clear();
    processor
        .process_block(&[0.0; 3], &mut output, &mut || false)
        .unwrap();
    processor.finish(&mut output, &mut || false).unwrap();
    assert_eq!(output, [0.0; 3]);
}

#[test]
fn invalid_input_is_atomic_and_short_tail_overflow_is_reported_at_finish() {
    let config = DenoiseConfig {
        mode: DenoiseMode::Stationary,
        fft_size: 256,
        ..Default::default()
    };
    let mut processor = Denoiser::new(48_000, 2, config, None).unwrap();
    let mut output = vec![0.25];
    assert!(
        processor
            .process_block(&[1.0, 0.0, f32::NAN, 0.0], &mut output, &mut || false)
            .is_err()
    );
    assert_eq!(
        (processor.received, processor.emitted, processor.filled),
        (0, 0, 128)
    );
    assert!(!processor.poisoned);
    assert_eq!(output, [0.25]);
    processor
        .process_block(&[1.0e20; 2], &mut output, &mut || false)
        .unwrap();
    assert!(processor.finish(&mut output, &mut || false).is_err());
    assert_eq!(output, [0.25]);
    assert!(processor.poisoned);
}

#[test]
fn profile_fft_power_and_finish_overflow_cannot_publish_and_reset_recovers() {
    for amplitude in [1.0e20, f32::MAX] {
        let mut capture = ProfileCollector::new(48_000, 1, 256, 512).unwrap();
        assert!(
            capture
                .push_block(&[amplitude; 256], &mut || false)
                .is_err()
        );
        assert!(capture.push_block(&[0.0], &mut || false).is_err());
        capture.reset();
        capture.push_block(&[0.125; 256], &mut || false).unwrap();
        capture.finish().unwrap().validate(48_000, 1, 256).unwrap();
        let mut capture = ProfileCollector::new(48_000, 1, 256, 512).unwrap();
        assert!(
            capture
                .push_block(&[amplitude; 256], &mut || false)
                .is_err()
        );
        assert!(capture.finish().is_err());
    }
    let mut capture = ProfileCollector::new(48_000, 1, 256, 512).unwrap();
    capture.push_block(&[1.0e20], &mut || false).unwrap();
    assert!(capture.finish().is_err());
    let mut capture = ProfileCollector::new(48_000, 1, 256, 512).unwrap();
    assert!(capture.push_block(&[0.0, f32::NAN], &mut || false).is_err());
    assert_eq!((capture.captured_frames, capture.filled), (0, 0));
    assert!(!capture.poisoned);
}

fn noise(frames: usize, seed: u32, amplitude: f32) -> Vec<f32> {
    let mut state = seed;
    (0..frames)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state as f64 / u32::MAX as f64 * 2.0 - 1.0) as f32 * amplitude
        })
        .collect()
}

fn run(
    config: DenoiseConfig,
    rate: u32,
    channels: usize,
    input: &[f32],
    profile: Option<NoiseProfile>,
    block: usize,
) -> Vec<f32> {
    let mut denoiser = Denoiser::new(rate, channels, config, profile).unwrap();
    let mut output = Vec::new();
    for chunk in input.chunks(block * channels) {
        denoiser
            .process_block(chunk, &mut output, &mut || false)
            .unwrap();
    }
    denoiser.finish(&mut output, &mut || false).unwrap();
    assert_eq!(output.len(), input.len());
    assert!(output.iter().all(|x| x.is_finite()));
    output
}

fn energy(input: &[f32]) -> f64 {
    input.iter().map(|x| f64::from(*x).powi(2)).sum()
}

fn profile(input: &[f32], rate: u32, channels: usize, size: usize) -> NoiseProfile {
    let mut capture =
        ProfileCollector::new(rate, channels, size, (input.len() / channels) as u64).unwrap();
    for chunk in input.chunks(713 * channels) {
        capture.push_block(chunk, &mut || false).unwrap();
    }
    capture.finish().unwrap()
}

#[test]
fn missing_or_mismatched_profiles_are_rejected() {
    let config = DenoiseConfig::default();
    let required = DenoiseConfig {
        mode: DenoiseMode::Profile,
        ..config.clone()
    };
    assert!(Denoiser::new(48_000, 2, required.clone(), None).is_err());
    let wrong = profile(&noise(2048, 5, 0.01), 16_000, 1, 2048);
    assert!(Denoiser::new(48_000, 2, required, Some(wrong)).is_err());
}

#[test]
fn unity_stft_preserves_alignment_edges_and_arbitrary_block_boundaries() {
    let config = DenoiseConfig {
        mode: DenoiseMode::Stationary,
        strength: 0.0,
        fft_size: 256,
        ..Default::default()
    };
    for channels in [1, 2, 6, 32] {
        let noise = noise(713 * channels, 12, 0.5);
        for frames in [0, 1, 2, 63, 127, 128, 255, 256, 257, 713] {
            let input = &noise[..frames * channels];
            for rate in [8_000, 44_100, 48_000, 192_000, 384_000] {
                let output = run(config.clone(), rate, channels, input, None, 37);
                for (x, y) in input.iter().zip(&output) {
                    assert!(
                        (x - y).abs() < 2.0e-6,
                        "{rate} Hz, {channels} ch, {frames} frames"
                    );
                }
                assert_eq!(
                    output,
                    run(config.clone(), rate, channels, input, None, 113)
                );
            }
        }
    }
}

#[test]
fn adaptive_preserves_headroom_and_handles_loud_to_silent_transitions() {
    let mut input = vec![16.0; 8192];
    input.extend(vec![0.0; 16_384]);
    for strength in [0.0, f32::MIN_POSITIVE, 1.0] {
        let config = DenoiseConfig {
            mode: DenoiseMode::Adaptive,
            strength,
            fft_size: 8192,
            ..Default::default()
        };
        let output = run(config.clone(), 48_000, 1, &input, None, 4096);
        assert_eq!(output, run(config, 48_000, 1, &input, None, 137));
        if strength <= f32::MIN_POSITIVE {
            for (&actual, &expected) in output.iter().zip(&input) {
                assert!((actual - expected).abs() < 2.0e-5);
            }
        }
    }
}

#[test]
fn stationary_reduces_noise_and_preserves_a_sustained_tone() {
    let rate = 16_000;
    let frames = rate as usize * 2;
    let background = noise(frames, 0x1234, 0.06);
    let clean: Vec<_> = (0..frames)
        .map(|i| 0.3 * (2.0 * PI * 1000.0 * i as f32 / rate as f32).sin())
        .collect();
    let mixed: Vec<_> = clean.iter().zip(&background).map(|(a, b)| a + b).collect();
    let config = DenoiseConfig {
        mode: DenoiseMode::Stationary,
        fft_size: 512,
        stationary_noise_dbfs: 20.0 * (0.06_f32 / 3.0_f32.sqrt()).log10(),
        transient_protection: 0.0,
        attack_ms: 0.0,
        release_ms: 0.0,
        smoothing_bins: 0,
        ..Default::default()
    };
    let suppressed = run(config.clone(), rate, 1, &background, None, 137);
    let output = run(config, rate, 1, &mixed, None, 137);
    assert!(energy(&suppressed[1024..]) < 0.5 * energy(&background[1024..]));
    let input_error: Vec<_> = mixed.iter().zip(&clean).map(|(x, y)| x - y).collect();
    let output_error: Vec<_> = output.iter().zip(&clean).map(|(x, y)| x - y).collect();
    assert!(energy(&output_error[1024..]) < 0.6 * energy(&input_error[1024..]));
    let projection = output
        .iter()
        .zip(&clean)
        .map(|(a, b)| f64::from(a * b))
        .sum::<f64>()
        / energy(&clean);
    assert!((projection - 1.0).abs() < 0.04);
}

#[test]
fn captured_colored_profile_suppresses_noise_without_moving_stereo_image() {
    let rate = 16_000;
    let mut background = noise(32_000, 81, 0.06);
    for i in 1..background.len() {
        background[i] += 0.8 * background[i - 1];
    }
    let captured = profile(&background, rate, 1, 512);
    let config = DenoiseConfig {
        mode: DenoiseMode::Profile,
        fft_size: 512,
        transient_protection: 0.0,
        smoothing_bins: 0,
        attack_ms: 0.0,
        release_ms: 0.0,
        ..Default::default()
    };
    let residual = run(config.clone(), rate, 1, &background, Some(captured), 233);
    assert!(energy(&residual[1024..]) < 0.45 * energy(&background[1024..]));
    let stereo: Vec<_> = background.iter().flat_map(|x| [*x, -*x * 0.37]).collect();
    let captured = profile(&stereo, rate, 2, 512);
    let output = run(config, rate, 2, &stereo, Some(captured), 113);
    for pair in output.as_chunks::<2>().0 {
        assert!((pair[1] + 0.37 * pair[0]).abs() < 1.0e-6);
    }
}

#[test]
fn adaptive_tracks_changing_noise_and_is_not_a_stationary_alias() {
    let rate = 16_000;
    let mut input = noise(96_000, 985, 0.02);
    for x in &mut input[32_000..] {
        *x *= 3.0;
    }
    let adaptive = DenoiseConfig {
        mode: DenoiseMode::Adaptive,
        fft_size: 512,
        transient_protection: 0.0,
        smoothing_bins: 1,
        spectral_gain_floor_db: -30.0,
        attack_ms: 0.0,
        release_ms: 30.0,
        ..Default::default()
    };
    let output = run(adaptive.clone(), rate, 1, &input, None, 231);
    assert!(energy(&output[80_000..]) < 0.45 * energy(&input[80_000..]));
    let fixed = run(
        DenoiseConfig {
            mode: DenoiseMode::Stationary,
            stationary_noise_dbfs: -60.0,
            ..adaptive
        },
        rate,
        1,
        &input,
        None,
        231,
    );
    assert!(energy(&output[80_000..]) < 0.7 * energy(&fixed[80_000..]));
}

fn tone_projection(input: &[f32], rate: u32, hz: f32) -> f64 {
    let mut real = 0.0;
    let mut imag = 0.0;
    for (i, x) in input.iter().enumerate() {
        let phase = 2.0 * std::f64::consts::PI * f64::from(hz) * i as f64 / f64::from(rate);
        real += f64::from(*x) * phase.cos();
        imag += f64::from(*x) * phase.sin();
    }
    (real * real + imag * imag).sqrt() * 2.0 / input.len() as f64
}

#[test]
fn hum_harmonics_are_independent_of_spectral_mode_and_do_not_leak_channels() {
    let rate = 8000;
    let mono: Vec<_> = (0..32_000)
        .map(|i| {
            let t = 2.0 * PI * i as f32 / rate as f32;
            0.2 * (50.0 * t).sin() + 0.1 * (100.0 * t).sin() + 0.2 * (997.0 * t).sin()
        })
        .collect();
    let stereo: Vec<_> = mono.iter().flat_map(|x| [*x, 0.0]).collect();
    let config = DenoiseConfig {
        hum: HumConfig {
            enabled: true,
            harmonics: 2,
            q: 20.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let output = run(config, rate, 2, &stereo, None, 97);
    assert!(output.as_chunks::<2>().0.iter().all(|x| x[1] == 0.0));
    let left: Vec<_> = output.as_chunks::<2>().0.iter().map(|x| x[0]).collect();
    assert!(tone_projection(&left[16_000..], rate, 50.0) < 0.003);
    assert!(tone_projection(&left[16_000..], rate, 100.0) < 0.003);
    assert!((tone_projection(&left[16_000..], rate, 997.0) - 0.2).abs() < 0.003);
}

#[test]
fn impulse_repair_interpolates_short_runs_but_protects_a_sustained_onset() {
    let mut input = vec![0.1; 2000];
    input[5] = 0.9; // First frame with full context at a repair width of three.
    input[800] = -0.7;
    input[801] = -0.8;
    input[802] = -0.6;
    input[1200..].fill(0.4);
    let config = DenoiseConfig {
        impulse: ImpulseConfig {
            enabled: true,
            max_width: 3,
            ..Default::default()
        },
        ..Default::default()
    };
    let output = run(config, 48_000, 1, &input, None, 17);
    assert!((output[5] - 0.1).abs() < 1.0e-6);
    assert!(output[800..803].iter().all(|x| (*x - 0.1).abs() < 1.0e-6));
    assert_eq!(&output[1190..1210], &input[1190..1210]);
    assert_eq!(&output[..5], &input[..5]);
    assert_eq!(&output[1990..], &input[1990..]);
}

#[test]
fn wet_blend_uses_aligned_original_and_reset_removes_all_history() {
    let input = noise(3001, 16, 0.1);
    let full = DenoiseConfig {
        mode: DenoiseMode::Adaptive,
        fft_size: 256,
        hum: HumConfig {
            enabled: true,
            ..Default::default()
        },
        impulse: ImpulseConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let processed = run(full.clone(), 48_000, 1, &input, None, 33);
    let half = run(
        DenoiseConfig {
            wet: 0.5,
            ..full.clone()
        },
        48_000,
        1,
        &input,
        None,
        33,
    );
    for ((dry, wet), mixed) in input.iter().zip(&processed).zip(&half) {
        assert!((*mixed - (*dry + 0.5 * (*wet - *dry))).abs() < 1.0e-7);
    }
    let mut processor = Denoiser::new(48_000, 1, full, None).unwrap();
    let mut first = Vec::new();
    processor
        .process_block(&input, &mut first, &mut || false)
        .unwrap();
    processor.finish(&mut first, &mut || false).unwrap();
    processor.reset();
    let mut second = Vec::new();
    processor
        .process_block(&input, &mut second, &mut || false)
        .unwrap();
    processor.finish(&mut second, &mut || false).unwrap();
    assert_eq!(first, second);
}

#[test]
fn partial_wet_blends_remain_aligned_through_short_multichannel_tails() {
    let channels = 6;
    for mode in [
        DenoiseMode::Off,
        DenoiseMode::Stationary,
        DenoiseMode::Profile,
        DenoiseMode::Adaptive,
    ] {
        for frames in [1, 5, 9, 63, 127, 128, 255, 257, 713] {
            let input = noise(frames * channels, 261, 0.1);
            let config = DenoiseConfig {
                mode,
                fft_size: 256,
                hum: HumConfig {
                    enabled: true,
                    ..Default::default()
                },
                impulse: ImpulseConfig {
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            };
            let captured = (mode == DenoiseMode::Profile)
                .then(|| profile(&vec![0.0; 64 * channels], 48_000, channels, 256));
            let full = run(
                config.clone(),
                48_000,
                channels,
                &input,
                captured.clone(),
                17,
            );
            for wet in [0.25, 0.75] {
                let blended = run(
                    DenoiseConfig {
                        wet,
                        ..config.clone()
                    },
                    48_000,
                    channels,
                    &input,
                    captured.clone(),
                    113,
                );
                for ((dry, processed), mixed) in input.iter().zip(&full).zip(&blended) {
                    assert_eq!(
                        *mixed,
                        (f64::from(*dry) * (1.0 - f64::from(wet))
                            + f64::from(*processed) * f64::from(wet))
                            as f32
                    );
                }
            }
        }
    }
}

#[test]
fn bounded_input_cancellation_empty_profile_and_invalid_frames_are_explicit() {
    let mut processor = Denoiser::new(48_000, 2, DenoiseConfig::default(), None).unwrap();
    let mut output = Vec::new();
    assert!(
        processor
            .process_block(&[0.0], &mut output, &mut || false)
            .is_err()
    );
    assert!(
        processor
            .process_block(&[f32::NAN, 0.0], &mut output, &mut || false)
            .is_err()
    );
    assert!(
        processor
            .process_block(
                &vec![0.0; (MAX_BLOCK_FRAMES + 1) * 2],
                &mut output,
                &mut || false
            )
            .is_err()
    );
    assert!(
        processor
            .process_block(&[0.0, 0.0], &mut output, &mut || true)
            .is_err()
    );
    assert!(processor.finish(&mut output, &mut || false).is_err());
    processor.reset();
    processor.finish(&mut output, &mut || false).unwrap();
    assert!(output.is_empty());
    assert!(ProfileCollector::new(48_000, 1, 256, 0).is_err());
    assert!(
        ProfileCollector::new(48_000, 1, 256, 100)
            .unwrap()
            .finish()
            .is_err()
    );
    let mut capture = ProfileCollector::new(48_000, 1, 256, 3).unwrap();
    assert!(capture.push_block(&[0.0; 4], &mut || false).is_err());
    capture.push_block(&[0.0; 3], &mut || false).unwrap();
    assert_eq!(capture.finish().unwrap().captured_frames, 3);
}

#[test]
fn every_mode_handles_silence_short_clips_and_repair_tail_without_padding() {
    for mode in [
        DenoiseMode::Off,
        DenoiseMode::Stationary,
        DenoiseMode::Profile,
        DenoiseMode::Adaptive,
    ] {
        for frames in [0, 1, 2, 5, 9, 63, 255, 257] {
            let input = vec![0.0; frames * 2];
            let config = DenoiseConfig {
                mode,
                fft_size: 256,
                impulse: ImpulseConfig {
                    enabled: true,
                    ..Default::default()
                },
                hum: HumConfig {
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            };
            let captured =
                (mode == DenoiseMode::Profile).then(|| profile(&[0.0, 0.0], 48_000, 2, 256));
            let output = run(config, 48_000, 2, &input, captured, 1);
            assert!(output.iter().all(|x| *x == 0.0));
        }
    }
}

#[test]
fn adaptive_preserves_sustained_content_after_noise_only_context() {
    let rate = 16_000;
    let mut input = noise(64_000, 76, 0.025);
    let clean: Vec<_> = (0..input.len())
        .map(|i| {
            if i < 16_000 {
                0.0
            } else {
                0.2 * (2.0 * PI * 1000.0 * i as f32 / rate as f32).sin()
            }
        })
        .collect();
    for (sample, tone) in input.iter_mut().zip(&clean) {
        *sample += tone;
    }
    let config = DenoiseConfig {
        mode: DenoiseMode::Adaptive,
        fft_size: 512,
        smoothing_bins: 0,
        ..Default::default()
    };
    let output = run(config, rate, 1, &input, None, 179);
    assert!(energy(&output[4000..12_000]) < 0.5 * energy(&input[4000..12_000]));
    let gain = output[20_000..]
        .iter()
        .zip(&clean[20_000..])
        .map(|(x, y)| f64::from(x * y))
        .sum::<f64>()
        / energy(&clean[20_000..]);
    let noise_ratio = energy(&output[4000..12_000]) / energy(&input[4000..12_000]);
    let late_gain = output[48_000..]
        .iter()
        .zip(&clean[48_000..])
        .map(|(x, y)| f64::from(x * y))
        .sum::<f64>()
        / energy(&clean[48_000..]);
    println!(
        "adaptive preservation: tone_gain={gain:.8}, late_tone_gain={late_gain:.8}, noise_energy_ratio={noise_ratio:.8}"
    );
    assert!((late_gain - 1.0).abs() < 0.08);
    assert!((gain - 1.0).abs() < 0.08);
}

#[test]
fn transient_control_and_attack_are_real_parameters() {
    let mut input = noise(16_000, 587, 0.01);
    for (i, value) in input[8000..8128].iter_mut().enumerate() {
        *value += 0.15 * (2.0 * PI * 0.13 * i as f32).sin();
    }
    let config = DenoiseConfig {
        mode: DenoiseMode::Stationary,
        fft_size: 256,
        stationary_noise_dbfs: -24.0,
        smoothing_bins: 0,
        attack_ms: 0.0,
        release_ms: 0.0,
        transient_protection: 0.0,
        ..Default::default()
    };
    let unprotected = run(config.clone(), 16_000, 1, &input, None, 97);
    let protected = run(
        DenoiseConfig {
            transient_protection: 1.0,
            ..config.clone()
        },
        16_000,
        1,
        &input,
        None,
        97,
    );
    let dry_energy = energy(&input[7970..8170]);
    assert!(energy(&protected[7970..8170]) > energy(&unprotected[7970..8170]));
    assert!(
        (dry_energy - energy(&protected[7970..8170])).abs()
            < (dry_energy - energy(&unprotected[7970..8170])).abs()
    );
    let slow = run(
        DenoiseConfig {
            attack_ms: 1000.0,
            ..config
        },
        16_000,
        1,
        &input,
        None,
        97,
    );
    assert!(energy(&slow[..1000]) > energy(&unprotected[..1000]));
}

#[test]
fn mid_job_cancellation_poisoning_and_profile_reset_are_deterministic() {
    let config = DenoiseConfig {
        mode: DenoiseMode::Adaptive,
        fft_size: 256,
        ..Default::default()
    };
    let mut processor = Denoiser::new(16_000, 1, config, None).unwrap();
    let mut calls = 0;
    let mut output = Vec::new();
    assert!(
        processor
            .process_block(&[0.1; 2048], &mut output, &mut || {
                calls += 1;
                calls > 8
            })
            .is_err()
    );
    assert!(processor.input_frames() < 2048);
    assert!(
        processor
            .process_block(&[0.0], &mut output, &mut || false)
            .is_err()
    );
    processor.reset();
    output.clear();
    processor
        .process_block(&[0.0; 7], &mut output, &mut || false)
        .unwrap();
    processor.finish(&mut output, &mut || false).unwrap();
    assert_eq!(output, vec![0.0; 7]);
    let mut capture = ProfileCollector::new(16_000, 1, 256, 1024).unwrap();
    assert!(capture.push_block(&[0.1; 1024], &mut || true).is_err());
    capture.reset();
    capture.push_block(&[0.02; 1024], &mut || false).unwrap();
    let actual = capture.finish().unwrap();
    let expected = profile(&[0.02; 1024], 16_000, 1, 256);
    assert_eq!(actual.power, expected.power);
}

#[test]
fn adaptive_default_preserves_modulated_harmonics_and_improves_high_snr() {
    // Multi-harmonic, varying-pitch/envelope content starts immediately;
    // unlike the single-tone test there is no supplied noise-only lead-in,
    // and the actual default FFT size and smoothing remain enabled.
    let rate = 16_000;
    let mut phase = 0.0_f32;
    let clean: Vec<_> = (0..64_000)
        .map(|i| {
            let t = i as f32 / rate as f32;
            phase += 2.0 * PI * (143.0 + 12.0 * (2.0 * PI * 1.7 * t).sin()) / rate as f32;
            let envelope = 0.15 + 0.85 * (2.0 * PI * 2.3 * t).sin().powi(2);
            let voice = (1..=16)
                .map(|h| (phase * h as f32).sin() / h as f32)
                .sum::<f32>();
            0.12 * envelope * voice
        })
        .collect();
    let config = DenoiseConfig {
        mode: DenoiseMode::Adaptive,
        ..Default::default()
    };
    let processed_clean = run(config.clone(), rate, 1, &clean, None, 179);
    let clean_error: Vec<_> = processed_clean
        .iter()
        .zip(&clean)
        .map(|(x, y)| x - y)
        .collect();
    let clean_gain = processed_clean
        .iter()
        .zip(&clean)
        .map(|(x, y)| f64::from(x * y))
        .sum::<f64>()
        / energy(&clean);
    let clean_snr = 10.0 * (energy(&clean) / energy(&clean_error)).log10();
    let mut background = noise(clean.len(), 735, 1.0);
    let scale = (energy(&clean) / (10.0_f64.powf(1.5) * energy(&background))).sqrt() as f32;
    for x in &mut background {
        *x *= scale;
    }
    let input: Vec<_> = clean.iter().zip(&background).map(|(x, y)| x + y).collect();
    let output = run(config, rate, 1, &input, None, 179);
    let error: Vec<_> = output.iter().zip(&clean).map(|(x, y)| x - y).collect();
    let snr = 10.0 * (energy(&clean) / energy(&error)).log10();
    let noisy_gain = output
        .iter()
        .zip(&clean)
        .map(|(x, y)| f64::from(x * y))
        .sum::<f64>()
        / energy(&clean);
    println!(
        "adaptive default modulated content: clean_gain={clean_gain:.8}, clean_snr_db={clean_snr:.5}, input_snr_db=15, output_snr_db={snr:.5}, noisy_gain={noisy_gain:.8}"
    );
    assert!((clean_gain - 1.0).abs() < 0.05);
    assert!(clean_snr > 24.0);
    assert!(snr > 15.0);
    assert!((noisy_gain - 1.0).abs() < 0.06);
}
