use super::*;

fn config(kind: FilterKind) -> EqualizerConfig {
    EqualizerConfig {
        enabled: true,
        bands: vec![EqBand {
            kind,
            gain_db: 12.0,
            ..EqBand::default()
        }],
        ..EqualizerConfig::default()
    }
}

fn close(actual: f64, expected: f64, tolerance: f64) {
    assert!(
        (actual - expected).abs() <= tolerance,
        "actual {actual}, expected {expected}, tolerance {tolerance}"
    );
}

// Independent analog prototypes with bilinear prewarping, not evaluation
// of the production digital coefficients. See the cookbook's H(s) forms.
fn prototype_db(band: &EqBand, frequency: f64, sample_rate: u32) -> f64 {
    let u = (PI * frequency / f64::from(sample_rate)).tan()
        / (PI * band.frequency_hz / f64::from(sample_rate)).tan();
    let a = 10.0_f64.powf(band.gain_db / 40.0);
    let one_minus_u2 = 1.0 - u * u;
    let shelf_damping = ((a + a.recip()) * (band.shelf_slope.recip() - 1.0) + 2.0).sqrt();
    let (nr, ni, dr, di) = match band.kind {
        FilterKind::Peak => (one_minus_u2, u * a / band.q, one_minus_u2, u / (a * band.q)),
        FilterKind::LowPass => (1.0, 0.0, one_minus_u2, u / band.q),
        FilterKind::HighPass => (-u * u, 0.0, one_minus_u2, u / band.q),
        FilterKind::BandPass => (0.0, u / band.q, one_minus_u2, u / band.q),
        FilterKind::Notch => (one_minus_u2, 0.0, one_minus_u2, u / band.q),
        FilterKind::LowShelf => (
            a * (a - u * u),
            a * a.sqrt() * u * shelf_damping,
            1.0 - a * u * u,
            a.sqrt() * u * shelf_damping,
        ),
        FilterKind::HighShelf => (
            a * (1.0 - a * u * u),
            a * a.sqrt() * u * shelf_damping,
            a - u * u,
            a.sqrt() * u * shelf_damping,
        ),
    };
    20.0 * (nr.hypot(ni) / dr.hypot(di)).log10() * f64::from(band.stages)
}

#[test]
fn plotted_response_matches_independent_prewarped_prototypes() {
    for kind in crate::equalizer::FILTER_KINDS {
        for gain in [-24.0, 6.0, 24.0] {
            for q in [0.1, 0.707, 20.0] {
                let mut settings = config(kind);
                settings.bands[0].gain_db = gain;
                settings.bands[0].q = q;
                settings.bands[0].shelf_slope = 0.3;
                let eq = Equalizer::new(&settings, 48_000, 1).unwrap();
                for frequency in [20.0, 100.0, 800.0, 1_500.0, 4_000.0, 12_000.0, 23_000.0] {
                    close(
                        eq.response_db(frequency, 0).unwrap(),
                        prototype_db(&settings.bands[0], frequency, 48_000),
                        0.1,
                    );
                }
            }
        }
    }
}

#[test]
fn textbook_center_and_endpoint_responses() {
    let peak = Equalizer::new(&config(FilterKind::Peak), 48_000, 2).unwrap();
    close(peak.response_db(1_000.0, 0).unwrap(), 12.0, 1e-9);
    close(peak.response_db(0.0, 0).unwrap(), 0.0, 1e-9);
    close(peak.response_db(24_000.0, 0).unwrap(), 0.0, 1e-9);
    for (kind, dc, nyquist) in [
        (FilterKind::LowShelf, 12.0, 0.0),
        (FilterKind::HighShelf, 0.0, 12.0),
    ] {
        let eq = Equalizer::new(&config(kind), 48_000, 1).unwrap();
        close(eq.response_db(0.0, 0).unwrap(), dc, 1e-9);
        close(eq.response_db(1_000.0, 0).unwrap(), 6.0, 1e-9);
        close(eq.response_db(24_000.0, 0).unwrap(), nyquist, 1e-9);
    }
    for kind in [FilterKind::LowPass, FilterKind::HighPass] {
        let eq = Equalizer::new(&config(kind), 48_000, 1).unwrap();
        close(eq.response_db(1_000.0, 0).unwrap(), -3.010_299_956_64, 1e-9);
    }
    let bandpass = Equalizer::new(&config(FilterKind::BandPass), 48_000, 1).unwrap();
    close(bandpass.response_db(1_000.0, 0).unwrap(), 0.0, 1e-9);
    let notch = Equalizer::new(&config(FilterKind::Notch), 48_000, 1).unwrap();
    assert!(notch.response_db(1_000.0, 0).unwrap() < -200.0);
}

