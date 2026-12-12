use super::super::config::{ChannelTarget, EqBand};
use super::*;

#[test]
fn realized_response_matches_processed_tones_and_reveals_short_kernel_error() {
    // A narrow notch is the representative case where the finite kernel
    // departs from its parametric target, and more taps track it better.
    let config = EqualizerConfig {
        enabled: true,
        bands: vec![EqBand {
            kind: FilterKind::Notch,
            frequency_hz: 1_000.0,
            q: 8.0,
            ..Default::default()
        }],
        ..Default::default()
    };
    let frequencies = [100.0, 900.0, 1_000.0, 4_000.0];
    let mut target = [0.0; 4];
    config
        .sample_response_db(48_000, 1, 0, &frequencies, &mut target)
        .unwrap();
    let depth = |taps| {
        let mut realized = [0.0; 4];
        FirEqualizer::sample_response_db(&config, 48_000, 1, 0, taps, &frequencies, &mut realized)
            .unwrap();
        realized
    };
    let (short, long) = (depth(257), depth(8_193));
    assert!(target[2] < -100.0, "IIR notch is a true null");
    assert!(
        short[2] > -6.0,
        "257 taps cannot resolve a Q=8 notch: {short:?}"
    );
    assert!(long[2] < short[2] - 20.0, "{long:?} vs {short:?}");
    assert!(
        (short[0] - target[0]).abs() < 0.1,
        "passband stays on target"
    );

    // Independent evidence: steady-state tone gain through the processor.
    let taps = 1_025;
    let mut realized = [0.0; 4];
    FirEqualizer::sample_response_db(&config, 48_000, 1, 0, taps, &frequencies, &mut realized)
        .unwrap();
    let mut fir = FirEqualizer::new(&config, 48_000, 1, taps).unwrap();
    for (&frequency, &expected) in frequencies.iter().zip(&realized) {
        fir.reset();
        let frames = fir.tail_frames() + 48_000;
        let mut signal: Vec<f32> = (0..frames)
            .map(|i| (2.0 * PI * frequency * i as f64 / 48_000.0).sin() as f32)
            .collect();
        fir.process_interleaved(&mut signal).unwrap();
        let settled = &signal[fir.tail_frames()..];
        let rms = (settled.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>()
            / settled.len() as f64)
            .sqrt();
        let measured = 20.0 * (rms * 2.0_f64.sqrt()).log10();
        assert!(
            (measured - expected).abs() < 0.1,
            "{frequency} Hz: {measured} vs {expected}"
        );
    }

    let mut disabled = [1.0; 4];
    FirEqualizer::sample_response_db(
        &EqualizerConfig::default(),
        48_000,
        1,
        0,
        taps,
        &frequencies,
        &mut disabled,
    )
    .unwrap();
    assert_eq!(disabled, [0.0; 4]);
}

