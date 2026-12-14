use super::*;
use rivu_format::config::Config;
fn accept(visual: &FractalRenderer, frame: &AnalysisFrame) {
    visual.update(frame, frame.sample_time);
    visual.animate(frame.sample_time);
}

#[test]
fn spectral_waves_freeze_and_discard_old_light_on_source_change() {
    let waves = plot(AudioVisualizerStyle::SpectralWaves);
    let mut audio = frame(100);
    audio.visualizer = VisualizerFrame::default();
    audio.spectrum_requested = true;
    audio.spectrum_db = vec![-20.0; 120];
    accept(&waves, &audio);
    assert!(waves.data.borrow().has_light());
    waves.suspend();
    assert!(!waves.animate(Duration::from_secs(2)));
    assert!(waves.data.borrow().has_light());
    audio.generation += 1;
    audio.rms_left = 0.;
    audio.rms_right = 0.;
    audio.spectrum_db.fill(-140.);
    accept(&waves, &audio);
    assert!(!waves.data.borrow().has_light());
}

#[test]
fn finite_hot_stereo_rms_drives_fractals_instead_of_becoming_silence() {
    for style in [
        AudioVisualizerStyle::FractalBeams,
        AudioVisualizerStyle::FractalFlow,
    ] {
        for rms in [[f32::MAX; 2], [1e20, 0.0]] {
            let visual = plot(style);
            let mut hot = frame(1000);
            [hot.rms_left, hot.rms_right] = rms;
            visual.update(&hot, hot.sample_time);
            assert_eq!(visual.data.borrow().previous_energy, 1.0);
        }
    }
}

#[test]
fn five_hz_inputs_keep_native_motion_without_repeating_onsets() {
    for style in [
        AudioVisualizerStyle::FractalBeams,
        AudioVisualizerStyle::FractalFlow,
    ] {
        let visual = plot(style);
        let reference = plot(style);
        let start = Duration::from_millis(1000);
        let first = frame(1000);
        visual.update(&first, start);
        reference.update(&first, start);
        assert!(
            visual
                .data
                .borrow()
                .segments()
                .iter()
                .any(|s| s.strength > 0.001)
        );
        let mut next = frame(1200);
        next.rms_left = 0.7;
        next.rms_right = 0.7;
        visual.update(&next, start);
        reference.update(&next, start);
        let energy = visual.data.borrow().previous_energy;
        for tick in 1..=12 {
            let now = start + Duration::from_micros(16_000 * tick);
            let before = visual.data.borrow().segments().to_vec();
            assert!(visual.animate(now));
            assert!(reference.animate(now));
            let snapshot = publication(&visual);
            assert_ne!(visual.data.borrow().segments(), before);
            assert_eq!(
                visual.data.borrow().segments(),
                reference.data.borrow().segments()
            );
            assert!(!visual.animate(now));
            assert!(Arc::ptr_eq(&snapshot, &publication(&visual)));
            assert_eq!(visual.data.borrow().last_time, Some(next.sample_time));
            assert_eq!(visual.data.borrow().pending_onset, 0.0);
            assert_eq!(visual.data.borrow().drive.onset, 0.0);
            // A material refresh and repeated accepted payload must neither
            // reset motion nor treat changed payload values as another onset.
            if tick == 4 {
                visual.configure_config(&Config {
                    effect_primary_color: "#ff0000".parse().unwrap(),
                    ..Config::default()
                });
                next.rms_left = 1.0;
                next.rms_right = 1.0;
                visual.update(&next, now);
                assert_eq!(visual.data.borrow().previous_energy, energy);
                assert_eq!(visual.data.borrow().pending_onset, 0.0);
            }
        }
    }
}

#[test]
fn invalid_and_hidden_scenes_cannot_animate_previous_drive() {
    for style in [
        AudioVisualizerStyle::FractalBeams,
        AudioVisualizerStyle::FractalFlow,
    ] {
        for invalid in 0..3 {
            let visual = plot(style);
            let mut audio = frame(1000);
            visual.update(&audio, audio.sample_time);
            match invalid {
                0 => audio.visualizer.demand.band_energy = false,
                1 => audio.settings = None,
                _ => {
                    visual.set_activity(false, false);
                }
            }
            visual.update(&audio, audio.sample_time);
            assert!(!visual.animate(audio.sample_time + Duration::from_millis(16)));
            assert_eq!(visual.data.borrow().gpu_frame.is_some(), invalid != 1);
            assert!(visual.data.borrow().last_time.is_none());
        }
    }
}
use rivu_analysis::{VisualizerDemand, VisualizerFrame};

