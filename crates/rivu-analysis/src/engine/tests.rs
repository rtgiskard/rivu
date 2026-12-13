use super::snapshots::calibrated_spatial_power;
use super::*;
use rivu_format::config::{Config, VisualizationSignal};
const DENSITY_DEMAND: VisualizerDemand = VisualizerDemand {
    stereo_density: true,
    spatial_spectrum: false,
    band_energy: false,
    pcm: false,
    spectrogram: false,
};
const SPATIAL_DEMAND: VisualizerDemand = VisualizerDemand {
    stereo_density: false,
    spatial_spectrum: true,
    band_energy: false,
    pcm: false,
    spectrogram: false,
};
const BAND_ENERGY_DEMAND: VisualizerDemand = VisualizerDemand {
    stereo_density: false,
    spatial_spectrum: false,
    band_energy: true,
    pcm: false,
    spectrogram: false,
};
const PCM_DEMAND: VisualizerDemand = VisualizerDemand {
    stereo_density: false,
    spatial_spectrum: false,
    band_energy: false,
    pcm: true,
    spectrogram: false,
};
const ALL_DEMAND: VisualizerDemand = VisualizerDemand {
    stereo_density: true,
    spatial_spectrum: true,
    band_energy: true,
    pcm: true,
    spectrogram: true,
};

const SPECTROGRAM_DEMAND: VisualizerDemand = VisualizerDemand {
    stereo_density: false,
    spatial_spectrum: false,
    band_energy: false,
    pcm: false,
    spectrogram: true,
};

fn visualizer_settings() -> AnalysisSettings {
    AnalysisSettings {
        fps: 20,
        fft_size: 512,
        window: AnalysisWindow::None,
        signal: VisualizationSignal::After,
    }
}

fn visualizer_analyzer(demand: VisualizerDemand) -> SpectrumAnalyzer {
    let mut analyzer = SpectrumAnalyzer::new(visualizer_settings(), 5120, true);
    analyzer.set_visualizer_demand(demand);
    analyzer
}

#[test]
fn shared_power_preserves_sum_max_and_nyquist_across_demand_changes() {
    let mut analyzer = SpectrumAnalyzer::new(
        AnalysisSettings {
            fft_size: 32768,
            window: AnalysisWindow::None,
            ..visualizer_settings()
        },
        32768,
        true,
    );
    let musical_band = analyzer
        .bands
        .iter()
        .position(|&(first, last)| first <= 1000 && 1010 < last)
        .unwrap();
    let demands = [
        ALL_DEMAND,
        BAND_ENERGY_DEMAND,
        VisualizerDemand::default(),
        SPATIAL_DEMAND,
        SPECTROGRAM_DEMAND,
        ALL_DEMAND,
    ];
    let mut retained = Vec::new();
    for (index, demand) in demands.into_iter().enumerate() {
        analyzer.set_visualizer_demand(demand);
        let gain = (index + 1) as f32 / 8.0;
        for i in 0..32768 {
            let phase = std::f32::consts::TAU * i as f32 / 32768.0;
            let nyquist = if i % 2 == 0 { 0.125 } else { -0.125 };
            let sample =
                gain * (0.125 * (1000.0 * phase).sin() + 0.25 * (1010.0 * phase).sin() + nyquist);
            analyzer.push([sample, -sample]);
        }
        analyzer.transform();
        let expected_peak_db = 20.0 * (gain * 0.25).log10();
        assert!((analyzer.levels[musical_band] - expected_peak_db).abs() < 0.01);
        let expected_nyquist_db = 20.0 * (gain * 0.125).log10();
        assert!((analyzer.levels.last().unwrap() - expected_nyquist_db).abs() < 0.01);
        if demand.band_energy {
            let expected = gain * ((0.125_f32.powi(2) + 0.25_f32.powi(2)) * 0.5).sqrt();
            assert!((analyzer.visualizer.band_rms[1] - expected).abs() < 0.0001);
            assert!((analyzer.visualizer.band_rms[2] - gain * 0.125).abs() < 0.0001);
        } else {
            assert_eq!(analyzer.visualizer.band_rms, [0.0; 3]);
        }
        if demand.spectrogram {
            assert!((analyzer.visualizer.spectrogram[1009] - expected_peak_db).abs() < 0.01);
            assert!((analyzer.visualizer.spectrogram[16383] - expected_nyquist_db).abs() < 0.01);
            retained.push((analyzer.visualizer.spectrogram.clone(), expected_peak_db));
        } else {
            assert!(analyzer.visualizer.spectrogram.is_empty());
        }
        if demand.spatial_spectrum {
            let nyquist = analyzer.visualizer.spatial.last().unwrap();
            assert!((nyquist.power - (gain * 0.125).powi(2)).abs() < 0.0001);
            assert!(nyquist.pan.abs() < 0.0001);
        }
        for (snapshot, expected_db) in &retained {
            assert!((snapshot[1009] - expected_db).abs() < 0.01);
        }
    }
    // Retain the third slot, then change the window while no full-bin
    // publication is available. Band energy must not reuse stale power.
    analyzer.transform();
    assert!(!analyzer.visualizer.spectrogram.is_empty());
    retained.push((
        analyzer.visualizer.spectrogram.clone(),
        20.0 * (0.75_f32 * 0.25).log10(),
    ));
    for _ in 0..32768 {
        analyzer.push([0.0; 2]);
    }
    analyzer.transform();
    assert!(analyzer.visualizer.spectrogram.is_empty());
    assert_eq!(analyzer.visualizer.band_rms, [0.0; 3]);
    assert!(analyzer.levels.iter().all(|db| *db <= -139.0));
    for (snapshot, expected_db) in &retained {
        assert!((snapshot[1009] - expected_db).abs() < 0.01);
    }
}

