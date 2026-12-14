use super::*;
use rivu_format::config::{AudioVisualizerStyle, Config};
fn accept(radial: &mut RadialRenderer, frame: &AnalysisFrame) {
    radial.update(frame, frame.sample_time);
    radial.animate(frame.sample_time);
}

#[test]
fn appearance_edits_preserve_frozen_levels_and_animation_time() {
    let mut radial = RadialRenderer::new();
    let audio = frame();
    accept(&mut radial, &audio);
    let (displayed, targets, time, sample_time, presentation_time) = {
        let data = radial.data.borrow();
        (
            data.displayed.clone(),
            data.targets.clone(),
            data.time,
            data.last_sample_time,
            data.last_presentation_time,
        )
    };
    radial.configure(&VisualParameters::from(&Config {
        effect_primary_color: "#ff0000".parse().unwrap(),
        radial_bar_width: 0.9,
        reactive_sensitivity: 2.0,
        ..Config::default()
    }));
    {
        let data = radial.data.borrow();
        assert_eq!(data.displayed, displayed);
        assert_eq!(data.targets, targets);
        assert_eq!(data.time, time);
        assert_eq!(data.last_sample_time, sample_time);
        assert_eq!(data.last_presentation_time, presentation_time);
    }
    // A narrow range can clip input. Widening must recover the original
    // peak, not attempt to invert the clipped display value.
    for (range, expected) in [(20.0, 0.0), (100.0, 0.65)] {
        radial.configure(&VisualParameters::from(&Config {
            reactive_db_range: Some(range),
            ..Config::default()
        }));
        let data = radial.data.borrow();
        assert_eq!(data.displayed, vec![expected; 4]);
        assert_eq!(data.time, time);
        assert_eq!(data.last_sample_time, sample_time);
        assert_eq!(data.last_presentation_time, presentation_time);
    }
}

#[test]
fn stop_retires_only_drawing_and_fades_the_painted_opacity() {
    let mut radial = RadialRenderer::new();
    accept(&mut radial, &frame());
    let start = Instant::now();
    radial.stop(start, true);
    assert!(radial.idle_fading(start));
    {
        let data = radial.data.borrow();
        assert_eq!(data.displayed, vec![0.5; 4]);
        assert!(data.targets.is_empty());
        assert!(data.mapping.ranges.is_empty());
        assert!(data.source_generation.is_none());
        assert!(data.last_sample_time.is_none());
        assert!(data.last_presentation_time.is_none());
        // This is the alpha used by the radial paint overlay, not just a timer.
        for (elapsed, expected) in [(0, 1.0), (500, 0.75), (1000, 0.5), (2000, 0.0)] {
            assert_eq!(
                radial_opacity(
                    &data,
                    PlaybackStatus::Stopped,
                    start + Duration::from_millis(elapsed),
                ),
                expected
            );
        }
    }
    assert!(!radial.animate(Duration::from_secs(100)));
    radial.advance_idle_fade(start + Duration::from_secs(1));
    assert!(radial.idle_fading(start + Duration::from_secs(1)));
    // A delayed frame must still wake once to release the expired picture.
    assert!(radial.idle_fading(start + Duration::from_secs(3)));
    radial.advance_idle_fade(start + Duration::from_secs(3));
    assert!(!radial.idle_fading(start + Duration::from_secs(3)));
    assert_eq!(radial.data.borrow().displayed.capacity(), 0);
    radial.begin_idle_fade(start + Duration::from_secs(4));
    assert!(!radial.idle_fading(start + Duration::from_secs(4)));
}

#[test]
fn disabled_fade_resume_hide_and_invalid_signal_discard_retired_drawing() {
    for boundary in 0..5 {
        let mut radial = RadialRenderer::new();
        accept(&mut radial, &frame());
        let start = Instant::now();
        radial.stop(start, boundary != 0);
        match boundary {
            0 => {}
            1 => {
                radial.configure(&VisualParameters::from(&Config::default()));
            }
            2 => radial.retire_idle_fade(),
            3 => {
                radial.set_visible(false);
            }
            _ => {
                let mut invalid = frame();
                invalid.settings = None;
                radial.update(&invalid, invalid.sample_time);
            }
        }
        assert!(!radial.idle_fading(start));
        assert!(radial.data.borrow().displayed.is_empty());
        assert!(!radial.animate(Duration::from_secs(100)));
    }
}