#[test]
fn boost_cut_pairs_are_inverse() {
    for kind in [
        FilterKind::Peak,
        FilterKind::LowShelf,
        FilterKind::HighShelf,
    ] {
        let mut settings = config(kind);
        let mut inverse = settings.bands[0].clone();
        inverse.gain_db = -inverse.gain_db;
        settings.bands.push(inverse);
        let eq = Equalizer::new(&settings, 48_000, 1).unwrap();
        for frequency in [0.0, 10.0, 100.0, 1_000.0, 8_000.0, 23_900.0] {
            close(eq.response_db(frequency, 0).unwrap(), 0.0, 1e-8);
        }
    }
}

#[test]
fn cascades_multiply_response_not_gain_settings() {
    for kind in [
        FilterKind::LowPass,
        FilterKind::HighPass,
        FilterKind::BandPass,
        FilterKind::Notch,
    ] {
        let mut settings = config(kind);
        let single = Equalizer::new(&settings, 48_000, 1).unwrap();
        settings.bands[0].stages = 4;
        let cascade = Equalizer::new(&settings, 48_000, 1).unwrap();
        close(
            cascade.response_db(2_000.0, 0).unwrap(),
            4.0 * single.response_db(2_000.0, 0).unwrap(),
            1e-9,
        );
    }
}

#[test]
fn measured_sine_gain_matches_response() {
    let frequency = 1_500.0;
    let tone: Vec<f32> = (0..48_000)
        .map(|n| (0.01 * (2.0 * PI * frequency * n as f64 / 48_000.0).sin()) as f32)
        .collect();
    let mut samples = Vec::with_capacity(tone.len());
    for kind in crate::equalizer::FILTER_KINDS {
        let mut eq = Equalizer::new(&config(kind), 48_000, 1).unwrap();
        samples.clone_from(&tone);
        eq.process(&mut samples).unwrap();
        let power: f64 = samples[24_000..]
            .iter()
            .map(|&v| f64::from(v).powi(2))
            .sum::<f64>()
            / 24_000.0;
        let measured = (power * 2.0).sqrt() / 0.01;
        close(measured, eq.response_magnitude(frequency, 0).unwrap(), 1e-6);
        close(
            20.0 * measured.log10(),
            prototype_db(&config(kind).bands[0], frequency, 48_000),
            0.1,
        );
    }
}

#[test]
fn disabled_bypass_is_bit_exact() {
    let mut settings = config(FilterKind::LowPass);
    settings.enabled = false;
    settings.preamp_db = 24.0;
    let mut eq = Equalizer::new(&settings, 48_000, 2).unwrap();
    let bits = [
        0_u32,
        0x8000_0000,
        0x7fc0_0123,
        f32::INFINITY.to_bits(),
        0x3f12_3456,
        0xbf12_3456,
    ];
    let mut samples = bits.map(f32::from_bits);
    eq.process(&mut samples).unwrap();
    assert_eq!(samples.map(f32::to_bits), bits);
    close(eq.response_magnitude(1_000.0, 0).unwrap(), 1.0, 0.0);
}

#[test]
fn selected_channels_and_histories_are_isolated() {
    let mut settings = config(FilterKind::Peak);
    settings.bands[0].channels = ChannelTarget::Selected(vec![1]);
    let mut eq = Equalizer::new(&settings, 48_000, 3).unwrap();
    let mut samples = vec![0.0; 3 * 1_024];
    samples[0] = 0.3;
    samples[1] = 0.2;
    eq.process(&mut samples).unwrap();
    assert_eq!(samples[0], 0.3);
    assert!(
        samples
            .as_chunks::<3>()
            .0
            .iter()
            .skip(1)
            .all(|frame| frame[0] == 0.0)
    );
    assert!(
        samples
            .as_chunks::<3>()
            .0
            .iter()
            .all(|frame| frame[2] == 0.0)
    );
    assert!(
        samples
            .as_chunks::<3>()
            .0
            .iter()
            .skip(1)
            .any(|frame| frame[1] != 0.0)
    );
    close(eq.response_db(1_000.0, 0).unwrap(), 0.0, 0.0);
    close(eq.response_db(1_000.0, 1).unwrap(), 12.0, 1e-9);
}