#[test]
fn spectrogram_resolves_two_tones_inside_one_musical_band() {
    let settings = AnalysisSettings {
        fft_size: 32768,
        window: AnalysisWindow::Hann,
        ..visualizer_settings()
    };
    let mut analyzer = SpectrumAnalyzer::new(settings, 32768, true);
    analyzer.set_visualizer_demand(SPECTROGRAM_DEMAND);
    let bins = [1000, 1010];
    assert!(
        analyzer
            .bands
            .iter()
            .any(|&(first, last)| { first <= bins[0] && bins[1] < last })
    );
    for i in 0..settings.fft_size {
        let tone = bins
            .iter()
            .map(|bin| {
                0.25 * (std::f32::consts::TAU * *bin as f32 * i as f32 / settings.fft_size as f32)
                    .sin()
            })
            .sum::<f32>();
        analyzer.push([tone, tone]);
    }
    let rms = analyzer.transform();
    let mut frame = AnalysisFrame::default();
    analyzer.publish(&mut frame, rms, Duration::from_secs(1));
    let full = &frame.visualizer.spectrogram;
    assert_eq!(full.len(), 16384);
    let expected_db = 20.0 * 0.25_f32.log10();
    for bin in bins {
        assert!((full[bin - 1] - expected_db).abs() < 0.01);
        assert!(full[bin - 1] > full[bin - 2]);
        assert!(full[bin - 1] > full[bin]);
    }
    assert!(full[1005 - 1] < -80.0);
    assert_eq!(frame.sample_rate, 32768);
    assert_eq!(frame.settings, Some(settings));
}

fn period_32_sample(index: usize) -> f32 {
    (std::f32::consts::TAU * index as f32 / 32.0).sin()
}

#[test]
fn spectrogram_calibrates_stereo_phase_windows_and_fft_sizes() {
    for fft_size in [512, 32768] {
        for window in [
            AnalysisWindow::None,
            AnalysisWindow::Hann,
            AnalysisWindow::BlackmanHarris,
        ] {
            for channels in [[1.0, 1.0], [1.0, -1.0], [1.0, 0.0], [0.0, 1.0]] {
                let mut analyzer = SpectrumAnalyzer::new(
                    AnalysisSettings {
                        fft_size,
                        window,
                        ..visualizer_settings()
                    },
                    48000,
                    true,
                );
                analyzer.set_visualizer_demand(SPECTROGRAM_DEMAND);
                for i in 0..fft_size {
                    let tone =
                        0.5 * (std::f32::consts::TAU * 32.0 * i as f32 / fft_size as f32).sin();
                    analyzer.push(channels.map(|gain| gain * tone));
                }
                analyzer.transform();
                let mean_power = (channels[0] * channels[0] + channels[1] * channels[1]) * 0.5;
                let expected_db = 20.0 * (0.5 * mean_power.sqrt()).log10();
                assert!((analyzer.visualizer.spectrogram[31] - expected_db).abs() < 0.01);
                assert_eq!(analyzer.visualizer.spectrogram.len(), fft_size as usize / 2);
            }
        }
    }
    let mut analyzer = visualizer_analyzer(SPECTROGRAM_DEMAND);
    for i in 0..512 {
        let sample = if i % 2 == 0 { 0.25 } else { -0.25 };
        analyzer.push([sample, -sample]);
    }
    analyzer.transform();
    assert!((analyzer.visualizer.spectrogram[255] - 20.0 * 0.25_f32.log10()).abs() < 0.01);
    for _ in 0..512 {
        analyzer.push([0.25, -0.25]);
    }
    analyzer.transform();
    assert!(
        analyzer
            .visualizer
            .spectrogram
            .iter()
            .all(|db| *db <= -139.0)
    );
}

#[test]
fn spectrogram_pool_exhaustion_preserves_base_analysis_and_reuses_slots() {
    let mut analyzer = SpectrumAnalyzer::new(
        AnalysisSettings {
            fft_size: 32768,
            ..visualizer_settings()
        },
        32768,
        true,
    );
    assert!(analyzer.spectrogram_snapshots.is_none());
    let demand = VisualizerDemand {
        spatial_spectrum: true,
        ..SPECTROGRAM_DEMAND
    };
    analyzer.set_visualizer_demand(demand);
    let pointers = analyzer
        .spectrogram_snapshots
        .as_ref()
        .unwrap()
        .each_ref()
        .map(|slot| slot.as_ptr());
    let fft = Arc::clone(analyzer.fft.as_ref().unwrap());
    let frequency = analyzer.frequency.as_ptr();
    let mut frame = AnalysisFrame::default();
    let mut retained = Vec::new();
    let mut published = Vec::new();
    for index in 0..pointers.len() {
        let amplitude = 0.125 * (index + 1) as f32;
        for i in 0..32768 {
            let sample = amplitude * period_32_sample(i);
            analyzer.push([sample, -sample]);
        }
        let rms = analyzer.transform();
        analyzer.publish(&mut frame, rms, Duration::from_secs(index as u64 + 1));
        // Any free pool slot may be chosen, but pinned slots are never shared.
        let pointer = frame.visualizer.spectrogram.as_ptr();
        assert!(pointers.contains(&pointer) && !published.contains(&pointer));
        published.push(pointer);
        let staged = frame.clone();
        assert!(Arc::ptr_eq(
            frame.visualizer.spectrogram.shared_storage().unwrap(),
            staged.visualizer.spectrogram.shared_storage().unwrap()
        ));
        retained.push((staged, 20.0 * amplitude.log10()));
    }
    let previous_sequence = frame.sequence;
    for _ in 0..32768 {
        analyzer.push([0.75, -0.5]);
    }
    let rms = analyzer.transform();
    analyzer.publish(&mut frame, rms, Duration::from_secs(4));
    assert!(frame.visualizer.spectrogram.is_empty());
    assert_eq!(frame.visualizer.demand, demand);
    assert_eq!(frame.visualizer.spatial.last().unwrap().power, 1e-14);
    assert_eq!(frame.sequence, previous_sequence + 1);
    assert_eq!(frame.sample_time, Duration::from_secs(4));
    assert_eq!(frame.spectrum_db, analyzer.levels);
    assert!(!frame.spectrum_db.is_empty());
    assert_eq!([frame.rms_left, frame.rms_right], [0.75, 0.5]);
    for (snapshot, expected_db) in &retained {
        assert!((snapshot.visualizer.spectrogram[1023] - expected_db).abs() < 0.01);
        let spatial_db = 10.0 * snapshot.visualizer.spatial[1023].power.log10();
        assert!((spatial_db - expected_db).abs() < 0.01);
    }
    let released = retained.remove(0).0.visualizer.spectrogram.as_ptr();
    let rms = analyzer.transform();
    analyzer.publish(&mut frame, rms, Duration::from_secs(5));
    assert_eq!(frame.visualizer.spectrogram.as_ptr(), released);
    assert!(frame.visualizer.spectrogram.iter().all(|db| *db <= -139.0));
    assert_eq!(
        analyzer
            .spectrogram_snapshots
            .as_ref()
            .unwrap()
            .each_ref()
            .map(|slot| slot.as_ptr()),
        pointers
    );
    assert!(Arc::ptr_eq(analyzer.fft.as_ref().unwrap(), &fft));
    assert_eq!(analyzer.frequency.as_ptr(), frequency);

    let weak = analyzer
        .spectrogram_snapshots
        .as_ref()
        .unwrap()
        .each_ref()
        .map(Arc::downgrade);
    analyzer.reset();
    assert!(analyzer.visualizer.spectrogram.is_empty());
    assert_eq!(analyzer.filled, 0);
    for (snapshot, expected_db) in &retained {
        assert!((snapshot.visualizer.spectrogram[1023] - expected_db).abs() < 0.01);
    }
    analyzer.set_visualizer_demand(VisualizerDemand::default());
    frame.visualizer.clone_from(&analyzer.visualizer);
    assert!(frame.visualizer.spectrogram.is_empty());
    assert!(analyzer.spectrogram_snapshots.is_none());
    retained.clear();
    assert!(weak.iter().all(|slot| slot.upgrade().is_none()));

    // A staging clone cannot retain data belonging to a disabled style.
    let stale = VisualizerFrame {
        spectrogram: vec![-12.0; 256].into(),
        ..VisualizerFrame::default()
    };
    frame.visualizer.clone_from(&stale);
    assert!(frame.visualizer.spectrogram.is_empty());
    analyzer.set_visualizer_demand(SPECTROGRAM_DEMAND);
    assert_eq!(analyzer.spectrogram_snapshots.as_ref().unwrap().len(), 3);
    assert_eq!(analyzer.filled, 0);
    assert!(analyzer.visualizer.spectrogram.is_empty());
}