#[test]
fn restored_radial_keeps_picture_only_until_validity_is_known() {
    let mut radial = RadialRenderer::new();
    accept(&mut radial, &frame());
    radial.set_visible(false);
    radial.set_visible(true);
    assert_eq!(radial.data.borrow().displayed, vec![0.5; 4]);
    let mut invalid = frame();
    invalid.settings = None;
    radial.update(&invalid, invalid.sample_time);
    assert!(radial.data.borrow().displayed.is_empty());
    assert!(!radial.animate(Duration::from_secs(100)));
}

#[test]
fn native_ticks_smooth_and_rotate_between_five_hz_inputs() {
    let mut radial = RadialRenderer::new();
    let mut audio = frame();
    let start = audio.sample_time;
    radial.update(&audio, start);
    let initial_rotation = radial.data.borrow().time;
    audio.sample_time += Duration::from_millis(200);
    audio.spectrum_db.fill(-70.0);
    radial.update(&audio, start);
    assert_eq!(radial.data.borrow().displayed, vec![0.5; 4]);
    let capacity = radial.data.borrow().displayed.capacity();
    for tick in 1..=12 {
        let now = start + Duration::from_micros(16_000 * tick);
        let previous = radial.data.borrow().displayed.clone();
        assert!(radial.animate(now));
        let levels = radial.data.borrow().displayed.clone();
        assert!(levels.iter().zip(previous).all(|(next, old)| *next < old));
        assert!(!radial.animate(now));
        assert_eq!(radial.data.borrow().displayed, levels);
        assert_eq!(
            radial.data.borrow().last_sample_time,
            Some(audio.sample_time)
        );
    }
    assert_ne!(radial.data.borrow().time, initial_rotation);
    assert_eq!(radial.data.borrow().displayed.capacity(), capacity);
    audio.spectrum_db.fill(0.0);
    radial.update(&audio, start + Duration::from_millis(192));
    assert!(
        radial
            .data
            .borrow()
            .targets
            .iter()
            .all(|target| *target == 0.0)
    );
}

#[test]
fn invalid_and_hidden_radial_inputs_retire_animation() {
    let mut radial = RadialRenderer::new();
    let mut audio = frame();
    radial.update(&audio, audio.sample_time);
    audio.spectrum_db.clear();
    radial.update(&audio, audio.sample_time);
    assert!(!radial.animate(audio.sample_time + Duration::from_millis(16)));
    assert!(radial.data.borrow().displayed.is_empty());
    let audio = frame();
    radial.update(&audio, audio.sample_time);
    radial.set_visible(false);
    assert!(!radial.animate(audio.sample_time + Duration::from_millis(16)));
}

#[test]
fn radial_discontinuities_initialize_without_old_smoothing() {
    for (rate, millis, generation) in [
        (44_100, 1000, 1), // Rate change
        (48_000, 900, 1),  // Rewind
        (48_000, 1000, 2), // New generation at the same sample time
        (48_000, 1501, 2), // Gap and new generation
    ] {
        let mut radial = RadialRenderer::new();
        let mut audio = frame();
        accept(&mut radial, &audio);
        audio.sample_rate = rate;
        audio.sample_time = Duration::from_millis(millis);
        audio.generation = generation;
        audio.spectrum_db.fill(-70.0);
        radial.update(&audio, audio.sample_time);
        assert_eq!(
            radial.data.borrow().displayed,
            vec![0.0; 4],
            "rate={rate}, millis={millis}, generation={generation}"
        );
        assert!(!radial.animate(audio.sample_time));
    }
}

#[test]
fn slow_radial_publication_does_not_reset_the_displayed_envelope() {
    let mut radial = RadialRenderer::new();
    // -35 dB maps to 0.5 and -70 dB to silence over a 70 dB range.
    radial.configure(&VisualParameters::from(&Config {
        reactive_db_range: Some(70.0),
        ..Config::default()
    }));
    let mut audio = frame();
    accept(&mut radial, &audio);
    audio.sample_time += Duration::from_secs(1);
    audio.spectrum_db.fill(-70.0);
    radial.update(&audio, audio.sample_time);
    assert_eq!(radial.data.borrow().displayed, vec![0.5; 4]);
    assert_eq!(radial.data.borrow().targets, vec![0.0; 4]);
}