fn plot(style: AudioVisualizerStyle) -> FractalRenderer {
    let plot = FractalRenderer::new(style);
    plot.configure_config(&Config::default());
    plot
}

fn frame(time: u64) -> AnalysisFrame {
    AnalysisFrame {
        sample_time: Duration::from_millis(time),
        generation: 1,
        sample_rate: 48000,
        settings: Some(AnalysisSettings::from(&Config::default())),
        rms_left: 0.3,
        rms_right: 0.3,
        visualizer: VisualizerFrame {
            demand: VisualizerDemand {
                band_energy: true,
                ..VisualizerDemand::default()
            },
            band_rms: [0.2; 3],
            ..VisualizerFrame::default()
        },
        ..AnalysisFrame::default()
    }
}

fn publication(visual: &FractalRenderer) -> Arc<GpuFrame> {
    Arc::clone(visual.data.borrow().gpu_frame.as_ref().unwrap())
}

fn published_segments(frame: &GpuFrame) -> Vec<([f32; 4], u32)> {
    let gpui::GpuContent::Segments { segments, .. } = frame.content() else {
        panic!("expected fractal segments");
    };
    segments.iter().map(|s| (s.endpoints, s.color)).collect()
}

#[test]
fn response_and_background_refresh_do_not_inject_audio_or_animation() {
    for style in [
        AudioVisualizerStyle::FractalBeams,
        AudioVisualizerStyle::FractalFlow,
    ] {
        for (config, changes_drive) in [
            (
                Config {
                    visualization_background: "#123456".parse().unwrap(),
                    ..Config::default()
                },
                false,
            ),
            (
                Config {
                    reactive_sensitivity: 0.25,
                    ..Config::default()
                },
                true,
            ),
            (
                Config {
                    reactive_db_range: Some(40.0),
                    ..Config::default()
                },
                true,
            ),
        ] {
            let visual = plot(style);
            let reference = plot(style);
            for t in (50..=1000).step_by(50) {
                accept(&visual, &frame(t));
                accept(&reference, &frame(t));
            }
            let before = publication(&visual);
            let geometry = visual.data.borrow().segments().to_vec();
            let drive = visual.data.borrow().drive;
            let previous_energy = visual.data.borrow().previous_energy;
            assert!(visual.configure_config(&config));
            assert!(!visual.configure_config(&config));
            let mut paused = frame(1000);
            paused.sequence += 1;
            paused.visualizer.band_rms = [1.0; 3];
            accept(&visual, &paused);
            assert!(Arc::ptr_eq(&before, &publication(&visual)));
            {
                let data = visual.data.borrow();
                assert_eq!(data.background, config.visualization_background.rgb());
                assert_eq!(data.segments(), geometry);
                assert_eq!(data.last_time, Some(paused.sample_time));
                assert_eq!(data.drive.bands, drive.bands);
                assert_eq!(data.drive.energy, drive.energy);
                assert_eq!(data.drive.onset, drive.onset);
                assert_eq!(data.previous_energy, previous_energy);
            }
            accept(&visual, &frame(1050));
            accept(&reference, &frame(1050));
            let after = publication(&visual);
            assert!(!Arc::ptr_eq(&before, &after));
            assert!(Arc::ptr_eq(before.palette(), after.palette()));
            if changes_drive {
                assert!(visual.data.borrow().drive.energy < reference.data.borrow().drive.energy);
                assert_ne!(
                    visual.data.borrow().segments(),
                    reference.data.borrow().segments()
                );
            } else {
                assert_eq!(
                    visual.data.borrow().segments(),
                    reference.data.borrow().segments()
                );
            }
        }
    }
}