#[test]
fn pcm_preserves_unwindowed_stereo_and_latest_bounded_sample_order() {
    for window in [
        AnalysisWindow::None,
        AnalysisWindow::Hann,
        AnalysisWindow::BlackmanHarris,
    ] {
        for fft_size in [512, 8192] {
            let mut analyzer = SpectrumAnalyzer::new(
                AnalysisSettings {
                    fft_size,
                    window,
                    ..visualizer_settings()
                },
                48_000,
                true,
            );
            analyzer.set_visualizer_demand(PCM_DEMAND);
            let total = fft_size as usize + 37;
            let sample =
                |index: usize| [index as f32 / 2048.0 - 1.25, 0.75 - index as f32 / 4096.0];
            for index in 0..total {
                analyzer.push(sample(index));
            }
            let rms = analyzer.transform();
            let mut frame = AnalysisFrame::default();
            analyzer.publish(&mut frame, rms, Duration::from_secs(1));
            let count = (fft_size as usize).min(PCM_SNAPSHOT_FRAMES);
            assert_eq!(frame.visualizer.pcm.len(), count);
            for (offset, actual) in frame.visualizer.pcm.iter().enumerate() {
                assert_eq!(*actual, sample(total - count + offset));
            }
        }
    }
}

#[test]
fn pcm_snapshot_starvation_omits_only_pcm_and_reuses_released_slots() {
    let mut analyzer = visualizer_analyzer(PCM_DEMAND);
    let slots = analyzer.pcm_snapshots.as_ref().unwrap().each_ref();
    let pointers = slots.map(|slot| slot.as_ptr());
    let mut frame = AnalysisFrame::default();
    let mut retained = Vec::new();
    let mut published = Vec::new();
    for index in 0..pointers.len() {
        let samples = [0.125 * index as f32, -0.0625 * index as f32];
        for _ in 0..512 {
            analyzer.push(samples);
        }
        let rms = analyzer.transform();
        analyzer.publish(
            &mut frame,
            rms,
            Duration::from_millis(100 * (index + 1) as u64),
        );
        let pointer = frame.visualizer.pcm.as_ptr();
        assert!(pointers.contains(&pointer) && !published.contains(&pointer));
        published.push(pointer);
        retained.push((frame.clone(), samples));
    }
    let previous = frame.clone();
    for _ in 0..512 {
        analyzer.push([0.75, -0.5]);
    }
    let rms = analyzer.transform();
    analyzer.publish(&mut frame, rms, Duration::from_secs(1));
    assert_eq!(frame.sequence, previous.sequence + 1);
    assert_eq!(frame.sample_time, Duration::from_secs(1));
    assert_eq!(frame.generation, previous.generation);
    assert_eq!(frame.spectrum_db, analyzer.levels);
    assert!(!frame.spectrum_db.is_empty());
    assert_eq!(frame.rms_left, 0.75);
    assert_eq!(frame.rms_right, 0.5);
    assert_eq!(frame.visualizer.demand, PCM_DEMAND);
    assert!(frame.visualizer.pcm.is_empty());
    for (snapshot, samples) in &retained {
        assert!(
            snapshot
                .visualizer
                .pcm
                .iter()
                .all(|actual| actual == samples)
        );
    }

    let released = retained.remove(0).0.visualizer.pcm.as_ptr();
    analyzer.publish(&mut frame, rms, Duration::from_secs(1));
    assert_eq!(frame.visualizer.pcm.as_ptr(), released);
    assert_eq!(frame.sequence, previous.sequence + 2);
    assert_eq!(frame.sample_time, Duration::from_secs(1));
    assert!(
        frame
            .visualizer
            .pcm
            .iter()
            .all(|sample| *sample == [0.75, -0.5])
    );
    assert_eq!(
        analyzer
            .pcm_snapshots
            .as_ref()
            .unwrap()
            .each_ref()
            .map(|slot| slot.as_ptr()),
        pointers,
    );
    for (snapshot, samples) in &retained {
        assert!(
            snapshot
                .visualizer
                .pcm
                .iter()
                .all(|actual| actual == samples)
        );
    }

    let weak = analyzer
        .pcm_snapshots
        .as_ref()
        .unwrap()
        .each_ref()
        .map(Arc::downgrade);
    analyzer.set_visualizer_demand(VisualizerDemand::default());
    drop(frame);
    retained.clear();
    drop(previous);
    assert!(weak.iter().all(|slot| slot.upgrade().is_none()));
}