fn frame() -> AnalysisFrame {
    AnalysisFrame {
        sample_rate: 48_000,
        sample_time: Duration::from_secs(1),
        spectrum_requested: true,
        frequencies_hz: vec![20.0, 200.0, 2000.0, 20_000.0],
        spectrum_db: vec![-35.0; 4],
        settings: Some(AnalysisSettings::from(&Config::default())),
        generation: 1,
        ..AnalysisFrame::default()
    }
}
// Original per-frame grouping, independent of the cached range builder.
fn reference_levels(frame: &AnalysisFrame, db_range: f32) -> Option<Vec<f32>> {
    if frame.spectrum_db.is_empty() || frame.frequencies_hz.is_empty() {
        return None;
    }
    let count = FANCY_BANDS.min(frame.spectrum_db.len()).max(1);
    let low = 20.0_f32.max(*frame.frequencies_hz.first().unwrap_or(&20.0));
    let high = 20_000.0_f32
        .min(frame.sample_rate as f32 * 0.5)
        .min(*frame.frequencies_hz.last().unwrap_or(&20_000.0));
    if low >= high {
        return None;
    }
    let log_low = low.ln();
    let log_span = high.ln() - log_low;
    Some(
        (0..count)
            .map(|band| {
                let start = (log_low + log_span * band as f32 / count as f32).exp();
                let end = (log_low + log_span * (band + 1) as f32 / count as f32).exp();
                let first = frame.frequencies_hz.partition_point(|hz| *hz < start);
                let last = frame.frequencies_hz.partition_point(|hz| *hz < end);
                let end = last
                    .max(first + usize::from(first < frame.spectrum_db.len()))
                    .min(frame.spectrum_db.len());
                let level = frame.spectrum_db[first.min(end.saturating_sub(1))..end]
                    .iter()
                    .copied()
                    .filter(|level| level.is_finite())
                    .fold(f32::NEG_INFINITY, f32::max);
                ((level + db_range) / db_range).clamp(0.0, 1.0)
            })
            .collect(),
    )
}

#[test]
fn cached_radial_groups_match_original_levels_and_smoothing_at_numeric_edges() {
    for sample_rate in [0, 40, 41, 8_000, 44_100, 48_000, 192_000] {
        let high = (sample_rate as f32 * 0.5).min(20_000.0);
        let mut axes = vec![
            Vec::new(),
            vec![20.0],
            vec![20.0, 21.0],
            vec![20.0, 200.0, 2000.0, 20_000.0],
            vec![f32::NAN, 20.0, 200.0, 2000.0, f32::NAN],
            vec![f32::NEG_INFINITY, -0.0, 20.0, 2000.0, f32::INFINITY],
        ];
        axes.push(
            (0..=256)
                .map(|bin| bin as f32 * sample_rate as f32 / 512.0)
                .collect(),
        );
        if high > 20.0 {
            let mut boundaries = Vec::new();
            for band in 0..=FANCY_BANDS {
                let frequency = (20.0_f32.ln()
                    + (high.ln() - 20.0_f32.ln()) * band as f32 / FANCY_BANDS as f32)
                    .exp();
                boundaries.extend([-1_i32, 0, 1].map(|offset| {
                    f32::from_bits((frequency.to_bits() as i64 + offset as i64) as u32)
                }));
            }
            axes.push(boundaries);
        }
        for frequencies_hz in axes {
            let mut radial = RadialRenderer::new();
            let mut next = frame();
            next.sample_rate = sample_rate;
            next.frequencies_hz = frequencies_hz;
            next.spectrum_db = (0..next.frequencies_hz.len())
                .map(|bin| {
                    [
                        f32::NAN,
                        f32::NEG_INFINITY,
                        -100.0,
                        -35.0,
                        0.0,
                        10.0,
                        f32::INFINITY,
                    ][bin % 7]
                })
                .collect();
            let expected = reference_levels(&next, 70.0);
            accept(&mut radial, &next);
            let first = expected.unwrap_or_default();
            assert_eq!(radial.data.borrow().displayed, first);
            next.sample_time += Duration::from_millis(10);
            next.spectrum_db.fill(-20.0);
            let expected = reference_levels(&next, 70.0);
            accept(&mut radial, &next);
            let displayed = radial.data.borrow().displayed.clone();
            assert_eq!(displayed.len(), first.len());
            for ((actual, display), target) in displayed
                .iter()
                .zip(&first)
                .zip(expected.unwrap_or_default())
            {
                if *display == target {
                    assert_eq!(*actual, target);
                } else {
                    assert!(*actual > display.min(target) && *actual < display.max(target));
                }
            }
        }
    }
}