#[test]
fn kernel_design_refreshes_rate_taps_and_response_between_uses() {
    let mut config = EqualizerConfig {
        enabled: true,
        bands: vec![EqBand {
            gain_db: 9.0,
            frequency_hz: 1_700.0,
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut reused = KernelDesigner::new(48_000, 513);
    // The rate-only and 513 -> 769 changes keep the FFT size unchanged.
    // Later transitions shrink and grow the transform as well.
    for (index, (sample_rate, taps)) in [
        (48_000, 513),
        (96_000, 513),
        (96_000, 769),
        (44_100, 769),
        (44_100, 257),
        (48_000, 513),
    ]
    .into_iter()
    .enumerate()
    {
        config.preamp_db = index as f64 - 3.0;
        config.bands[0].gain_db = if index % 2 == 0 { 9.0 } else { -6.0 };
        reused.prepare(sample_rate, taps);
        let mut fresh = KernelDesigner::new(sample_rate, taps);
        let expected = fresh.design(&config, sample_rate, 1, 0).unwrap();
        assert_eq!(
            reused.design(&config, sample_rate, 1, 0).unwrap(),
            expected,
            "{sample_rate} Hz, {taps} taps"
        );
    }
}

#[test]
fn concurrent_constructors_preserve_independent_audio_and_timing() {
    let render = |sample_rate, taps, gain_db| {
        let config = EqualizerConfig {
            enabled: true,
            bands: vec![EqBand {
                gain_db,
                frequency_hz: 1_700.0,
                channels: ChannelTarget::Selected(vec![0]),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut fir = FirEqualizer::new(&config, sample_rate, 2, taps).unwrap();
        let mut samples: Vec<_> = (0..fir.tail_frames() + 1024)
            .flat_map(|frame| {
                let value = if frame < 1024 {
                    (frame as f32 * 0.071).sin()
                } else {
                    0.0
                };
                [value, -value * 0.25]
            })
            .collect();
        fir.process_interleaved(&mut samples).unwrap();
        (fir.latency_frames(), fir.tail_frames(), samples)
    };
    let cases = [
        (48_000, 513, 6.0),
        (96_000, 513, -9.0),
        (44_100, 769, 12.0),
        (48_000, 1025, -6.0),
    ];
    let expected: Vec<_> = cases
        .iter()
        .map(|&(rate, taps, gain)| render(rate, taps, gain))
        .collect();
    let barrier = std::sync::Barrier::new(cases.len());
    std::thread::scope(|scope| {
        for (&(rate, taps, gain), expected) in cases.iter().zip(&expected) {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                for _ in 0..2 {
                    assert_eq!(&render(rate, taps, gain), expected);
                }
            });
        }
    });
}

#[test]
fn unity_has_exact_declared_delay_and_reset_discards_history() {
    let config = EqualizerConfig {
        enabled: true,
        ..Default::default()
    };
    let mut fir = FirEqualizer::new(&config, 48_000, 2, 513).unwrap();
    let delay = fir.latency_frames();
    // Cross ring wraps with different channel data and leave a partial
    // partition staged when resetting.
    let source = |frame: usize| {
        [
            if frame.is_multiple_of(509) { 0.75 } else { 0.0 },
            if frame.is_multiple_of(257) { -0.5 } else { 0.0 },
        ]
    };
    let mut input: Vec<_> = (0..(8 * PARTITION + 17)).flat_map(source).collect();
    fir.process_interleaved(&mut input).unwrap();
    for (frame, pair) in input.as_chunks::<2>().0.iter().enumerate() {
        let expected = frame.checked_sub(delay).map_or([0.0; 2], source);
        assert!((pair[0] - expected[0]).abs() < 2e-6);
        assert!((pair[1] - expected[1]).abs() < 2e-6);
    }
    fir.reset();
    input.fill(0.0);
    fir.process_interleaved(&mut input).unwrap();
    assert!(input.iter().all(|sample| sample.abs() < 1e-7));
}

#[test]
fn actual_impulse_is_symmetric_and_channel_targeted() {
    let config = EqualizerConfig {
        enabled: true,
        bands: vec![EqBand {
            gain_db: 12.0,
            frequency_hz: 2_000.0,
            channels: ChannelTarget::Selected(vec![0]),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut fir = FirEqualizer::new(&config, 48_000, 2, 2049).unwrap();
    let mut signal = vec![0.0; (fir.tail_frames() + 2) * 2];
    signal[0] = 1.0;
    signal[1] = 1.0;
    fir.process_interleaved(&mut signal).unwrap();
    for index in 0..2049 {
        assert!(
            (signal[(PARTITION + index) * 2] - signal[(PARTITION + 2048 - index) * 2]).abs() < 2e-6
        );
    }
    let frequency = 2_000.0 / 48_000.0;
    let response: Complex<f64> = signal
        .as_chunks::<2>()
        .0
        .iter()
        .enumerate()
        .map(|(index, frame)| {
            Complex::from_polar(f64::from(frame[0]), -2.0 * PI * frequency * index as f64)
        })
        .sum();
    assert!((20.0 * response.norm().log10() - 12.0).abs() < 0.1);
    assert!((signal[fir.latency_frames() * 2 + 1] - 1.0).abs() < 2e-6);
}

fn assert_mono_reference<const CHANNELS: usize>(
    config: &EqualizerConfig,
    channel: usize,
    input: &[f32],
    actual: &[f32],
) {
    assert_eq!(input.len(), actual.len());
    assert!(input.len().is_multiple_of(CHANNELS));
    let mut expected: Vec<_> = input
        .iter()
        .skip(channel)
        .step_by(CHANNELS)
        .copied()
        .collect();
    let mut mono = FirEqualizer::new(config, 48_000, 1, 513).unwrap();
    mono.process_interleaved(&mut expected).unwrap();
    for (frame, sample) in actual.as_chunks::<CHANNELS>().0.iter().zip(expected) {
        assert_eq!(frame[channel], sample);
    }
}
#[test]
fn channel_targets_and_global_solo_match_independent_streams() {
    let selected = EqBand {
        solo: true,
        gain_db: 9.0,
        channels: ChannelTarget::Selected(vec![0, 2]),
        ..Default::default()
    };
    let config = EqualizerConfig {
        enabled: true,
        preamp_db: -3.0,
        bands: vec![
            selected.clone(),
            EqBand {
                gain_db: -12.0,
                ..Default::default()
            },
            EqBand {
                enabled: false,
                solo: true,
                gain_db: 18.0,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let mut multi = FirEqualizer::new(&config, 48_000, 3, 513).unwrap();
    let frames = multi.tail_frames() + 1024;
    let input: Vec<_> = (0..frames)
        .flat_map(|i| {
            let x = if i < 1024 {
                (i as f32 * 0.13).sin()
            } else {
                0.0
            };
            [x, -x * 0.5, x * 0.25]
        })
        .collect();
    let mut actual = input.clone();
    multi.process_interleaved(&mut actual).unwrap();
    for channel in 0..3 {
        let mut independent = config.clone();
        independent.bands = if channel == 1 {
            Vec::new()
        } else {
            vec![EqBand {
                channels: ChannelTarget::All,
                ..selected.clone()
            }]
        };
        assert_mono_reference::<3>(&independent, channel, &input, &actual);
    }
}

#[test]
fn channel_kernel_sharing_ignores_only_kind_irrelevant_controls() {
    for kind in crate::equalizer::FILTER_KINDS {
        let left = EqBand {
            kind,
            gain_db: 6.0,
            channels: ChannelTarget::Selected(vec![0]),
            ..Default::default()
        };
        let mut right = EqBand {
            channels: ChannelTarget::Selected(vec![1]),
            ..left.clone()
        };
        match kind {
            FilterKind::Peak => right.shelf_slope = 0.1,
            FilterKind::LowShelf | FilterKind::HighShelf => right.q = 10.0,
            _ => {
                right.gain_db = -12.0;
                right.shelf_slope = 0.1;
            }
        }
        let config = EqualizerConfig {
            enabled: true,
            bands: vec![left, right],
            ..Default::default()
        };
        let mut stereo = FirEqualizer::new(&config, 48_000, 2, 513).unwrap();
        assert_eq!(stereo.channel_kernels, [0, 0], "{kind:?}");
        let input: Vec<_> = (0..2048)
            .flat_map(|i| [(i as f32 * 0.071).sin(), (i as f32 * 0.029).cos()])
            .collect();
        let mut actual = input.clone();
        stereo.process_interleaved(&mut actual).unwrap();
        for channel in 0..2 {
            let mono_config = EqualizerConfig {
                bands: vec![EqBand {
                    channels: ChannelTarget::All,
                    ..config.bands[channel].clone()
                }],
                ..config.clone()
            };
            assert_mono_reference::<2>(&mono_config, channel, &input, &actual);
        }
        let mut different = config;
        different.bands[1].frequency_hz += 1.0;
        let distinct = FirEqualizer::new(&different, 48_000, 2, 513).unwrap();
        assert_eq!(distinct.channel_kernels, [0, 1], "{kind:?}");
    }
}

#[test]
fn matching_channel_filters_preserve_independent_signals_and_reset() {
    let config = EqualizerConfig {
        enabled: true,
        bands: vec![
            EqBand {
                gain_db: 6.0,
                channels: ChannelTarget::Selected(vec![0, 1]),
                ..Default::default()
            },
            EqBand {
                gain_db: 6.0,
                channels: ChannelTarget::Selected(vec![2]),
                ..Default::default()
            },
            EqBand {
                gain_db: 6.0 + 1e-12,
                channels: ChannelTarget::Selected(vec![3]),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let mut multi = FirEqualizer::new(&config, 48_000, 4, 513).unwrap();
    let frames = multi.tail_frames() + 1024;
    let original: Vec<_> = (0..frames)
        .flat_map(|frame| {
            std::array::from_fn::<_, 4, _>(|channel| {
                if frame < 1024 {
                    (frame as f32 * (0.03 + channel as f32 * 0.017)).sin()
                } else {
                    0.0
                }
            })
        })
        .collect();
    let mut actual = original.clone();
    multi.process_interleaved(&mut actual).unwrap();
    for channel in 0..4 {
        let band = config.bands[if channel < 2 { 0 } else { channel - 1 }].clone();
        let mono_config = EqualizerConfig {
            bands: vec![EqBand {
                channels: ChannelTarget::All,
                ..band
            }],
            ..config.clone()
        };
        assert_mono_reference::<4>(&mono_config, channel, &original, &actual);
    }
    multi.reset();
    let mut silence = vec![0.0; frames * 4];
    multi.process_interleaved(&mut silence).unwrap();
    assert!(silence.iter().all(|sample| *sample == 0.0));
}

#[test]
fn chunk_boundaries_do_not_change_audio_and_errors_are_atomic() {
    let config = EqualizerConfig {
        enabled: true,
        preamp_db: 3.0,
        ..Default::default()
    };
    let mut one = FirEqualizer::new(&config, 48_000, 1, 1025).unwrap();
    let mut many = FirEqualizer::new(&config, 48_000, 1, 1025).unwrap();
    let mut input: Vec<_> = (0..4000).map(|i| (i as f32 * 0.071).sin()).collect();
    let mut split = input.clone();
    one.process_interleaved(&mut input).unwrap();
    for chunk in split.chunks_mut(37) {
        many.process_interleaved(chunk).unwrap();
    }
    assert_eq!(input, split);
    let mut invalid = [1.0, f32::NAN];
    assert!(many.process_interleaved(&mut invalid).is_err());
    assert_eq!(invalid[0], 1.0);
    let mut expected: Vec<_> = (0..2048).map(|i| (i as f32 * 0.037).cos()).collect();
    let mut actual = expected.clone();
    one.process_interleaved(&mut expected).unwrap();
    many.process_interleaved(&mut actual).unwrap();
    assert_eq!(actual, expected);
    assert!(FirEqualizer::new(&config, 48_000, 1, 1024).is_err());
}

#[test]
fn disabled_fir_prepares_no_plans_or_convolution_storage_and_preserves_bits() {
    let mut fir = FirEqualizer::new(&EqualizerConfig::default(), 48_000, 2, 513).unwrap();
    assert!(fir.forward.is_none() && fir.inverse.is_none());
    let capacity = fir.kernels.capacity()
        + fir.histories.capacity()
        + fir.output.capacity()
        + fir.overlap.capacity()
        + fir.sum.capacity()
        + fir.scratch.capacity();
    assert_eq!(capacity, 0);
    assert_eq!((fir.latency_frames(), fir.tail_frames()), (0, 0));
    let mut samples = [
        f32::from_bits(0x7fc0_1234),
        f32::NEG_INFINITY,
        -0.0,
        f32::MAX,
    ];
    let bits = samples.map(f32::to_bits);
    fir.process_interleaved(&mut samples).unwrap();
    assert_eq!(samples.map(f32::to_bits), bits);
}

#[test]
fn finite_fft_and_convolution_overflows_require_reset_without_invalid_publication() {
    for (gain, constant) in [(0.0, true), (48.0, false)] {
        let config = EqualizerConfig {
            enabled: true,
            preamp_db: gain / 2.0,
            output_gain_db: gain / 2.0,
            ..Default::default()
        };
        let mut fir = FirEqualizer::new(&config, 48_000, 1, 513).unwrap();
        let mut input = vec![0.0; PARTITION * 2];
        if constant {
            input.fill(f32::MAX);
        } else {
            input[0] = f32::MAX / 4.0;
        }
        assert!(fir.process_interleaved(&mut input).is_err());
        assert!(input.iter().all(|sample| sample.is_finite()));
        let mut next = [0.25; PARTITION];
        assert!(fir.process_interleaved(&mut next).is_err());
        assert_eq!(next, [0.25; PARTITION]);
        fir.reset();
        let mut fresh = FirEqualizer::new(&config, 48_000, 1, 513).unwrap();
        let mut expected = vec![0.125; 2048];
        let mut actual = expected.clone();
        fir.process_interleaved(&mut actual).unwrap();
        fresh.process_interleaved(&mut expected).unwrap();
        assert_eq!(actual, expected);
        if gain > 0.0 {
            assert!(actual.iter().any(|sample| *sample > 1.0));
        }
    }
}