#[test]
fn pcm_reset_and_demand_release_handles_without_mutating_retained_samples() {
    let mut analyzer = visualizer_analyzer(PCM_DEMAND);
    for _ in 0..512 {
        analyzer.push([0.5, -0.25]);
    }
    let rms = analyzer.transform();
    let mut frame = AnalysisFrame::default();
    analyzer.publish(&mut frame, rms, Duration::from_secs(1));
    let retained = frame.visualizer.pcm.clone();
    let slots = analyzer.pcm_snapshots.as_ref().unwrap().each_ref();
    let pointers = slots.map(|slot| slot.as_ptr());
    let weak = slots.map(Arc::downgrade);
    analyzer.reset();
    frame.visualizer.clone_from(&analyzer.visualizer);
    assert!(analyzer.visualizer.pcm.is_empty());
    assert!(frame.visualizer.pcm.is_empty());
    assert_eq!(
        analyzer
            .pcm_snapshots
            .as_ref()
            .unwrap()
            .each_ref()
            .map(|slot| slot.as_ptr()),
        pointers,
    );
    assert!(retained.iter().all(|sample| *sample == [0.5, -0.25]));
    analyzer.set_visualizer_demand(VisualizerDemand::default());
    assert!(analyzer.pcm_snapshots.is_none());
    // Only the slot still pinned by `retained` survives demand removal.
    for (pointer, slot) in pointers.iter().zip(&weak) {
        assert_eq!(slot.upgrade().is_some(), *pointer == retained.as_ptr());
    }

    // A disabled style cannot keep a stale handle through staging clones.
    let disabled = VisualizerFrame {
        pcm: retained,
        ..VisualizerFrame::default()
    };
    frame.visualizer.clone_from(&disabled);
    assert!(frame.visualizer.pcm.is_empty());
    drop(disabled);
    assert!(weak.iter().all(|slot| slot.upgrade().is_none()));
}

#[test]
fn simultaneous_visualizer_payloads_share_one_accepted_window() {
    let settings = AnalysisSettings {
        fft_size: 4096,
        ..visualizer_settings()
    };
    let mut combined = SpectrumAnalyzer::new(settings, 32768, true);
    combined.set_visualizer_demand(ALL_DEMAND);
    let mut separate = [
        DENSITY_DEMAND,
        SPATIAL_DEMAND,
        BAND_ENERGY_DEMAND,
        PCM_DEMAND,
        SPECTROGRAM_DEMAND,
    ]
    .map(|demand| {
        let mut analyzer = SpectrumAnalyzer::new(settings, 32768, true);
        analyzer.set_visualizer_demand(demand);
        analyzer
    });
    let tones = [(128.0, 0.1), (1024.0, 0.2), (8192.0, 0.3)];
    for i in 0..settings.fft_size {
        let value = tones
            .iter()
            .map(|(frequency, amplitude)| {
                amplitude * (std::f32::consts::TAU * frequency * i as f32 / 32768.0).sin()
            })
            .sum::<f32>();
        let samples = [value, -value];
        combined.push(samples);
        for analyzer in &mut separate {
            analyzer.push(samples);
        }
    }
    // Combined spatial and spectrogram demand reuses reconstructed channel
    // power. It is equivalent to packed FFT power up to f32 rounding.
    let assert_db_close = |actual: &[f32], expected: &[f32]| {
        assert_eq!(actual.len(), expected.len());
        for (index, (&actual, &expected)) in actual.iter().zip(expected).enumerate() {
            assert!(
                (actual - expected).abs() < 0.0001,
                "level {index}: {actual} vs {expected} dB"
            );
        }
    };
    let rms = combined.transform();
    for analyzer in &mut separate {
        assert_eq!(analyzer.transform(), rms);
        assert_db_close(&combined.levels, &analyzer.levels);
    }
    let payload = &combined.visualizer;
    assert_eq!(payload.density, separate[0].visualizer.density);
    assert!(payload.density.iter().any(|value| *value > 0.0));
    assert_eq!(payload.correlation, Some(-1.0));
    assert_eq!(payload.balance, Some(0.0));
    assert_eq!(payload.side_ratio, Some(1.0));
    assert_eq!(payload.spatial.len(), settings.fft_size as usize / 2);
    for (actual, expected) in payload
        .spatial
        .iter()
        .zip(separate[1].visualizer.spatial.iter())
    {
        assert_eq!(actual.frequency_hz, expected.frequency_hz);
        assert_eq!(actual.pan, expected.pan);
        assert_eq!(actual.power, expected.power);
    }
    for (band, (frequency, amplitude)) in tones.into_iter().enumerate() {
        assert!((payload.band_rms[band] - amplitude / 2.0_f32.sqrt()).abs() < 0.0001);
        let bin = payload
            .spatial
            .iter()
            .find(|bin| bin.frequency_hz == frequency)
            .unwrap();
        assert!(bin.pan.abs() < 0.0001);
        assert!((bin.power - amplitude * amplitude).abs() < 1e-5);
    }
    let mut frame = AnalysisFrame::default();
    combined.publish(&mut frame, rms, Duration::from_millis(125));
    assert_eq!(frame.visualizer.demand, ALL_DEMAND);
    assert_eq!(frame.visualizer.density, separate[0].visualizer.density);
    assert_eq!(
        frame.visualizer.spatial.len(),
        separate[1].visualizer.spatial.len()
    );
    for (band, (actual, expected)) in frame
        .visualizer
        .band_rms
        .into_iter()
        .zip(separate[2].visualizer.band_rms)
        .enumerate()
    {
        assert!(
            (actual - expected).abs() < 1e-6,
            "band {band} RMS: {actual} vs {expected}"
        );
    }
    assert_db_close(
        &frame.visualizer.spectrogram,
        &separate[4].visualizer.spectrogram,
    );
    let mut pcm_frame = AnalysisFrame::default();
    separate[3].publish(&mut pcm_frame, rms, Duration::from_millis(125));
    assert_eq!(frame.visualizer.pcm, pcm_frame.visualizer.pcm);
    assert_eq!(frame.sample_time, Duration::from_millis(125));
    assert_eq!(frame.sequence, 1);
}