#[test]
fn oversized_radial_mapping_bounds_retained_storage() {
    let frequencies: Vec<_> = (0..=MAX_RADIAL_AXIS)
        .map(|bin| bin as f32 * 48_000.0 / (MAX_RADIAL_AXIS - 1) as f32)
        .collect();
    let mut mapping = RadialMapping::default();
    mapping.prepare(48_000, 32768, &frequencies).unwrap();
    assert!(mapping.frequencies.is_empty());
    assert_eq!(mapping.ranges.len(), FANCY_BANDS);
}

#[test]
fn duplicate_input_and_display_timestamp_preserve_partial_decay() {
    for oversized in [false, true] {
        let mut radial = RadialRenderer::new();
        let mut audio = frame();
        if oversized {
            audio.frequencies_hz = (0..=MAX_RADIAL_AXIS)
                .map(|bin| bin as f32 * 48_000.0 / (MAX_RADIAL_AXIS - 1) as f32)
                .collect();
            audio.spectrum_db = vec![-35.0; audio.frequencies_hz.len()];
        }
        accept(&mut radial, &audio);
        audio.sample_time += Duration::from_millis(10);
        audio.spectrum_db.fill(-70.0);
        accept(&mut radial, &audio);
        let displayed = radial.data.borrow().displayed.clone();
        assert!(displayed.iter().all(|level| *level > 0.0 && *level < 0.5));
        let rotation = radial.data.borrow().time;
        for _ in 0..10 {
            audio.sequence += 1;
            accept(&mut radial, &audio);
            assert_eq!(radial.data.borrow().displayed, displayed);
            assert_eq!(radial.data.borrow().time, rotation);
        }
        audio.sample_time += Duration::from_millis(10);
        accept(&mut radial, &audio);
        assert!(
            radial
                .data
                .borrow()
                .displayed
                .iter()
                .zip(&displayed)
                .all(|(next, previous)| next < previous)
        );
    }
}

#[test]
fn same_time_can_remap_after_configuration_or_axis_change() {
    let mut radial = RadialRenderer::new();
    let mut audio = frame();
    accept(&mut radial, &audio);
    assert!(radial.configure(&VisualParameters::from(&Config {
        reactive_db_range: Some(50.0),
        ..Config::default()
    })));
    assert_eq!(radial.data.borrow().displayed, vec![0.3; 4]);
    audio.frequencies_hz = vec![20.0, 100.0, 20_000.0];
    audio.spectrum_db = vec![-50.0; 3];
    accept(&mut radial, &audio);
    assert_eq!(radial.data.borrow().displayed, vec![0.0; 3]);
    assert_eq!(
        radial.data.borrow().last_sample_time,
        Some(audio.sample_time)
    );
}

#[test]
fn bar_rotation_is_continuous_across_scaled_phase_wraps() {
    for speed in [0.5, 10.0] {
        for boundary in [TWO_PI, ROTATION_PERIOD, ROTATION_PERIOD * 2.0] {
            let mut radial = RadialRenderer::new();
            radial.configure(&VisualParameters::from(&Config {
                radial_rotation_speed: speed,
                ..Config::default()
            }));
            let crossing = f64::from(boundary) / f64::from(speed);
            let before = Duration::from_secs_f64(crossing - 0.008);
            let after = Duration::from_secs_f64(crossing + 0.008);
            radial.update(&frame(), before);
            let initial = radial.data.borrow().bar_rotation();
            assert!(radial.animate(after));
            let actual = radial.data.borrow().bar_rotation().sin_cos();
            let expected =
                (initial + (after - before).as_secs_f32() * speed * BAR_ROTATION_SCALE).sin_cos();
            assert!((actual.0 - expected.0).abs() < 2e-6);
            assert!((actual.1 - expected.1).abs() < 2e-6);

            // A new source initialized after the boundary must point in
            // the same direction as one animated continuously through it.
            let mut fresh = RadialRenderer::new();
            fresh.configure(&VisualParameters::from(&Config {
                radial_rotation_speed: speed,
                ..Config::default()
            }));
            fresh.update(&frame(), after);
            let initialized = fresh.data.borrow().bar_rotation().sin_cos();
            assert!((actual.0 - initialized.0).abs() < 2e-6);
            assert!((actual.1 - initialized.1).abs() < 2e-6);
        }
    }
}

const RESUMED_SPEED: f32 = 1.25;