#[test]
fn maximum_channel_index_is_supported() {
    let mut settings = config(FilterKind::Peak);
    settings.bands[0].channels = ChannelTarget::Selected(vec![63]);
    let mut eq = Equalizer::new(&settings, 48_000, 64).unwrap();
    let mut samples = [0.25; 64];
    eq.process(&mut samples).unwrap();
    assert!(samples[..63].iter().all(|&sample| sample == 0.25));
    assert_ne!(samples[63], 0.25);
}

#[test]
fn solo_ignores_disabled_solo_and_excludes_non_solo() {
    let mut settings = config(FilterKind::Peak);
    let mut solo = settings.bands[0].clone();
    solo.solo = true;
    solo.gain_db = -6.0;
    settings.bands.push(solo);
    let eq = Equalizer::new(&settings, 48_000, 1).unwrap();
    close(eq.response_db(1_000.0, 0).unwrap(), -6.0, 1e-9);
    settings.bands[1].enabled = false;
    let eq = Equalizer::new(&settings, 48_000, 1).unwrap();
    close(eq.response_db(1_000.0, 0).unwrap(), 12.0, 1e-9);
}

#[test]
fn reset_clears_history_and_selects_latest_pending_config() {
    let mut settings = config(FilterKind::LowPass);
    let mut eq = Equalizer::new(&settings, 48_000, 1).unwrap();
    eq.process(&mut [1.0]).unwrap();
    settings.bands[0].frequency_hz = 2_000.0;
    eq.reconfigure(&settings).unwrap();
    settings.bands[0].frequency_hz = 4_000.0;
    eq.reconfigure(&settings).unwrap();
    eq.reset();
    assert!(!eq.is_transitioning());
    let mut silence = [0.0; 1_024];
    eq.process(&mut silence).unwrap();
    assert!(silence.iter().all(|&sample| sample == 0.0));
    let mut fresh = Equalizer::new(&settings, 48_000, 1).unwrap();
    let mut a = [0.0; 1_024];
    a[0] = 1.0;
    let mut b = a;
    eq.process(&mut a).unwrap();
    fresh.process(&mut b).unwrap();
    assert_eq!(a, b);
}

#[test]
fn gain_transition_is_continuous_and_finishes_exactly() {
    let mut settings = EqualizerConfig {
        enabled: true,
        ..EqualizerConfig::default()
    };
    let mut eq = Equalizer::new(&settings, 48_000, 2).unwrap();
    settings.output_gain_db = -12.0;
    eq.reconfigure(&settings).unwrap();
    let mut samples = vec![1.0; 2 * 600];
    eq.process(&mut samples).unwrap();
    assert_eq!(samples[0], 1.0);
    assert_eq!(samples[1], 1.0);
    let target = 10.0_f32.powf(-12.0 / 20.0);
    close(f64::from(samples[2 * 479]), f64::from(target), 1e-7);
    assert!(
        samples
            .as_chunks::<2>()
            .0
            .iter()
            .all(|frame| frame[0] == frame[1])
    );
    assert!(
        samples
            .as_chunks::<2>()
            .0
            .iter()
            .map(|frame| frame[0])
            .collect::<Vec<_>>()
            .windows(2)
            .all(|pair| pair[1] <= pair[0])
    );
    assert!(!eq.is_transitioning());
}

#[test]
fn pending_updates_are_latest_wins_and_bounded() {
    let mut settings = config(FilterKind::Peak);
    let mut eq = Equalizer::new(&settings, 48_000, 1).unwrap();
    for index in 0..100 {
        settings.bands[0].gain_db = -24.0 + index as f64 * 0.4;
        eq.reconfigure(&settings).unwrap();
    }
    close(
        eq.response_db(1_000.0, 0).unwrap(),
        settings.bands[0].gain_db,
        1e-8,
    );
    let mut silence = [0.0; 960];
    eq.process(&mut silence).unwrap();
    assert!(!eq.is_transitioning());
    assert!(eq.pending.is_none());
    assert!(
        eq.banks
            .iter()
            .all(|bank| bank.sections.len() <= MAX_BANDS * MAX_STAGES as usize)
    );
}