#[test]
fn demand_relinquishes_unused_payloads_and_reuses_active_storage() {
    let mut analyzer = visualizer_analyzer(ALL_DEMAND);
    let fft = Arc::clone(analyzer.fft.as_ref().unwrap());
    let frequency = analyzer.frequency.as_ptr();
    let mut frame = AnalysisFrame::default();
    for _ in 0..8 {
        analyzer.set_visualizer_demand(ALL_DEMAND);
        for i in 0..512 {
            let tone = 0.5 * period_32_sample(i);
            analyzer.push([tone, -tone]);
        }
        let rms = analyzer.transform();
        analyzer.publish(&mut frame, rms, Duration::from_millis(100));
        let density = analyzer.visualizer.density.as_ptr();
        let snapshots = analyzer
            .density
            .as_ref()
            .unwrap()
            .snapshots
            .each_ref()
            .map(|slot| slot.as_ptr());
        let cells = analyzer.density.as_ref().unwrap().cells.as_ptr();
        let spatial_slots = analyzer
            .spatial_snapshots
            .as_ref()
            .unwrap()
            .each_ref()
            .map(|slot| slot.as_ptr());
        let published_density = frame.visualizer.density.as_ptr();
        assert_eq!(published_density, density);
        let published_spatial = frame.visualizer.spatial.as_ptr();
        assert_eq!(published_spatial, analyzer.visualizer.spatial.as_ptr());
        analyzer.set_visualizer_demand(ALL_DEMAND);
        analyzer.transform();
        analyzer.publish(&mut frame, rms, Duration::from_millis(100));
        assert!(snapshots.contains(&analyzer.visualizer.density.as_ptr()));
        assert_ne!(analyzer.visualizer.density.as_ptr(), density);
        assert_eq!(analyzer.density.as_ref().unwrap().cells.as_ptr(), cells);
        assert!(spatial_slots.contains(&analyzer.visualizer.spatial.as_ptr()));
        assert_eq!(
            frame.visualizer.density.as_ptr(),
            analyzer.visualizer.density.as_ptr(),
        );
        assert_eq!(
            analyzer
                .density
                .as_ref()
                .unwrap()
                .snapshots
                .each_ref()
                .map(|slot| slot.as_ptr()),
            snapshots,
        );
        assert_ne!(frame.visualizer.spatial.as_ptr(), published_spatial);
        assert_eq!(
            frame.visualizer.spatial.as_ptr(),
            analyzer.visualizer.spatial.as_ptr()
        );
        assert_eq!(
            analyzer.visualizer.density.len(),
            DENSITY_SIDE * DENSITY_SIDE
        );
        assert_eq!(analyzer.visualizer.spatial.len(), 256);
        let drive = analyzer.visualizer.band_rms;
        analyzer.set_visualizer_demand(BAND_ENERGY_DEMAND);
        frame.visualizer.clone_from(&analyzer.visualizer);
        assert!(analyzer.density.is_none());
        assert!(analyzer.spectrogram_snapshots.is_none());
        assert!(analyzer.spatial_snapshots.is_none());
        for payload in [&analyzer.visualizer, &frame.visualizer] {
            assert!(payload.density.is_empty());
            assert!(payload.spectrogram.is_empty());
            assert!(payload.spatial.shared_storage().is_none());
            assert_eq!(payload.correlation, None);
            assert_eq!(payload.balance, None);
            assert_eq!(payload.side_ratio, None);
            assert_eq!(payload.band_rms, drive);
        }
        assert!(drive[0] > 0.0);
        analyzer.set_visualizer_demand(VisualizerDemand::default());
        frame.visualizer.clone_from(&analyzer.visualizer);
        assert_eq!(frame.visualizer.band_rms, [0.0; 3]);
        assert!(Arc::ptr_eq(analyzer.fft.as_ref().unwrap(), &fft));
        assert_eq!(analyzer.frequency.as_ptr(), frequency);
    }
}

#[test]
fn retained_spatial_frames_remain_immutable_while_new_frames_publish() {
    let mut analyzer = visualizer_analyzer(SPATIAL_DEMAND);
    let mut frame = AnalysisFrame::default();
    let mut retained = Vec::new();
    for index in 1..=SPATIAL_SNAPSHOT_COUNT + 2 {
        let amplitude = index as f32 / 8.0;
        for i in 0..512 {
            analyzer.push([amplitude * period_32_sample(i), 0.0]);
        }
        let rms = analyzer.transform();
        analyzer.publish(&mut frame, rms, Duration::from_millis(index as u64 * 100));
        retained.push((frame.clone(), amplitude * amplitude / 2.0));
    }
    analyzer.set_visualizer_demand(VisualizerDemand::default());
    frame.visualizer.clone_from(&analyzer.visualizer);
    assert!(frame.visualizer.spatial.shared_storage().is_none());
    assert!(analyzer.spatial_snapshots.is_none());
    for (frame, expected) in retained {
        assert_eq!(frame.visualizer.spatial.len(), 256);
        let tone = frame.visualizer.spatial[15];
        assert_eq!(tone.frequency_hz, 160.0);
        assert!((tone.pan + 1.0).abs() < 1e-5);
        assert!((tone.power - expected).abs() < 1e-5);
    }
}