/// Rotates at 0.5, switches to `RESUMED_SPEED` at 3 s, then hides or
/// suspends at 4 s. Returns the phase frozen at the pause.
fn pause_after_speed_change(hidden: bool) -> (RadialRenderer, AnalysisFrame, f32) {
    let mut radial = RadialRenderer::new();
    let mut config = Config {
        radial_rotation_speed: 0.5,
        ..Config::default()
    };
    radial.configure(&VisualParameters::from(&config));
    let audio = frame();
    radial.update(&audio, Duration::from_secs(2));
    radial.animate(Duration::from_secs(3));
    config.radial_rotation_speed = RESUMED_SPEED;
    radial.configure(&VisualParameters::from(&config));
    radial.animate(Duration::from_secs(4));
    let frozen_phase = radial.data.borrow().time;
    if hidden {
        radial.set_visible(false);
    } else {
        radial.suspend();
    }
    (radial, audio, frozen_phase)
}

#[test]
fn radial_resume_preserves_phase_after_speed_change() {
    for hidden in [false, true] {
        let (mut radial, mut audio, frozen_phase) = pause_after_speed_change(hidden);
        assert!(!radial.animate(Duration::from_secs(10)));
        if hidden {
            radial.set_visible(true);
        }
        audio.sample_time += Duration::from_secs(1);
        audio.spectrum_db.fill(-70.0);
        radial.update(&audio, Duration::from_secs(20));
        {
            let data = radial.data.borrow();
            assert_eq!(data.time, frozen_phase);
            assert_eq!(data.displayed, vec![0.0; 4]);
        }
        assert!(!radial.animate(Duration::from_secs(20)));
        radial.animate(Duration::from_millis(20_200));
        let expected = (frozen_phase + 0.2 * RESUMED_SPEED).rem_euclid(TWO_PI);
        assert!((radial.data.borrow().time - expected).abs() < 1e-6);
    }
}

#[test]
fn new_radial_source_initializes_phase_instead_of_resuming_history() {
    for hidden in [false, true] {
        let (mut radial, mut audio, _) = pause_after_speed_change(hidden);
        audio.generation += 1;
        audio.spectrum_db.fill(-70.0);
        radial.update(&audio, Duration::from_secs(20));
        if hidden {
            radial.set_visible(true);
            radial.update(&audio, Duration::from_secs(20));
        }
        let expected = (20.0 * RESUMED_SPEED * BAR_ROTATION_SCALE).sin_cos();
        let data = radial.data.borrow();
        let actual = data.bar_rotation().sin_cos();
        assert!((actual.0 - expected.0).abs() < 1e-6);
        assert!((actual.1 - expected.1).abs() < 1e-6);
        assert_eq!(data.displayed, vec![0.0; 4]);
    }
}

#[test]
fn radial_rejects_stale_fft_and_window_configuration() {
    for config in [
        Config {
            analysis_fft_size: 16384,
            ..Config::default()
        },
        Config {
            analysis_window: rivu_format::config::AnalysisWindow::Hann,
            ..Config::default()
        },
        Config {
            visualization_signal: rivu_format::config::VisualizationSignal::Before,
            ..Config::default()
        },
    ] {
        let mut radial = RadialRenderer::new();
        accept(&mut radial, &frame());
        radial.configure(&VisualParameters::from(&config));
        accept(&mut radial, &frame());
        assert!(radial.data.borrow().displayed.is_empty());
        let mut next = frame();
        next.settings = Some(AnalysisSettings::from(&config));
        next.generation = 2;
        accept(&mut radial, &next);
        assert_eq!(radial.data.borrow().displayed, vec![0.5; 4]);
    }
}

#[test]
fn hidden_radial_resumes_directly_from_latest_frame() {
    let mut radial = RadialRenderer::new();
    accept(&mut radial, &frame());
    radial.set_visible(false);
    accept(&mut radial, &frame());
    let mut omitted = frame();
    omitted.spectrum_requested = false;
    omitted.frequencies_hz.clear();
    omitted.spectrum_db.clear();
    omitted.sample_time += Duration::from_secs(1);
    accept(&mut radial, &omitted);
    assert_eq!(radial.data.borrow().displayed, vec![0.5; 4]);
    assert_eq!(radial.data.borrow().mapping.frequencies.capacity(), 0);
    assert_eq!(radial.data.borrow().mapping.ranges.capacity(), 0);
    radial.set_visible(true);
    assert_eq!(radial.data.borrow().displayed, vec![0.5; 4]);
    assert!(radial.data.borrow().targets.is_empty());
    assert_eq!(radial.data.borrow().targets.capacity(), 0);
    assert!(!radial.animate(Duration::from_secs(100)));
    let mut unavailable = frame();
    unavailable.spectrum_db.clear();
    accept(&mut radial, &unavailable);
    assert!(radial.data.borrow().displayed.is_empty());
    let mut latest = frame();
    latest.spectrum_db.fill(-70.0);
    accept(&mut radial, &latest);
    assert_eq!(radial.data.borrow().displayed, vec![0.0; 4]);
}