#[test]
fn color_and_bloom_configuration_republishes_material_without_advancing_audio() {
    for style in [
        AudioVisualizerStyle::FractalBeams,
        AudioVisualizerStyle::FractalFlow,
    ] {
        let visual = plot(style);
        for t in (50..=1000).step_by(50) {
            accept(&visual, &frame(t));
        }
        let geometry = visual.data.borrow().segments().to_vec();
        let drive = visual.data.borrow().drive;
        let mut config = Config::default();
        for change in 0..4 {
            let before = publication(&visual);
            match change {
                0 => config.effect_primary_color = "#ff0000".parse().unwrap(),
                1 => config.effect_secondary_color = "#0000ff".parse().unwrap(),
                2 => config.reactive_bloom_intensity = 0.9,
                _ => config.reactive_bloom_intensity = 0.0,
            }
            assert!(visual.configure_config(&config));
            let after = publication(&visual);
            assert!(!Arc::ptr_eq(&before, &after));
            assert!(!Arc::ptr_eq(before.palette(), after.palette()));
            assert_ne!(before.palette().colors(), after.palette().colors());
            assert_eq!(published_segments(&before), published_segments(&after));
            if change >= 2 {
                let gpui::GpuContent::Segments { layers, .. } = after.content() else {
                    panic!("expected fractal segments");
                };
                if config.reactive_bloom_intensity == 0.0 {
                    assert_eq!(layers.len(), 1);
                    assert_eq!(layers[0].width, 1.0);
                    assert_eq!(layers[0].palette_offset, 18);
                    assert!(after.palette().colors()[..18].iter().all(|c| c[3] == 0.0));
                } else {
                    assert_eq!(layers.len(), 3);
                    assert!(after.palette().colors()[0][3] > before.palette().colors()[0][3]);
                }
            }
            assert!(!visual.configure_config(&config));
            accept(&visual, &frame(1000));
            assert!(Arc::ptr_eq(&after, &publication(&visual)));
            let data = visual.data.borrow();
            assert_eq!(data.segments(), geometry);
            assert_eq!(data.last_time, Some(Duration::from_millis(1000)));
            assert_eq!(data.drive.bands, drive.bands);
            assert_eq!(data.drive.energy, drive.energy);
            assert_eq!(data.drive.onset, drive.onset);
        }
    }
}

#[test]
fn paused_material_changes_preserve_geometry_and_resume_without_audio_replay() {
    for style in [
        AudioVisualizerStyle::FractalBeams,
        AudioVisualizerStyle::FractalFlow,
    ] {
        for inactive_tab in [false, true] {
            let visual = plot(style);
            let reference = plot(style);
            for t in (50..=1000).step_by(50) {
                accept(&visual, &frame(t));
                accept(&reference, &frame(t));
            }
            let geometry = visual.data.borrow().segments().to_vec();
            let drawing = published_segments(&publication(&visual));
            assert!(!drawing.is_empty());
            if inactive_tab {
                visual.set_activity(true, false);
            } else {
                visual.suspend();
            }
            reference.suspend();
            let drive = visual.data.borrow().drive;
            let target = visual.data.borrow().target;
            let source = visual.data.borrow().source;
            let previous_energy = visual.data.borrow().previous_energy;
            let mut config = Config::default();
            for change in 0..4 {
                let before = publication(&visual);
                match change {
                    0 => config.effect_primary_color = "#ff0000".parse().unwrap(),
                    1 => config.effect_secondary_color = "#0000ff".parse().unwrap(),
                    2 => config.reactive_bloom_intensity = 0.9,
                    _ => config.reactive_bloom_intensity = 0.0,
                }
                assert!(visual.configure_config(&config));
                let after = publication(&visual);
                assert_ne!(before.palette().colors(), after.palette().colors());
                assert_eq!(after.palette().colors()[0][0..3], [1.0, 0.0, 0.0]);
                if change >= 1 {
                    assert_eq!(after.palette().colors()[6][0..3], [0.0, 0.0, 1.0]);
                }
                if change >= 2 {
                    let expected_alpha = 0.045 * config.reactive_bloom_intensity / 6.0;
                    assert!((after.palette().colors()[0][3] - expected_alpha).abs() < 1e-7);
                }
                let gpui::GpuContent::Segments { layers, .. } = after.content() else {
                    panic!("expected fractal segments");
                };
                assert_eq!(layers.len(), if change == 3 { 1 } else { 3 });
                assert_eq!(layers.last().unwrap().width, 1.0);
                assert_eq!(layers.last().unwrap().palette_offset, 18);
                assert_eq!(published_segments(&after), drawing);
                assert!(!visual.configure_config(&config));
                assert!(!visual.animate(Duration::from_secs(60)));
                let data = visual.data.borrow();
                assert_eq!(data.segments(), geometry);
                assert_eq!(data.last_time, None);
                assert_eq!(data.last_presentation_time, None);
                assert_eq!(data.source, source);
                assert_eq!(data.drive.bands, drive.bands);
                assert_eq!(data.drive.energy, drive.energy);
                assert_eq!(data.drive.onset, 0.0);
                assert_eq!(data.target.bands, target.bands);
                assert_eq!(data.target.energy, target.energy);
                assert_eq!(data.previous_energy, previous_energy);
                assert_eq!(data.pending_onset, 0.0);
                assert!(data.retained);
            }
            if inactive_tab {
                visual.set_activity(true, true);
            }
            let material = publication(&visual);
            let mut resumed = frame(60_000);
            resumed.rms_left = 1.0;
            resumed.rms_right = 1.0;
            resumed.visualizer.band_rms = [1.0; 3];
            visual.update(&resumed, resumed.sample_time);
            reference.update(&resumed, resumed.sample_time);
            assert_eq!(visual.data.borrow().segments(), geometry);
            assert_eq!(visual.data.borrow().pending_onset, 0.0);
            assert_eq!(
                publication(&visual).palette().colors(),
                material.palette().colors()
            );
            assert_eq!(published_segments(&publication(&visual)), drawing);
            assert!(!visual.animate(resumed.sample_time));
            assert!(visual.animate(resumed.sample_time + Duration::from_millis(16)));
            assert!(reference.animate(resumed.sample_time + Duration::from_millis(16)));
            assert_eq!(
                visual.data.borrow().segments(),
                reference.data.borrow().segments()
            );
            assert_eq!(
                publication(&visual).palette().colors(),
                material.palette().colors()
            );
        }
    }
}