#[test]
fn density_snapshots_isolate_slow_consumers_and_bound_reusable_storage() {
    let mut analyzer = visualizer_analyzer(ALL_DEMAND);
    let slots = analyzer
        .density
        .as_ref()
        .unwrap()
        .snapshots
        .each_ref()
        .map(|slot| slot.as_ptr());
    let mut frame = AnalysisFrame::default();
    let mut retained = Vec::new();
    for index in 0..DENSITY_SNAPSHOT_COUNT {
        for _ in 0..512 {
            analyzer.push([0.2 * (index + 1) as f32, 0.0]);
        }
        let rms = analyzer.transform();
        analyzer.publish(
            &mut frame,
            rms,
            Duration::from_millis(100 * (index + 1) as u64),
        );
        assert!(slots.contains(&frame.visualizer.density.as_ptr()));
        retained.push((frame.clone(), frame.visualizer.density.to_vec()));
    }
    let previous = frame.clone();
    for _ in 0..512 {
        analyzer.push([0.0, 0.8]);
    }
    let rms = analyzer.transform();
    assert!(analyzer.visualizer.density.is_empty());
    analyzer.publish(&mut frame, rms, Duration::from_millis(400));
    assert_eq!(frame.sequence, previous.sequence + 1);
    assert_eq!(frame.sample_time, Duration::from_millis(400));
    assert_eq!(frame.generation, previous.generation);
    assert!(frame.visualizer.density.is_empty());
    assert_eq!(frame.visualizer.demand, ALL_DEMAND);
    assert_eq!(frame.visualizer.balance, Some(1.0));
    assert_eq!(frame.rms_left, 0.0);
    assert!((frame.rms_right - 0.8).abs() < 0.0001);
    assert!(!frame.spectrum_db.is_empty());
    assert_eq!(frame.visualizer.band_rms, analyzer.visualizer.band_rms);
    for (snapshot, cells) in &retained {
        assert_eq!(&*snapshot.visualizer.density, cells.as_slice());
    }

    // Releasing one old consumer permits the next result without growing
    // the pool, and includes all samples accumulated during coalescing.
    let released = retained.remove(0).0.visualizer.density.as_ptr();
    let rms = analyzer.transform();
    analyzer.publish(&mut frame, rms, Duration::from_millis(400));
    assert_eq!(frame.visualizer.density.as_ptr(), released);
    assert_eq!(frame.sequence, previous.sequence + 2);
    assert_eq!(frame.sample_time, Duration::from_millis(400));
    assert_eq!(frame.visualizer.balance, Some(1.0));
    let density = analyzer.density.as_ref().unwrap();
    assert_eq!(
        density.snapshots.each_ref().map(|slot| slot.as_ptr()),
        slots,
    );
    assert!(
        frame
            .visualizer
            .density
            .iter()
            .zip(&density.cells)
            .all(|(actual, cell)| *actual == cell * density.scale)
    );
    for (snapshot, cells) in &retained {
        assert_eq!(&*snapshot.visualizer.density, cells.as_slice());
    }
    let weak = density.snapshots.each_ref().map(Arc::downgrade);
    analyzer.set_visualizer_demand(VisualizerDemand::default());
    frame = AnalysisFrame::default();
    assert!(frame.visualizer.density.is_empty());
    retained.clear();
    drop(previous);
    assert!(weak.iter().all(|slot| slot.upgrade().is_none()));
}

#[test]
fn band_energy_bands_integrate_power_without_phase_cancellation() {
    for window in [
        AnalysisWindow::None,
        AnalysisWindow::Hann,
        AnalysisWindow::BlackmanHarris,
    ] {
        for (frequency, band) in [(128.0, 0), (1024.0, 1), (8192.0, 2)] {
            let mut analyzer = SpectrumAnalyzer::new(
                AnalysisSettings {
                    fft_size: 4096,
                    window,
                    ..visualizer_settings()
                },
                32768,
                true,
            );
            analyzer.set_visualizer_demand(BAND_ENERGY_DEMAND);
            for i in 0..4096 {
                let value = 0.5 * (std::f32::consts::TAU * frequency * i as f32 / 32768.0).sin();
                analyzer.push([value, -value]);
            }
            analyzer.transform();
            assert!((analyzer.visualizer.band_rms[band] - 0.5 / 2.0_f32.sqrt()).abs() < 0.0001);
            for (other, &rms) in analyzer.visualizer.band_rms.iter().enumerate() {
                if other != band {
                    assert!(rms < 0.0001);
                }
            }
            analyzer.reset();
            assert_eq!(analyzer.visualizer.band_rms, [0.0; 3]);
        }
    }
}

#[test]
fn band_energy_nyquist_is_not_doubled_and_silence_has_no_drive() {
    let mut analyzer = SpectrumAnalyzer::new(visualizer_settings(), 8000, true);
    analyzer.set_visualizer_demand(BAND_ENERGY_DEMAND);
    for i in 0..512 {
        analyzer.push([if i % 2 == 0 { 0.5 } else { -0.5 }, 0.0]);
    }
    analyzer.transform();
    assert!((analyzer.visualizer.band_rms[2] - 0.5 / 2.0_f32.sqrt()).abs() < 0.0001);
    for _ in 0..512 {
        analyzer.push([0.0; 2]);
    }
    analyzer.transform();
    assert_eq!(analyzer.visualizer.band_rms, [0.0; 3]);
}

#[test]
fn density_axes_and_stereo_statistics_describe_actual_signal() {
    for inverted in [false, true] {
        let mut analyzer = visualizer_analyzer(DENSITY_DEMAND);
        for i in 0..512 {
            let left = 0.8 * period_32_sample(i);
            analyzer.push([left, if inverted { -left } else { left }]);
        }
        analyzer.transform();
        let payload = &analyzer.visualizer;
        assert_eq!(payload.correlation, Some(if inverted { -1.0 } else { 1.0 }));
        assert_eq!(payload.balance, Some(0.0));
        assert_eq!(payload.side_ratio, Some(if inverted { 1.0 } else { 0.0 }));
        let occupied: Vec<_> = payload
            .density
            .iter()
            .enumerate()
            .filter(|(_, value)| **value > 0.0)
            .map(|(index, _)| index)
            .collect();
        assert!(occupied.len() > 8);
        assert!(occupied.iter().all(|index| {
            if inverted {
                index / DENSITY_SIDE == 128
            } else {
                index % DENSITY_SIDE == 128
            }
        }));
        assert!(occupied.iter().any(|index| {
            if inverted {
                index % DENSITY_SIDE < 64
            } else {
                index / DENSITY_SIDE < 64
            }
        }));
    }
}