#[test]
fn omitted_spectrum_still_retires_semantically_invalid_radial_output() {
    for invalidation in 0..4 {
        let mut radial = RadialRenderer::new();
        accept(&mut radial, &frame());
        radial.set_visible(false);
        let mut omitted = frame();
        omitted.spectrum_requested = false;
        omitted.frequencies_hz.clear();
        omitted.spectrum_db.clear();
        match invalidation {
            0 => omitted.generation += 1,
            1 => omitted.sample_rate = 44_100,
            2 => omitted.settings = None,
            _ => omitted.settings.as_mut().unwrap().fft_size *= 2,
        }
        accept(&mut radial, &omitted);
        radial.set_visible(true);
        assert!(radial.data.borrow().displayed.is_empty());
    }
}

#[test]
fn layout_pruning_keeps_shared_radial_output_and_active_working_state() {
    let mut coordinator = crate::StyleCoordinator::new();
    accept(&mut coordinator.radial, &frame());
    coordinator.radial.set_visible(false);
    for style in [
        AudioVisualizerStyle::Bars,
        AudioVisualizerStyle::Rings,
        AudioVisualizerStyle::BarsRings,
    ] {
        coordinator.retain_presentations([AudioVisualizerOptions {
            style,
            reference_lines: false,
            labels: false,
            oscilloscope_overlay_channels: false,
        }]);
        let data = coordinator.radial.data.borrow();
        assert!(!data.visible);
        assert_eq!(data.displayed, vec![0.5; 4]);
        assert!(data.targets.is_empty());
    }
    coordinator.radial.set_visible(true);
    accept(&mut coordinator.radial, &frame());
    let targets = coordinator.radial.data.borrow().targets.clone();
    let presentation_time = coordinator.radial.data.borrow().last_presentation_time;
    coordinator.retain_presentations([AudioVisualizerOptions {
        style: AudioVisualizerStyle::BarsRings,
        reference_lines: false,
        labels: false,
        oscilloscope_overlay_channels: false,
    }]);
    assert_eq!(coordinator.radial.data.borrow().targets, targets);
    assert_eq!(
        coordinator.radial.data.borrow().last_presentation_time,
        presentation_time
    );
    coordinator.retain_presentations([]);
    let data = coordinator.radial.data.borrow();
    assert!(data.visible);
    assert!(data.displayed.is_empty());
    assert!(data.targets.is_empty());
    assert_eq!(data.mapping.frequencies.capacity(), 0);
    assert_eq!(data.mapping.ranges.capacity(), 0);
}

#[test]
fn other_view_overrides_do_not_reset_radial_display() {
    let mut radial = RadialRenderer::new();
    accept(&mut radial, &frame());
    let config = Config {
        spectrum_db_range: Some(40.0),
        spectrogram_db_range: Some(100.0),
        ..Config::default()
    };
    radial.configure(&VisualParameters::from(&config));
    let data = radial.data.borrow();
    assert_eq!(data.displayed, vec![0.5; 4]);
    assert_eq!(data.last_sample_time, Some(Duration::from_secs(1)));
}

#[test]
fn common_range_changes_remap_only_inherited_radial_display() {
    for range_override in [None, Some(70.0)] {
        let mut radial = RadialRenderer::new();
        let mut config = Config {
            reactive_db_range: range_override,
            ..Config::default()
        };
        radial.configure(&VisualParameters::from(&config));
        accept(&mut radial, &frame());
        config.visualization_db_range = 100.0;
        radial.configure(&VisualParameters::from(&config));
        let data = radial.data.borrow();
        assert_eq!(data.last_sample_time, Some(Duration::from_secs(1)));
        let expected = if range_override.is_some() { 0.5 } else { 0.65 };
        assert_eq!(data.displayed, vec![expected; 4]);
    }
}

#[test]
fn radial_override_remaps_frozen_input_without_new_publication() {
    let mut radial = RadialRenderer::new();
    accept(&mut radial, &frame());
    radial.configure(&VisualParameters::from(&Config {
        visualization_db_range: 100.0,
        spectrum_db_range: Some(40.0),
        reactive_db_range: Some(50.0),
        ..Config::default()
    }));
    let data = radial.data.borrow();
    assert_eq!(data.displayed, vec![0.3; 4]);
}