#[test]
fn fft_and_window_reset_drop_publication_until_matching_audio_is_accepted() {
    for style in [
        AudioVisualizerStyle::FractalBeams,
        AudioVisualizerStyle::FractalFlow,
    ] {
        for mut config in [
            Config {
                analysis_fft_size: 4096,
                ..Config::default()
            },
            Config {
                analysis_window: rivu_format::config::AnalysisWindow::Hann,
                ..Config::default()
            },
        ] {
            let visual = plot(style);
            accept(&visual, &frame(50));
            let old = publication(&visual);
            config.effect_primary_color = "#ff0000".parse().unwrap();
            assert!(visual.configure_config(&config));
            assert!(visual.data.borrow().gpu_frame.is_none());
            assert!(visual.data.borrow().segments().is_empty());
            accept(&visual, &frame(50));
            assert!(visual.data.borrow().last_time.is_none());
            config.effect_secondary_color = "#0000ff".parse().unwrap();
            assert!(visual.configure_config(&config));
            assert!(visual.data.borrow().gpu_frame.is_none());
            let mut accepted = frame(50);
            accepted.settings = Some(AnalysisSettings::from(&config));
            accept(&visual, &accepted);
            let fresh = plot(style);
            fresh.configure_config(&config);
            accept(&fresh, &accepted);
            assert!(!Arc::ptr_eq(&old, &publication(&visual)));
            assert_eq!(
                visual.data.borrow().segments(),
                fresh.data.borrow().segments()
            );
            assert_eq!(
                published_segments(&publication(&visual)),
                published_segments(&publication(&fresh))
            );
        }
    }
}

#[test]
fn signal_switch_restarts_scene_and_rejects_old_drive() {
    for style in [
        AudioVisualizerStyle::FractalBeams,
        AudioVisualizerStyle::FractalFlow,
    ] {
        let visual = plot(style);
        accept(&visual, &frame(50));
        accept(&visual, &frame(100));
        let config = Config {
            visualization_signal: rivu_format::config::VisualizationSignal::Before,
            ..Config::default()
        };
        visual.configure_config(&config);
        accept(&visual, &frame(150));
        assert_eq!(visual.data.borrow().last_time, None);
        assert!(visual.data.borrow().gpu_frame.is_none());
        let mut selected = frame(200);
        selected.settings.as_mut().unwrap().signal =
            rivu_format::config::VisualizationSignal::Before;
        accept(&visual, &selected);
        let fresh = plot(style);
        fresh.configure_config(&config);
        accept(&fresh, &selected);
        assert_eq!(visual.data.borrow().last_time, Some(selected.sample_time));
        assert_eq!(
            visual.data.borrow().segments(),
            fresh.data.borrow().segments()
        );
    }
}