#[test]
fn density_silence_and_nonfinite_samples_do_not_create_center_dot() {
    let mut analyzer = visualizer_analyzer(DENSITY_DEMAND);
    for _ in 0..512 {
        analyzer.push([f32::NAN, f32::INFINITY]);
    }
    assert_eq!(analyzer.transform(), [0.0; 2]);
    assert!(
        analyzer
            .visualizer
            .density
            .iter()
            .all(|value| *value == 0.0)
    );
    assert_eq!(analyzer.visualizer.correlation, None);
    assert_eq!(analyzer.visualizer.balance, None);
    assert_eq!(analyzer.visualizer.side_ratio, None);
    analyzer.push([4.0, -4.0]);
    analyzer.transform();
    assert!(analyzer.visualizer.density[128 * DENSITY_SIDE + 255] > 0.0);
}

#[test]
fn density_ingests_once_and_decays_by_accepted_time() {
    let mut analyzer = visualizer_analyzer(DENSITY_DEMAND);
    for _ in 0..512 {
        analyzer.push([0.5, 0.5]);
    }
    analyzer.transform();
    let first = analyzer.visualizer.density.clone();
    analyzer.transform();
    assert_eq!(analyzer.visualizer.density, first);
    for _ in 0..2560 {
        analyzer.push([0.0; 2]);
    }
    analyzer.transform();
    let initial: f32 = first.iter().sum();
    let remaining: f32 = analyzer.visualizer.density.iter().sum();
    assert!((remaining / initial - (-1.0_f32).exp()).abs() < 0.001);
}

#[test]
fn gaps_and_demand_roundtrips_discard_density_history() {
    let mut analyzer = visualizer_analyzer(DENSITY_DEMAND);
    for _ in 0..512 {
        analyzer.push([0.7, -0.7]);
    }
    analyzer.reset();
    analyzer.push([0.0; 2]);
    for _ in 1..512 {
        analyzer.push([0.0; 2]);
    }
    analyzer.transform();
    assert!(
        analyzer
            .visualizer
            .density
            .iter()
            .all(|value| *value == 0.0)
    );
    analyzer.push([0.7, -0.7]);
    analyzer.set_visualizer_demand(SPATIAL_DEMAND);
    assert!(analyzer.density.is_none());
    analyzer.set_visualizer_demand(DENSITY_DEMAND);
    analyzer.transform();
    assert!(
        analyzer
            .visualizer
            .density
            .iter()
            .all(|value| *value == 0.0)
    );
    analyzer.set_visualizer_demand(VisualizerDemand::default());
    assert!(analyzer.density.is_none());
    assert!(analyzer.visualizer.density.is_empty());
    assert!(analyzer.visualizer.spatial.is_empty());
}

#[test]
fn spatial_channel_tones_preserve_frequency_energy_and_phase() {
    for channels in [[1.0, 0.0], [0.0, 1.0], [1.0, 1.0], [1.0, -1.0], [1.0, 0.5]] {
        let mut analyzer = visualizer_analyzer(SPATIAL_DEMAND);
        for i in 0..512 {
            let tone = 0.5 * period_32_sample(i);
            analyzer.push(channels.map(|channel| channel * tone));
        }
        analyzer.transform();
        let strongest = analyzer
            .visualizer
            .spatial
            .iter()
            .max_by(|a, b| a.power.total_cmp(&b.power))
            .unwrap();
        assert_eq!(strongest.frequency_hz, 160.0);
        let channel_power = channels.map(|channel| channel * channel);
        let expected_pan =
            (channel_power[1] - channel_power[0]) / (channel_power[0] + channel_power[1]);
        assert!((strongest.pan - expected_pan).abs() < 1e-5);
        let expected_power = 0.25 * (channel_power[0] + channel_power[1]) * 0.5;
        assert!((strongest.power - expected_power).abs() < 1e-5);
    }
    let mut analyzer = visualizer_analyzer(SPATIAL_DEMAND);
    for i in 0..512 {
        let phase = std::f32::consts::TAU * i as f32;
        analyzer.push([0.5 * (phase / 32.0).sin(), 0.25 * (phase / 16.0).sin()]);
    }
    analyzer.transform();
    for (hz, pan) in [(160.0, -1.0), (320.0, 1.0)] {
        let bin = analyzer
            .visualizer
            .spatial
            .iter()
            .find(|bin| bin.frequency_hz == hz)
            .unwrap();
        assert!((bin.pan - pan).abs() < 1e-5);
        assert!(bin.power > 0.01);
    }
}

#[test]
fn spatial_nyquist_uses_single_sided_endpoint_normalization() {
    let mut analyzer = visualizer_analyzer(VisualizerDemand {
        spectrogram: true,
        ..SPATIAL_DEMAND
    });
    for i in 0..512 {
        analyzer.push([if i % 2 == 0 { 0.5 } else { -0.5 }, 0.0]);
    }
    analyzer.transform();
    let nyquist = analyzer.visualizer.spatial.last().unwrap();
    assert_eq!(nyquist.frequency_hz, 2560.0);
    assert_eq!(nyquist.pan, -1.0);
    assert!((nyquist.power - 0.125).abs() < 1e-5);
    assert!((10.0 * nyquist.power.log10() - analyzer.levels.last().unwrap()).abs() < 0.001);
    assert!(
        (analyzer.visualizer.spectrogram.last().unwrap() - 10.0 * 0.125_f32.log10()).abs() < 0.001
    );
}

#[test]
fn density_panned_channel_readouts_are_correct() {
    for (samples, balance) in [([0.5, 0.0], -1.0), ([0.0, 0.5], 1.0)] {
        let mut analyzer = visualizer_analyzer(DENSITY_DEMAND);
        for _ in 0..512 {
            analyzer.push(samples);
        }
        analyzer.transform();
        assert_eq!(analyzer.visualizer.correlation, None);
        assert_eq!(analyzer.visualizer.balance, Some(balance));
        assert_eq!(analyzer.visualizer.side_ratio, Some(0.5));
    }
}