#[test]
fn chunk_boundaries_do_not_change_transition_output() {
    for channels in [2, 3, 8, 31] {
        let settings = config(FilterKind::Peak);
        let mut a = Equalizer::new(&settings, 48_000, channels).unwrap();
        let mut b = Equalizer::new(&settings, 48_000, channels).unwrap();
        let mut changed = settings;
        changed.bands[0].frequency_hz = 9_000.0;
        changed.bands[0].gain_db = -24.0;
        changed.bands[0].channels = ChannelTarget::Selected(vec![0]);
        a.reconfigure(&changed).unwrap();
        b.reconfigure(&changed).unwrap();
        let mut whole: Vec<f32> = (0..channels * 2_000)
            .map(|index| (index as f32 * 0.03).sin() * 0.01)
            .collect();
        let mut chunks = whole.clone();
        a.process(&mut whole).unwrap();
        for chunk in chunks.chunks_mut(channels * 37) {
            b.process(chunk).unwrap();
        }
        assert_eq!(whole, chunks);
    }
}

#[test]
fn disabling_eventually_restores_exact_bypass() {
    let mut settings = config(FilterKind::Peak);
    let mut eq = Equalizer::new(&settings, 48_000, 1).unwrap();
    eq.process(&mut [1.0]).unwrap();
    settings.enabled = false;
    eq.reconfigure(&settings).unwrap();
    eq.process(&mut [0.0; 480]).unwrap();
    let mut samples = [-0.0, 0.125, -0.875, f32::MAX];
    let expected = samples.map(f32::to_bits);
    eq.process(&mut samples).unwrap();
    assert_eq!(samples.map(f32::to_bits), expected);
}