#[test]
fn pause_and_inactive_tabs_keep_bounded_scenes_and_reanchor_without_onsets() {
    for style in [
        AudioVisualizerStyle::FractalBeams,
        AudioVisualizerStyle::FractalFlow,
    ] {
        for inactive_tab in [false, true] {
            let visual = plot(style);
            let reference = plot(style);
            for t in (50..=1000).step_by(50) {
                accept(&visual, &frame(t));
                accept(&reference, &frame(t));
            }
            let before = visual.data.borrow().segments().to_vec();
            let drawing = publication(&visual);
            let capacity = visual.data.borrow().gpu_segments.capacity();
            for _ in 0..32 {
                if inactive_tab {
                    visual.set_activity(true, false);
                    accept(&visual, &frame(30_000));
                } else {
                    visual.suspend();
                }
                assert!(!visual.animate(Duration::from_secs(60)));
                assert_eq!(visual.data.borrow().segments(), before);
                assert!(visual.data.borrow().scene.is_some());
                assert!(Arc::ptr_eq(&drawing, &publication(&visual)));
                assert_eq!(visual.data.borrow().gpu_segments.capacity(), capacity);
            }
            if inactive_tab {
                visual.set_activity(true, true);
            }
            reference.suspend();
            let mut resumed = frame(60_000);
            resumed.rms_left = 1.0;
            resumed.rms_right = 1.0;
            resumed.visualizer.band_rms = [1.0; 3];
            visual.update(&resumed, resumed.sample_time);
            let mut reference_input = resumed.clone();
            reference_input.sample_time = Duration::from_millis(1050);
            reference.update(&reference_input, reference_input.sample_time);
            assert_eq!(visual.data.borrow().segments(), before);
            assert!(Arc::ptr_eq(&drawing, &publication(&visual)));
            assert_eq!(visual.data.borrow().pending_onset, 0.0);
            assert_eq!(visual.data.borrow().previous_energy, 1.0);
            assert!(!visual.animate(resumed.sample_time));
            assert!(visual.animate(resumed.sample_time + Duration::from_millis(16)));
            assert!(reference.animate(reference_input.sample_time + Duration::from_millis(16)));
            assert_eq!(
                visual.data.borrow().segments(),
                reference.data.borrow().segments()
            );
            assert_ne!(visual.data.borrow().segments(), before);
        }
    }
}

#[test]
fn inactive_scenes_are_destroyed_by_true_boundaries() {
    for style in [
        AudioVisualizerStyle::FractalBeams,
        AudioVisualizerStyle::FractalFlow,
    ] {
        let visual = plot(style);
        accept(&visual, &frame(1000));
        visual.set_activity(true, false);
        let mut gap = frame(2000);
        gap.generation += 1;
        gap.visualizer.demand.band_energy = false;
        accept(&visual, &gap);
        assert!(visual.data.borrow().scene.is_none());
        assert!(visual.data.borrow().gpu_frame.is_none());
        visual.set_activity(true, true);
        gap.visualizer.demand.band_energy = true;
        accept(&visual, &gap);
        visual.set_activity(true, false);
        visual.clear();
        assert!(visual.data.borrow().scene.is_none());
        assert!(visual.data.borrow().gpu_frame.is_none());
    }
}

#[test]
fn slow_publication_without_continuity_change_keeps_the_scene() {
    let visual = plot(AudioVisualizerStyle::FractalFlow);
    let reference = plot(AudioVisualizerStyle::FractalFlow);
    for t in (50..=1000).step_by(50) {
        accept(&visual, &frame(t));
        accept(&reference, &frame(t));
    }
    // A delayed callback caps work at 500 ms, without making a fresh scene.
    accept(&visual, &frame(2000));
    accept(&reference, &frame(1500));
    assert_eq!(
        visual.data.borrow().segments(),
        reference.data.borrow().segments()
    );
}