#[test]
fn musical_bands_follow_nyquist() {
    for rate in [48_000, 8_000, 192_000, 44_100] {
        let frequencies = musical_frequencies(rate);
        assert_eq!(frequencies.last().copied(), Some(rate as f32 * 0.5));
        assert!(frequencies.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(frequencies.contains(&440.0));
        assert!(frequencies[0] > 0.0);
    }
}

#[test]
fn tone_frequency_and_amplitude_are_calibrated_across_fft_windows() {
    for fft_size in [512, 1024, 2048, 4096, 8192, 16384, 32768] {
        for window in [
            AnalysisWindow::Hann,
            AnalysisWindow::BlackmanHarris,
            AnalysisWindow::None,
        ] {
            let settings = AnalysisSettings {
                fft_size,
                window,
                ..visualizer_settings()
            };
            // A1760 is both a musical center and FFT-bin aligned at every size.
            let rate = 56_320;
            let mut analyzer = SpectrumAnalyzer::new(settings, rate, true);
            analyzer.set_visualizer_demand(SPATIAL_DEMAND);
            for i in 0..fft_size {
                let sample = 0.5 * period_32_sample(i as usize);
                analyzer.push([sample, -sample]);
            }
            let rms = analyzer.transform();
            let tone = analyzer
                .frequencies
                .iter()
                .position(|hz| *hz == 1760.0)
                .unwrap();
            let expected_db = 20.0 * 0.5_f32.log10();
            assert!(
                (analyzer.levels[tone] - expected_db).abs() < 0.02,
                "size={fft_size} window={window:?}"
            );
            assert!((rms[0] - 0.5 / 2.0_f32.sqrt()).abs() < 0.001);
            assert_eq!(rms[0], rms[1]);
            let spatial = analyzer
                .visualizer
                .spatial
                .iter()
                .find(|bin| bin.frequency_hz == 1760.0)
                .unwrap();
            assert!((spatial.power - 0.25).abs() < 0.001);
            assert!(spatial.pan.abs() < 1e-5);
            let strongest = analyzer
                .levels
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .unwrap()
                .0;
            let tolerance = rate as f32 / fft_size as f32;
            assert!((analyzer.frequencies[strongest] - 1760.0).abs() <= tolerance + 1.0);
        }
    }
}

#[test]
fn wrapped_window_preserves_asymmetric_nyquist_and_low_amplitudes() {
    for fft_size in [512, 8192, 32768] {
        let settings = AnalysisSettings {
            fft_size,
            ..visualizer_settings()
        };
        for amplitude in [0.5_f32, 1e-6, 1e-8, 0.0, 2.0] {
            let mut analyzer = SpectrumAnalyzer::new(settings, 48_000, true);
            analyzer.set_visualizer_demand(SPATIAL_DEMAND);
            for i in 0..fft_size + 137 {
                let sample = if i % 2 == 0 { amplitude } else { -amplitude };
                analyzer.push([sample, -sample * 0.5]);
            }
            let rms = analyzer.transform();
            let expected_amplitude = amplitude * 0.625_f32.sqrt();
            let expected_db = 20.0 * expected_amplitude.max(1e-7).log10();
            assert!((analyzer.levels.last().unwrap() - expected_db).abs() < 0.001);
            let nyquist = analyzer.visualizer.spatial.last().unwrap();
            let expected_power = (amplitude * amplitude * 0.625).clamp(1e-14, 1.0);
            assert!((nyquist.power - expected_power).abs() <= expected_power * 0.001);
            assert!((nyquist.pan + 0.6).abs() < 1e-5 || amplitude == 0.0);
            assert!(
                analyzer
                    .visualizer
                    .spatial
                    .iter()
                    .all(|bin| { bin.power.is_finite() && (1e-14..=1.0).contains(&bin.power) })
            );
            assert!((rms[0] - amplitude).abs() <= amplitude * 0.001);
            assert!((rms[1] - amplitude * 0.5).abs() <= amplitude * 0.001);
        }
    }
}

#[test]
fn spatial_power_calibration_preserves_floor_saturation_and_overflow() {
    let mut analyzer = visualizer_analyzer(SPATIAL_DEMAND);
    let normalization_squared = analyzer.normalization * analyzer.normalization;
    for power in [f32::NAN, f32::NEG_INFINITY, -1.0, 0.0, f32::MIN_POSITIVE] {
        assert_eq!(
            calibrated_spatial_power(power, normalization_squared),
            1e-14
        );
    }
    assert_eq!(
        calibrated_spatial_power(f32::MAX, normalization_squared),
        1.0
    );
    assert_eq!(
        calibrated_spatial_power(f32::INFINITY, normalization_squared),
        f32::INFINITY,
    );
    for expected in [1e-12, 0.125, 0.5] {
        let raw = expected / normalization_squared;
        assert!(
            (calibrated_spatial_power(raw, normalization_squared) - expected).abs()
                <= expected * 1e-6
        );
    }
    // Sanitization preserves finite over-range PCM. The FFT stays finite
    // here, but squaring its Nyquist coefficient overflows in real analysis.
    for i in 0..512 {
        analyzer.push([if i % 2 == 0 { 1e20 } else { -1e20 }, 0.0]);
    }
    analyzer.transform();
    assert_eq!(
        analyzer.visualizer.spatial.last().unwrap().power,
        f32::INFINITY
    );
}

#[test]
fn reset_discards_previous_audio_and_publication_preserves_time() {
    let settings = AnalysisSettings::from(&Config::default());
    let mut analyzer = SpectrumAnalyzer::new(settings, 48_000, true);
    for _ in 0..settings.fft_size {
        analyzer.push([0.5, -0.5]);
    }
    analyzer.reset();
    // A full stale window must not count toward the next window's readiness.
    assert_eq!(analyzer.filled, 0);
    let rms = analyzer.transform();
    let mut frame = AnalysisFrame::default();
    analyzer.publish(&mut frame, rms, Duration::from_secs(1));
    let mut changed = SpectrumAnalyzer::new(settings, 8_000, true);
    let rms = changed.transform();
    changed.publish(&mut frame, rms, Duration::from_secs(2));
    assert_eq!(frame.sequence, 2);
    assert_eq!(frame.sample_time, Duration::from_secs(2));
    assert_eq!(frame.sample_rate, 8_000);
    assert_eq!(frame.frequencies_hz.last(), Some(&4_000.0));
    assert_eq!(frame.spectrum_db.len(), frame.frequencies_hz.len());
}