#[test]
fn extreme_coefficients_and_impulses_remain_finite() {
    for kind in crate::equalizer::FILTER_KINDS {
        for rate in [8_000, 44_100, 192_000, 768_000] {
            for frequency in [
                1.0,
                (f64::from(rate) * MAX_FREQUENCY_RATE_RATIO).min(96_000.0),
            ] {
                for q in [0.1, 20.0] {
                    for gain_db in [-24.0, 24.0] {
                        let mut settings = config(kind);
                        settings.bands[0].frequency_hz = frequency;
                        settings.bands[0].q = q;
                        settings.bands[0].gain_db = gain_db;
                        settings.bands[0].shelf_slope = 0.1;
                        if matches!(
                            kind,
                            FilterKind::LowPass
                                | FilterKind::HighPass
                                | FilterKind::BandPass
                                | FilterKind::Notch
                        ) {
                            settings.bands[0].stages = MAX_STAGES;
                        }
                        let mut eq = Equalizer::new(&settings, rate, 1).unwrap();
                        let mut impulse = [0.0; 4_096];
                        impulse[0] = 0.001;
                        eq.process(&mut impulse).unwrap();
                        assert!(impulse.iter().all(|sample| sample.is_finite()));
                        for bank in &eq.banks {
                            assert!(bank.states.iter().all(|state| state.is_finite()));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn repeated_extreme_transitions_stay_finite() {
    let mut settings = config(FilterKind::Peak);
    settings.bands = vec![settings.bands[0].clone(); MAX_BANDS];
    let mut eq = Equalizer::new(&settings, 48_000, 2).unwrap();
    for index in 0..32 {
        for (band_index, band) in settings.bands.iter_mut().enumerate() {
            band.frequency_hz = if (index + band_index) % 2 == 0 {
                1.0
            } else {
                23_952.0
            };
            band.q = if index % 2 == 0 { 0.1 } else { 20.0 };
            band.gain_db = if band_index % 2 == 0 { -24.0 } else { 24.0 };
        }
        eq.reconfigure(&settings).unwrap();
        let mut samples = [0.000_001; 128];
        eq.process(&mut samples).unwrap();
        assert!(samples.iter().all(|sample| sample.is_finite()));
    }
}

#[test]
fn invalid_config_is_rejected_transactionally() {
    let settings = config(FilterKind::Peak);
    let mut eq = Equalizer::new(&settings, 48_000, 2).unwrap();
    let mut invalid = settings.clone();
    invalid.bands[0].frequency_hz = 24_000.0;
    assert!(matches!(
        eq.reconfigure(&invalid),
        Err(EqualizerError::FrequencyExceedsRate { .. })
    ));
    assert_eq!(eq.config(), &settings);
    assert!(!eq.is_transitioning());
    assert!(Equalizer::new(&settings, 0, 2).is_err());
    assert!(Equalizer::new(&settings, 48_000, 0).is_err());
    assert!(Equalizer::new(&settings, 48_000, MAX_CHANNELS + 1).is_err());
}

#[test]
fn invalid_audio_and_response_requests_are_explicit() {
    let mut eq = Equalizer::new(&config(FilterKind::Peak), 48_000, 2).unwrap();
    let mut incomplete = [1.0, 2.0, 3.0];
    assert!(matches!(
        eq.process(&mut incomplete),
        Err(EqualizerError::IncompleteFrame { .. })
    ));
    assert_eq!(incomplete, [1.0, 2.0, 3.0]);
    let mut nonfinite = [0.25, f32::NAN];
    assert!(matches!(
        eq.process(&mut nonfinite),
        Err(EqualizerError::NonFiniteInput { sample: 1 })
    ));
    assert_eq!(nonfinite[0], 0.25);
    assert!(eq.response_db(f64::NAN, 0).is_err());
    assert!(eq.response_db(24_001.0, 0).is_err());
    assert!(eq.response_db(1_000.0, 2).is_err());
    let mut values = [7.0, 7.0];
    assert!(
        eq.sample_response(&[1_000.0, f64::NAN], 0, &mut values)
            .is_err()
    );
    assert_eq!(values, [7.0, 7.0]);
    eq.sample_response(&[100.0, 1_000.0], 0, &mut values)
        .unwrap();
    close(values[1], 10.0_f64.powf(12.0 / 20.0), 1e-9);
}

#[test]
fn gains_are_not_clipped() {
    let settings = EqualizerConfig {
        enabled: true,
        preamp_db: 6.0,
        output_gain_db: 6.0,
        ..EqualizerConfig::default()
    };
    let mut eq = Equalizer::new(&settings, 48_000, 1).unwrap();
    let mut audio = [1.0];
    eq.process(&mut audio).unwrap();
    assert!(audio[0] > 3.9);
    close(eq.response_db(1_000.0, 0).unwrap(), 12.0, 1e-9);
}

#[test]
fn dormant_presets_do_not_constrain_bypassed_streams() {
    let mut settings = config(FilterKind::Peak);
    settings.enabled = false;
    settings.bands[0].frequency_hz = 20_000.0;
    settings.bands[0].channels = ChannelTarget::Selected(vec![63]);
    for (rate, channels) in [(8_000, 1), (4_000, 128)] {
        let mut eq = Equalizer::new(&settings, rate, channels).unwrap();
        assert!(eq.is_bypassed());
        let mut audio = vec![0.125; channels * 16];
        let expected = audio.clone();
        eq.process(&mut audio).unwrap();
        assert_eq!(audio, expected);
        let mut db = [99.0; 2];
        settings
            .sample_response_db(rate, channels, 0, &[0.0, 1_000.0], &mut db)
            .unwrap();
        assert_eq!(db, [0.0, 0.0]);
    }
}

#[test]
fn coefficient_only_plot_matches_runtime_without_pcm_history() {
    let mut settings = config(FilterKind::Peak);
    settings.preamp_db = -3.0;
    settings.output_gain_db = 1.0;
    settings.bands[0].channels = ChannelTarget::Selected(vec![1]);
    let eq = Equalizer::new(&settings, 48_000, 2).unwrap();
    let bank = Bank::prepare_response(&settings, 48_000, 2).unwrap();
    assert!(bank.states.is_empty());
    let frequencies = [0.0, 100.0, 1_000.0, 12_000.0, 24_000.0];
    for channel in 0..2 {
        let mut db = [0.0; 5];
        settings
            .sample_response_db(48_000, 2, channel, &frequencies, &mut db)
            .unwrap();
        for (frequency, actual) in frequencies.into_iter().zip(db) {
            close(actual, eq.response_db(frequency, channel).unwrap(), 1e-12);
        }
    }
}

#[test]
fn processing_keeps_prepared_storage_through_pending_fades() {
    let mut settings = config(FilterKind::LowPass);
    let mut eq = Equalizer::new(&settings, 48_000, 8).unwrap();
    settings.bands[0].frequency_hz = 2_000.0;
    eq.reconfigure(&settings).unwrap();
    settings.bands[0].frequency_hz = 4_000.0;
    eq.reconfigure(&settings).unwrap();
    let storage = eq.banks.each_ref().map(|bank| {
        (
            bank.sections.as_ptr(),
            bank.sections.capacity(),
            bank.states.as_ptr(),
            bank.states.capacity(),
        )
    });
    let mut audio = [0.001; 16_384];
    eq.process(&mut audio).unwrap();
    assert!(!eq.is_transitioning());
    assert_eq!(
        storage,
        eq.banks.each_ref().map(|bank| (
            bank.sections.as_ptr(),
            bank.sections.capacity(),
            bank.states.as_ptr(),
            bank.states.capacity()
        ))
    );
}

#[test]
fn channel_vector_kernel_matches_scalar_cascade_exactly() {
    for channels in [1, 2, 3, 4, 7, 8, 16, 31, 32, 63, 64] {
        let mut settings = EqualizerConfig {
            enabled: true,
            preamp_db: -3.0,
            output_gain_db: 1.0,
            ..EqualizerConfig::default()
        };
        for index in 0..8 {
            settings.bands.push(EqBand {
                kind: if index % 2 == 0 {
                    FilterKind::Peak
                } else {
                    FilterKind::Notch
                },
                stages: if index % 2 == 0 { 1 } else { 4 },
                frequency_hz: 80.0 * 1.7_f64.powi(index),
                gain_db: if index % 3 == 0 { 6.0 } else { -3.0 },
                channels: if index % 3 == 0 {
                    ChannelTarget::Selected(
                        (0..channels).filter(|channel| channel % 2 == 0).collect(),
                    )
                } else {
                    ChannelTarget::All
                },
                ..EqBand::default()
            });
        }
        let reference_bank = Bank::prepare_response(&settings, 48_000, channels).unwrap();
        let mut reference_states = vec![State::default(); reference_bank.sections.len() * channels];
        let mut expected: Vec<f32> = (0..channels * 300)
            .map(|sample| (sample as f32 * 0.13).sin() * 0.01)
            .collect();
        let mut actual = expected.clone();
        // Original channel-major cascade, with independent scalar states.
        for frame in expected.chunks_exact_mut(channels) {
            for (channel, sample) in frame.iter_mut().enumerate() {
                let mut output = f64::from(*sample) * reference_bank.preamp;
                for (index, section) in reference_bank.sections.iter().enumerate() {
                    if section.channel_mask & (1_u64 << channel) != 0 {
                        output = reference_states[index * channels + channel]
                            .process(output, section.coefficients);
                    }
                }
                *sample = (output * reference_bank.output_gain) as f32;
            }
        }
        let mut eq = Equalizer::new(&settings, 48_000, channels).unwrap();
        for block in actual.chunks_mut(channels * 41) {
            eq.process(block).unwrap();
        }
        assert_eq!(
            actual, expected,
            "scalar equivalence for {channels} channels"
        );
    }
}

#[test]
fn overflow_stops_publication_and_requires_reset_in_every_kernel() {
    let settings = EqualizerConfig {
        enabled: true,
        preamp_db: 24.0,
        output_gain_db: 24.0,
        ..Default::default()
    };
    for channels in [1, 2, 6] {
        let mut eq = Equalizer::new(&settings, 48_000, channels).unwrap();
        let mut audio = vec![0.0; channels * 3];
        audio[channels] = f32::MAX;
        assert!(
            matches!(eq.process(&mut audio), Err(EqualizerError::NonFiniteOutput { sample }) if sample == channels)
        );
        assert!(audio.iter().all(|sample| sample.is_finite()));
        let mut next = vec![0.25; channels];
        let original = next.clone();
        assert!(eq.process(&mut next).is_err());
        assert_eq!(next, original);
        eq.reset();
        eq.process(&mut next).unwrap();
        let mut fresh = Equalizer::new(&settings, 48_000, channels).unwrap();
        let mut expected = original;
        fresh.process(&mut expected).unwrap();
        assert_eq!(next, expected);
    }
}