#[test]
fn paused_publications_do_not_advance_and_silence_extinguishes_light() {
    for style in [
        AudioVisualizerStyle::FractalBeams,
        AudioVisualizerStyle::FractalFlow,
    ] {
        let visual = plot(style);
        for t in (50..=1000).step_by(50) {
            accept(&visual, &frame(t));
        }
        let before = visual.data.borrow().segments().to_vec();
        assert!(before.iter().any(|s| s.strength > 0.05));
        let mut repeated = frame(1000);
        repeated.sequence += 20;
        repeated.visualizer.band_rms = [1.0; 3];
        accept(&visual, &repeated);
        assert_eq!(visual.data.borrow().segments(), &before);
        let mut silence = frame(1000);
        silence.visualizer.band_rms = [0.0; 3];
        silence.rms_left = 0.0;
        silence.rms_right = 0.0;
        for t in (1050..=11000).step_by(50) {
            silence.sample_time = Duration::from_millis(t);
            accept(&visual, &silence);
        }
        assert!(
            visual
                .data
                .borrow()
                .segments()
                .iter()
                .all(|s| s.strength < 0.015)
        );
        let empty = publication(&visual);
        assert!(published_segments(&empty).is_empty());
        let last = silence.sample_time;
        silence.sample_time += Duration::from_millis(50);
        visual.update(&silence, last);
        assert!(!visual.animate(silence.sample_time));
        assert!(Arc::ptr_eq(&empty, &publication(&visual)));

        // Empty-output reuse must not freeze the simulation or suppress
        // the next accepted signal's visible output.
        let loud = frame(11_100);
        visual.update(&loud, silence.sample_time);
        assert!(visual.animate(loud.sample_time));
        assert!(!published_segments(&publication(&visual)).is_empty());
    }
}

#[test]
fn generation_rate_rewind_and_gap_restart_from_fresh_audio_state() {
    for style in [
        AudioVisualizerStyle::FractalBeams,
        AudioVisualizerStyle::FractalFlow,
    ] {
        for discontinuity in 0..5 {
            let visual = plot(style);
            for t in (50..=1000).step_by(50) {
                accept(&visual, &frame(t));
            }
            let old = publication(&visual);
            let mut next = frame(1000);
            match discontinuity {
                0 => next.generation += 1,
                1 => next.sample_rate = 44100,
                2 => {
                    next.sample_time = Duration::from_millis(1050);
                    next.generation += 1;
                }
                3 => next.sample_time = Duration::from_millis(950),
                _ => {
                    next.sample_time = Duration::from_millis(1550);
                    next.generation += 1;
                }
            }
            if discontinuity < 3 {
                let mut undemanded = next.clone();
                undemanded.visualizer.demand.band_energy = false;
                accept(&visual, &undemanded);
                assert!(visual.data.borrow().gpu_frame.is_none());
                assert!(visual.data.borrow().segments().is_empty());
                // Material changes cannot resurrect a reset scene before audio arrives.
                visual.configure_config(&Config {
                    reactive_bloom_intensity: 0.9,
                    ..Config::default()
                });
                assert!(visual.data.borrow().gpu_frame.is_none());
                visual.configure_config(&Config::default());
            }
            accept(&visual, &next);
            let fresh = plot(style);
            accept(&fresh, &next);
            assert!(!Arc::ptr_eq(&old, &publication(&visual)));
            assert_eq!(
                visual.data.borrow().segments(),
                fresh.data.borrow().segments()
            );
            assert_eq!(
                published_segments(&publication(&visual)),
                published_segments(&publication(&fresh))
            );
        }
    }
}

#[test]
fn reactivation_rejects_audio_from_stale_fft_configuration() {
    for style in [
        AudioVisualizerStyle::FractalBeams,
        AudioVisualizerStyle::FractalFlow,
    ] {
        let visual = plot(style);
        accept(&visual, &frame(1050));
        assert!(visual.data.borrow().gpu_frame.is_some());
        visual.set_activity(false, false);
        accept(&visual, &frame(1100));
        assert!(visual.data.borrow().last_time.is_none());
        visual.set_activity(true, true);
        visual.configure_config(&Config {
            default_visualizer_style: style,
            analysis_fft_size: 4096,
            ..Config::default()
        });
        accept(&visual, &frame(1150));
        assert!(visual.data.borrow().last_time.is_none());
    }
}

#[test]
fn concurrent_scenes_ignore_global_style_and_hiding_one_preserves_the_other() {
    let beams = plot(AudioVisualizerStyle::FractalBeams);
    let flow = plot(AudioVisualizerStyle::FractalFlow);
    let mut audio = frame(50);
    audio.visualizer.demand.stereo_density = true;
    audio.visualizer.demand.spatial_spectrum = true;
    for t in (50..=1000).step_by(50) {
        audio.sample_time = Duration::from_millis(t);
        accept(&beams, &audio);
        accept(&flow, &audio);
    }
    let beams_before = beams.data.borrow().segments().to_vec();
    let flow_before = flow.data.borrow().segments().to_vec();
    assert!(beams_before.iter().any(|s| s.strength > 0.05));
    assert!(flow_before.iter().any(|s| s.strength > 0.05));
    assert_ne!(beams_before, flow_before);
    let config = Config {
        default_visualizer_style: AudioVisualizerStyle::StereoDensity,
        ..Config::default()
    };
    assert!(!beams.configure_config(&config));
    assert!(!flow.configure_config(&config));
    assert_eq!(beams.data.borrow().segments(), &beams_before);
    assert_eq!(flow.data.borrow().segments(), &flow_before);
    beams.set_activity(false, false);
    assert!(beams.data.borrow().scene.is_none());
    assert_eq!(flow.data.borrow().segments(), &flow_before);
    audio.sample_time += Duration::from_millis(50);
    accept(&beams, &audio);
    accept(&flow, &audio);
    assert!(beams.data.borrow().scene.is_none());
    assert_ne!(flow.data.borrow().segments(), &flow_before);
    beams.set_activity(true, true);
    accept(&beams, &audio);
    let fresh = plot(AudioVisualizerStyle::FractalBeams);
    accept(&fresh, &audio);
    assert_eq!(
        beams.data.borrow().segments(),
        fresh.data.borrow().segments()
    );
}

#[test]
fn restored_scene_holds_frame_until_fresh_material_is_drawable() {
    for style in [
        AudioVisualizerStyle::FractalBeams,
        AudioVisualizerStyle::FractalFlow,
    ] {
        let visual = plot(style);
        accept(&visual, &frame(50));
        let retained = publication(&visual);
        visual.set_activity(false, false);
        visual.set_activity(true, true);
        visual.data.borrow_mut().bloom = f32::NAN;
        accept(&visual, &frame(100));
        assert!(Arc::ptr_eq(&retained, &publication(&visual)));
        assert!(visual.data.borrow().gpu_error_reported);
        visual.data.borrow_mut().bloom = 0.5;
        assert!(visual.animate(Duration::from_millis(116)));
        assert!(!Arc::ptr_eq(&retained, &publication(&visual)));
        assert!(!visual.data.borrow().retained);
    }
}

#[test]
fn hidden_scenes_release_storage_and_only_valid_audio_recreates_them() {
    for style in [
        AudioVisualizerStyle::FractalBeams,
        AudioVisualizerStyle::FractalFlow,
    ] {
        let visual = plot(style);
        accept(&visual, &frame(50));
        let retained = publication(&visual);
        assert!(visual.data.borrow().scene.is_some());
        visual.set_activity(false, false);
        assert!(Arc::ptr_eq(&retained, &publication(&visual)));
        assert!(visual.data.borrow().scene.is_none());
        assert_eq!(visual.data.borrow().gpu_segments.capacity(), 0);
        assert!(visual.data.borrow().gpu_palette.is_none());
        let config = Config {
            effect_primary_color: "#ff0000".parse().unwrap(),
            reactive_bloom_intensity: 0.0,
            ..Config::default()
        };
        assert!(visual.configure_config(&config));
        assert_eq!(
            publication(&visual).palette().colors(),
            retained.palette().colors()
        );
        assert_eq!(
            published_segments(&publication(&visual)),
            published_segments(&retained)
        );
        assert!(visual.data.borrow().scene.is_none());
        accept(&visual, &frame(100));
        assert!(visual.data.borrow().scene.is_none());
        visual.set_activity(true, true);
        assert!(visual.data.borrow().scene.is_none());
        assert!(Arc::ptr_eq(&retained, &publication(&visual)));
        assert!(!visual.animate(Duration::from_secs(100)));
        let mut stale = frame(150);
        stale.visualizer.demand.band_energy = false;
        accept(&visual, &stale);
        assert!(visual.data.borrow().scene.is_none());
        assert!(Arc::ptr_eq(&retained, &publication(&visual)));
        accept(&visual, &frame(200));
        let fresh = plot(style);
        fresh.configure_config(&config);
        accept(&fresh, &frame(200));
        assert_eq!(
            visual.data.borrow().segments(),
            fresh.data.borrow().segments()
        );
        assert_eq!(
            publication(&visual).palette().colors(),
            publication(&fresh).palette().colors()
        );
        assert_eq!(
            published_segments(&publication(&visual)),
            published_segments(&publication(&fresh))
        );
        assert!(!Arc::ptr_eq(&retained, &publication(&visual)));
        visual.set_activity(false, false);
        visual.clear();
        assert!(visual.data.borrow().gpu_frame.is_none());
    }
}
