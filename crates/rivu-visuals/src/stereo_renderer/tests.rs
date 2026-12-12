use super::*;
use gpui::GpuFrame;
use rivu_analysis::{SpatialBin, VisualizerDemand, VisualizerFrame};
use rivu_format::config::Config;

fn frame(style: AudioVisualizerStyle) -> AnalysisFrame {
    AnalysisFrame {
        sequence: 1,
        generation: 1,
        sample_time: Duration::from_secs(1),
        sample_rate: 48_000,
        settings: Some(AnalysisSettings::from(&Config::default())),
        visualizer: VisualizerFrame {
            demand: VisualizerDemand {
                stereo_density: style == AudioVisualizerStyle::StereoDensity,
                spatial_spectrum: style == AudioVisualizerStyle::SpatialSpectrum,
                band_energy: false,
                pcm: false,
                spectrogram: false,
            },
            spatial: vec![SpatialBin {
                frequency_hz: 1000.0,
                pan: 0.0,
                power: 0.001,
            }]
            .into(),
            density: if style == AudioVisualizerStyle::StereoDensity {
                vec![0.0; DENSITY_SIDE * DENSITY_SIDE].into()
            } else {
                DensitySnapshot::default()
            },
            ..VisualizerFrame::default()
        },
        ..AnalysisFrame::default()
    }
}

fn set_spatial_bin(frame: &mut AnalysisFrame, pan: f32, power: f32) {
    frame.visualizer.spatial = vec![SpatialBin {
        pan,
        power,
        ..frame.visualizer.spatial[0]
    }]
    .into();
}

fn set_density_cell(frame: &mut AnalysisFrame, index: usize, value: f32) {
    let mut cells = frame.visualizer.density.to_vec();
    cells[index] = value;
    frame.visualizer.density = cells.into();
}

fn plot(style: AudioVisualizerStyle) -> StereoRenderer {
    let plot = StereoRenderer::new(style);
    plot.configure_config(&Config::default());
    plot
}
#[test]
fn cached_spatial_rows_follow_rate_and_bin_count_changes() {
    let mut mapping = SpatialMapping::default();
    // Reuse the mapping through sample-rate and FFT changes, including
    // lengths changing independently of the GUI's requested FFT setting.
    for (rate, frequencies, expected) in [
        (8_000, &[20., 4000.][..], &[Some(127), Some(0)][..]),
        (48_000, &[20., 24_000.][..], &[Some(127), None][..]),
        (
            48_000,
            &[19., 20., 20_000.][..],
            &[None, Some(127), Some(0)][..],
        ),
    ] {
        let mut bins: Vec<_> = frequencies
            .iter()
            .map(|&frequency_hz| SpatialBin {
                frequency_hz,
                pan: -1.0,
                power: 0.001,
            })
            .collect();
        mapping.prepare(rate, &bins);
        assert_eq!(mapping.rows.as_slice(), expected);
        for bin in &mut bins {
            bin.pan = 1.0;
            bin.power = 0.5;
        }
        mapping.prepare(rate, &bins);
        assert_eq!(mapping.rows.as_slice(), expected);
    }
}

#[test]
fn publications_preserve_quantized_straight_color_and_logarithmic_power() {
    for style in [
        AudioVisualizerStyle::StereoDensity,
        AudioVisualizerStyle::SpatialSpectrum,
    ] {
        let plot = plot(style);
        let mut config = Config {
            effect_primary_color: "#ff3300".parse().unwrap(),
            effect_secondary_color: "#ff7700".parse().unwrap(),
            ..Config::default()
        };
        plot.configure_config(&config);
        plot.update(&frame(style));
        let first = publication(&plot).unwrap();
        let gpui::GpuContent::Field {
            width,
            height,
            values,
            params,
            ..
        } = first.content()
        else {
            panic!("analysis must publish a numerical field");
        };
        assert_eq!((*width, *height), field_dimensions(style));
        assert_eq!(values.as_ref(), plot.data.borrow().field());
        assert_eq!(
            params.mapping,
            GpuValueMapping::Logarithmic {
                db_range: config.reactive_db_range(),
            }
        );
        let bytes = field_colors(style, 0xff3300, 0xff7700);
        for (actual, [b, g, r, a]) in first.palette().colors().iter().zip(bytes) {
            assert_eq!(*actual, [r, g, b, a].map(|channel| channel as f32 / 255.0));
        }
        assert_eq!(first.palette().colors()[0][3], 0.0);
        assert!(first.palette().colors()[128][0] > first.palette().colors()[128][2]);
        config.reactive_db_range = Some(50.0);
        plot.configure_config(&config);
        let remapped = publication(&plot).unwrap();
        assert!(!Arc::ptr_eq(&first, &remapped));
        assert!(Arc::ptr_eq(first.palette(), remapped.palette()));
        let gpui::GpuContent::Field {
            values: remapped_values,
            params,
            ..
        } = remapped.content()
        else {
            panic!("analysis must remain a field");
        };
        assert_eq!(values, remapped_values);
        assert_eq!(
            params.mapping,
            GpuValueMapping::Logarithmic { db_range: 50.0 }
        );
        config.effect_primary_color = "#0033ff".parse().unwrap();
        config.effect_secondary_color = "#0077ff".parse().unwrap();
        plot.configure_config(&config);
        let recolored = publication(&plot).unwrap();
        assert!(!Arc::ptr_eq(remapped.palette(), recolored.palette()));
        assert!(recolored.palette().colors()[128][2] > recolored.palette().colors()[128][0]);
        plot.configure_config(&config);
        assert!(Arc::ptr_eq(&recolored, &publication(&plot).unwrap()));
    }
}

fn publication(plot: &StereoRenderer) -> Option<Arc<GpuFrame>> {
    plot.data.borrow().gpu.as_ref().unwrap().snapshot()
}

#[test]
fn frequency_and_energy_balance_have_fixed_coordinates() {
    assert_eq!(spatial_cell(20.0, -1.0, 20_000.0), Some((0, 127)));
    assert_eq!(spatial_cell(20_000.0, 1.0, 20_000.0), Some((255, 0)));
    let (center_x, center_y) = spatial_cell((20.0_f32 * 20_000.0).sqrt(), 0.0, 20_000.0).unwrap();
    assert_eq!(center_x, 128);
    assert!(center_y == 63 || center_y == 64);
    assert_eq!(spatial_cell(20_001.0, 0.0, 20_000.0), None);
    assert_eq!(spatial_cell(19.0, 0.0, 20_000.0), None);
    assert_eq!(spatial_cell(1000.0, f32::NAN, 20_000.0), None);
    assert_eq!(spatial_cell(3000.0, 0.0, 2000.0), None);
}

#[test]
fn spatial_power_keeps_floor_ceiling_finite_filter_and_cell_max() {
    let plot = plot(AudioVisualizerStyle::SpatialSpectrum);
    let mut frame = frame(AudioVisualizerStyle::SpatialSpectrum);
    let cases = [
        (-1.0, -2.0, 1e-14),
        (-0.75, 0.0, 1e-14),
        (-0.5, 1e-16, 1e-14),
        (-0.25, 1e-12, 1e-12),
        (0.0, 0.25, 0.25),
        (0.25, 2.0, 1.0),
        (0.5, f32::NAN, 0.0),
        (0.75, f32::INFINITY, 0.0),
        (1.0, f32::NEG_INFINITY, 0.0),
    ];
    let mut bins: Vec<_> = cases
        .iter()
        .map(|&(pan, power, _)| SpatialBin {
            frequency_hz: 1000.0,
            pan,
            power,
        })
        .collect();
    bins.push(SpatialBin {
        frequency_hz: 1001.0,
        pan: 0.0,
        power: 0.125,
    });
    frame.visualizer.spatial = bins.into();
    plot.update(&frame);
    let data = plot.data.borrow();
    for (pan, _, expected) in cases {
        let (x, y) = spatial_cell(1000.0, pan, 20_000.0).unwrap();
        assert_eq!(data.field[y * SPATIAL_WIDTH + x], expected);
    }
}

#[test]
fn trail_decays_only_in_accepted_sample_time_and_does_not_sum_bins() {
    let plot = plot(AudioVisualizerStyle::SpatialSpectrum);
    let mut frame = frame(AudioVisualizerStyle::SpatialSpectrum);
    frame.visualizer.spatial = vec![frame.visualizer.spatial[0]; 2].into();
    plot.update(&frame);
    let (x, y) = spatial_cell(1000.0, 0.0, 20_000.0).unwrap();
    let index = y * SPATIAL_WIDTH + x;
    assert!((plot.data.borrow().field[index] - 0.001).abs() < 1e-7);
    let published = publication(&plot).unwrap();
    frame.sequence += 1;
    plot.update(&frame);
    assert!(Arc::ptr_eq(&published, &publication(&plot).unwrap()));
    frame.sample_time += Duration::from_millis(50);
    frame.sequence += 1;
    plot.update(&frame);
    assert!(Arc::ptr_eq(&published, &publication(&plot).unwrap()));
    frame.sample_time += Duration::from_millis(500);
    frame.sequence += 1;
    let silent = SpatialBin {
        power: 0.0,
        ..frame.visualizer.spatial[0]
    };
    frame.visualizer.spatial = vec![silent; 2].into();
    plot.update(&frame);
    assert!((plot.data.borrow().field[index] - 0.001 / std::f32::consts::E).abs() < 1e-7);
}

#[test]
fn missing_optional_payload_keeps_field_and_matching_metrics_until_replacement() {
    for style in [
        AudioVisualizerStyle::StereoDensity,
        AudioVisualizerStyle::SpatialSpectrum,
    ] {
        let plot = plot(style);
        let accepted = frame(style);
        plot.update(&accepted);
        let drawing = publication(&plot).unwrap();
        let field = plot.data.borrow().field().to_vec();
        let metrics = plot.data.borrow().stereo_metrics;
        let mut pending = accepted.clone();
        pending.sequence += 1;
        pending.sample_time += Duration::from_secs(1);
        pending.visualizer.density = DensitySnapshot::default();
        pending.visualizer.spatial = Default::default();
        pending.visualizer.correlation = Some(-1.0);
        pending.visualizer.balance = Some(1.0);
        pending.visualizer.side_ratio = Some(1.0);
        plot.update(&pending);
        assert!(Arc::ptr_eq(&drawing, &publication(&plot).unwrap()));
        assert_eq!(plot.data.borrow().field(), field);
        assert_eq!(plot.data.borrow().stereo_metrics, metrics);
        assert_eq!(plot.data.borrow().sample_time, Some(accepted.sample_time));
        assert_eq!(plot.data.borrow().sequence, Some(accepted.sequence));
        pending.visualizer.clone_from(&accepted.visualizer);
        pending.visualizer.correlation = Some(-1.0);
        plot.update(&pending);
        assert_eq!(plot.data.borrow().sample_time, Some(pending.sample_time));
        assert_eq!(plot.data.borrow().sequence, Some(pending.sequence));
        if style == AudioVisualizerStyle::StereoDensity {
            assert_eq!(plot.data.borrow().stereo_metrics[0], Some(-1.0));
        }
        plot.set_visible(false);
        pending.generation += 1;
        pending.visualizer.density = DensitySnapshot::default();
        pending.visualizer.spatial = Default::default();
        plot.update(&pending);
        assert!(publication(&plot).is_none());
    }
}

#[test]
fn generation_demand_settings_and_visibility_invalidate_old_fields() {
    let plot = plot(AudioVisualizerStyle::SpatialSpectrum);
    let mut frame = frame(AudioVisualizerStyle::SpatialSpectrum);
    plot.update(&frame);
    frame.generation += 1;
    frame.visualizer.demand.spatial_spectrum = false;
    plot.update(&frame);
    assert!(publication(&plot).is_none());
    frame.visualizer.demand.spatial_spectrum = true;
    plot.update(&frame);
    assert!(publication(&plot).is_some());
    plot.configure_config(&Config {
        default_visualizer_style: AudioVisualizerStyle::SpatialSpectrum,
        analysis_fft_size: 16384,
        ..Config::default()
    });
    plot.update(&frame);
    assert!(publication(&plot).is_none());
    frame.settings.as_mut().unwrap().fft_size = 16384;
    plot.update(&frame);
    plot.set_visible(false);
    plot.update(&frame);
    assert!(plot.data.borrow().field.is_empty());
    plot.set_visible(true);
    plot.configure_config(&Config {
        default_visualizer_style: AudioVisualizerStyle::StereoDensity,
        ..Config::default()
    });
    plot.update(&frame);
    assert!(publication(&plot).is_none());
    let density = self::frame(AudioVisualizerStyle::StereoDensity);
    plot.update(&density);
    assert!(plot.data.borrow().field.is_empty());
    plot.update(&self::frame(AudioVisualizerStyle::SpatialSpectrum));
    assert_eq!(
        plot.data.borrow().field.len(),
        SPATIAL_WIDTH * SPATIAL_HEIGHT
    );
}

#[test]
fn signal_switch_rejects_old_fields_until_selected_signal_arrives() {
    for style in [
        AudioVisualizerStyle::StereoDensity,
        AudioVisualizerStyle::SpatialSpectrum,
    ] {
        let plot = plot(style);
        let mut input = frame(style);
        plot.update(&input);
        let expected = plot.data.borrow().field().to_vec();
        plot.configure_config(&Config {
            visualization_signal: rivu_format::config::VisualizationSignal::Before,
            ..Config::default()
        });
        plot.update(&input);
        assert!(plot.data.borrow().field().is_empty());
        input.settings.as_mut().unwrap().signal = rivu_format::config::VisualizationSignal::Before;
        plot.update(&input);
        assert_eq!(plot.data.borrow().field(), expected);
    }
}

#[test]
fn density_is_not_auto_normalized_and_unchanged_data_reuses_publication() {
    let plot = plot(AudioVisualizerStyle::StereoDensity);
    let mut frame = frame(AudioVisualizerStyle::StereoDensity);
    set_density_cell(&mut frame, 0, 0.001);
    plot.update(&frame);
    assert_eq!(plot.data.borrow().field()[0], 0.001);
    let published = publication(&plot).unwrap();
    frame.sample_time += Duration::from_millis(100);
    frame.sequence += 1;
    plot.update(&frame);
    assert!(Arc::ptr_eq(&published, &publication(&plot).unwrap()));
    set_density_cell(&mut frame, DENSITY_SIDE * DENSITY_SIDE - 1, 1.0);
    frame.sample_time += Duration::from_millis(100);
    frame.sequence += 1;
    plot.update(&frame);
    assert_eq!(plot.data.borrow().field()[0], 0.001);
    assert_eq!(
        plot.data.borrow().field()[DENSITY_SIDE * DENSITY_SIDE - 1],
        1.0
    );
    assert!(!Arc::ptr_eq(&published, &publication(&plot).unwrap()));
}

#[test]
fn density_panels_share_snapshots_and_release_them_independently() {
    let first = plot(AudioVisualizerStyle::StereoDensity);
    let second = plot(AudioVisualizerStyle::StereoDensity);
    let mut frame = frame(AudioVisualizerStyle::StereoDensity);
    set_density_cell(&mut frame, 0, 0.25);
    first.update(&frame);
    second.update(&frame);
    let old = frame.visualizer.density.clone();
    for plot in [&first, &second] {
        assert_eq!(plot.data.borrow().density.as_ptr(), old.as_ptr());
        assert_eq!(plot.data.borrow().field.capacity(), 0);
    }
    first.set_visible(false);
    assert!(first.data.borrow().density.is_empty());
    assert_eq!(second.data.borrow().density.as_ptr(), old.as_ptr());
    set_density_cell(&mut frame, 0, 0.5);
    frame.sequence += 1;
    frame.sample_time += Duration::from_millis(100);
    first.update(&frame);
    second.update(&frame);
    assert!(first.data.borrow().density.is_empty());
    assert_eq!(second.data.borrow().field()[0], 0.5);
    assert_eq!(
        second.data.borrow().density.as_ptr(),
        frame.visualizer.density.as_ptr(),
    );
    assert_eq!(old[0], 0.25);
}

#[test]
fn shared_panel_slot_retains_one_frame_until_replacement_or_clear() {
    let plot = plot(AudioVisualizerStyle::StereoDensity);
    let sibling = plot.clone();
    let mut frame = frame(AudioVisualizerStyle::StereoDensity);
    plot.update(&frame);
    let slot = Arc::clone(plot.data.borrow().gpu.as_ref().unwrap());
    assert!(Arc::ptr_eq(
        &slot,
        sibling.data.borrow().gpu.as_ref().unwrap()
    ));
    let old = Arc::downgrade(&publication(&plot).unwrap());
    set_density_cell(&mut frame, 0, 1.0);
    frame.sample_time += Duration::from_millis(100);
    frame.sequence += 1;
    plot.update(&frame);
    assert!(old.upgrade().is_none());
    assert!(Arc::ptr_eq(
        &publication(&plot).unwrap(),
        &publication(&sibling).unwrap()
    ));
    let latest = Arc::downgrade(&publication(&plot).unwrap());
    plot.set_visible(false);
    assert!(slot.snapshot().is_some());
    assert!(latest.upgrade().is_some());
    assert!(sibling.data.borrow().density.is_empty());
    plot.set_visible(true);
    assert!(Arc::ptr_eq(
        &slot.snapshot().unwrap(),
        &latest.upgrade().unwrap()
    ));
    plot.update(&frame);
    assert!(slot.snapshot().is_some());
    assert!(Arc::ptr_eq(&slot, plot.data.borrow().gpu.as_ref().unwrap()));
    assert!(latest.upgrade().is_none());
    plot.clear();
    assert!(slot.snapshot().is_none());
}

#[test]
fn restored_field_survives_rejected_replacement_until_publication_succeeds() {
    for style in [
        AudioVisualizerStyle::StereoDensity,
        AudioVisualizerStyle::SpatialSpectrum,
    ] {
        let plot = plot(style);
        let mut frame = frame(style);
        plot.update(&frame);
        let retained = publication(&plot).unwrap();
        plot.set_visible(false);
        plot.set_visible(true);
        plot.data.borrow_mut().db_range = f32::NAN;
        frame.sequence += 1;
        frame.sample_time += Duration::from_millis(100);
        plot.update(&frame);
        assert!(plot.data.borrow().publication_pending);
        assert!(Arc::ptr_eq(&retained, &publication(&plot).unwrap()));
        assert_eq!(
            plot.data.borrow().display_db_range(),
            Config::default().reactive_db_range()
        );
        plot.data.borrow_mut().db_range = 70.0;
        plot.update(&frame);
        assert!(!plot.data.borrow().publication_pending);
        assert!(!Arc::ptr_eq(&retained, &publication(&plot).unwrap()));
        assert_eq!(plot.data.borrow().display_db_range(), 70.0);
    }
}

#[test]
fn invalid_mapping_revokes_content_and_waits_for_reconfiguration() {
    let plot = plot(AudioVisualizerStyle::StereoDensity);
    let mut frame = frame(AudioVisualizerStyle::StereoDensity);
    plot.update(&frame);
    {
        let mut data = plot.data.borrow_mut();
        data.db_range = f32::NAN;
        data.publish();
        assert!(data.gpu_error_reported);
        assert!(data.publication_pending);
    }
    assert!(publication(&plot).is_none());
    for _ in 0..4 {
        frame.sample_time += Duration::from_millis(100);
        frame.sequence += 1;
        let value = frame.sequence as f32 * 0.001;
        set_density_cell(&mut frame, 0, value);
        plot.update(&frame);
        assert!(publication(&plot).is_none());
    }
    plot.configure_config(&Config::default());
    assert!(publication(&plot).is_some());
    assert!(!plot.data.borrow().gpu_error_reported);
    assert!(!plot.data.borrow().publication_pending);
}

// Real admission failure exercises recovery without forcing an allocation failure.
fn undersized_slot(palette: Arc<GpuPalette>) -> Arc<GpuState> {
    let limits = GpuLimits {
        max_palette_colors: FIELD_COLOR_COUNT,
        ..GpuLimits::default()
    };
    let empty = GpuFrame::field(
        0,
        0,
        &[],
        palette,
        GpuFieldParams {
            mapping: GpuValueMapping::Logarithmic { db_range: 80.0 },
        },
        limits,
    )
    .unwrap();
    GpuState::new(empty, limits).unwrap()
}

#[test]
fn failed_publication_recovers_same_or_equal_new_input_without_reaccepting_values() {
    for (style, advance) in [
        (AudioVisualizerStyle::StereoDensity, false),
        (AudioVisualizerStyle::SpatialSpectrum, false),
        (AudioVisualizerStyle::StereoDensity, true),
        (AudioVisualizerStyle::SpatialSpectrum, true),
    ] {
        let plot = plot(style);
        let mut frame = frame(style);
        let usable = {
            let mut data = plot.data.borrow_mut();
            let rejected = undersized_slot(Arc::clone(data.palette.as_ref().unwrap()));
            data.gpu.replace(rejected).unwrap()
        };
        plot.update(&frame);
        assert!(publication(&plot).is_none());
        let values = plot.data.borrow().field().to_vec();
        for _ in 0..4 {
            plot.update(&frame);
            assert!(publication(&plot).is_none());
            let data = plot.data.borrow();
            assert_eq!(data.sequence, Some(frame.sequence));
            assert_eq!(data.sample_time, Some(frame.sample_time));
            assert_eq!(data.field(), values.as_slice());
        }
        {
            let mut data = plot.data.borrow_mut();
            assert!(data.gpu_error_reported);
            assert!(data.publication_pending);
            data.gpu = Some(usable);
        }
        if advance {
            frame.sequence += 1;
            frame.sample_time += Duration::from_millis(50);
        }
        // Retry both before the sequence early return and after final-field equality.
        plot.update(&frame);
        let published = publication(&plot).unwrap();
        let data = plot.data.borrow();
        assert_eq!(data.sequence, Some(frame.sequence));
        assert_eq!(data.sample_time, Some(frame.sample_time));
        assert_eq!(data.field(), values.as_slice());
        assert!(!data.publication_pending);
        assert!(!data.gpu_error_reported);
        let gpui::GpuContent::Field { values: actual, .. } = published.content() else {
            panic!("analysis must publish accepted numerical values");
        };
        assert_eq!(actual.as_ref(), values.as_slice());
        drop(data);
        plot.update(&frame);
        assert!(Arc::ptr_eq(&published, &publication(&plot).unwrap()));
    }
}

#[test]
fn hidden_analysis_releases_fields_without_recoloring_or_consuming_audio() {
    for style in [
        AudioVisualizerStyle::StereoDensity,
        AudioVisualizerStyle::SpatialSpectrum,
    ] {
        let plot = plot(style);
        plot.update(&frame(style));
        assert!(!plot.data.borrow().field().is_empty());
        let retained = publication(&plot).unwrap();
        plot.set_visible(false);
        assert_eq!(plot.data.borrow().field.capacity(), 0);
        assert!(plot.data.borrow().density.is_empty());
        assert_eq!(plot.data.borrow().spatial_next.capacity(), 0);
        assert_eq!(plot.data.borrow().spatial_mapping.rows.capacity(), 0);
        plot.configure_config(&Config {
            default_visualizer_style: style,
            reactive_db_range: Some(50.0),
            ..Config::default()
        });
        plot.update(&frame(style));
        assert!(Arc::ptr_eq(&retained, &publication(&plot).unwrap()));
        assert_eq!(plot.data.borrow().field.capacity(), 0);
        plot.set_visible(true);
        assert!(!Arc::ptr_eq(&retained, &publication(&plot).unwrap()));
        assert_eq!(plot.data.borrow().display_db_range(), 50.0);
        assert_eq!(plot.data.borrow().field.capacity(), 0);
        assert!(plot.data.borrow().density.is_empty());
        plot.update(&frame(style));
        assert!(publication(&plot).is_some());
        assert!(!Arc::ptr_eq(&retained, &publication(&plot).unwrap()));
        plot.set_visible(false);
        plot.clear();
        assert!(publication(&plot).is_none());
    }
}

#[test]
fn hidden_range_change_remaps_retained_density_and_spatial_on_paused_reveal() {
    for style in [
        AudioVisualizerStyle::StereoDensity,
        AudioVisualizerStyle::SpatialSpectrum,
    ] {
        let plot = plot(style);
        let mut audio = frame(style);
        if style == AudioVisualizerStyle::StereoDensity {
            set_density_cell(&mut audio, 0, 0.25);
        }
        plot.update(&audio);
        audio.sequence += 1;
        audio.sample_time += Duration::from_millis(100);
        if style == AudioVisualizerStyle::StereoDensity {
            set_density_cell(&mut audio, 0, 0.125);
        }
        set_spatial_bin(&mut audio, 1.0, 0.0001);
        plot.update(&audio);
        // Spatial's displayed field contains the decaying previous peak,
        // not merely the latest frame's bins. It is the remapping authority.
        let retained = publication(&plot).unwrap();
        let gpui::GpuContent::Field { values, .. } = retained.content() else {
            panic!("expected retained numerical field");
        };
        if style == AudioVisualizerStyle::SpatialSpectrum {
            let (x, y) = spatial_cell(1000.0, 0.0, high_frequency(audio.sample_rate)).unwrap();
            assert!(values[y * SPATIAL_WIDTH + x] > 0.0001);
        }
        plot.set_visible(false);
        let mut config = Config {
            reactive_db_range: Some(50.0),
            ..Config::default()
        };
        plot.configure_config(&config);
        assert!(Arc::ptr_eq(&retained, &publication(&plot).unwrap()));
        // No update call: paused coordination reveals without new audio.
        plot.set_visible(true);
        let remapped = publication(&plot).unwrap();
        let gpui::GpuContent::Field {
            values: remapped_values,
            params,
            ..
        } = remapped.content()
        else {
            panic!("expected remapped numerical field");
        };
        assert_eq!(values, remapped_values);
        assert_eq!(
            params.mapping,
            GpuValueMapping::Logarithmic { db_range: 50.0 }
        );
        assert!(Arc::ptr_eq(retained.palette(), remapped.palette()));
        {
            let data = plot.data.borrow();
            assert_eq!(data.display_db_range(), 50.0);
            assert!(data.field().is_empty());
            assert_eq!(data.field.capacity(), 0);
            assert_eq!(data.spatial_next.capacity(), 0);
            assert_eq!(data.spatial_mapping.rows.capacity(), 0);
            assert_eq!(data.sample_time, None);
            assert_eq!(data.sequence, None);
            assert!(!data.publication_pending);
        }
        // Repeated paused syncs neither advance powers nor republish.
        for _ in 0..3 {
            plot.set_visible(true);
            plot.configure_config(&config);
            assert!(Arc::ptr_eq(&remapped, &publication(&plot).unwrap()));
        }
        // Material-only configuration still republishes frozen powers.
        config.effect_primary_color = "#0033ff".parse().unwrap();
        plot.configure_config(&config);
        let recolored = publication(&plot).unwrap();
        let gpui::GpuContent::Field {
            values: recolored_values,
            ..
        } = recolored.content()
        else {
            panic!("expected recolored numerical field");
        };
        assert_eq!(values, recolored_values);
        assert!(!Arc::ptr_eq(remapped.palette(), recolored.palette()));
        assert_eq!(plot.data.borrow().sample_time, None);
        audio.sequence += 1;
        audio.sample_time += Duration::from_secs(1);
        if style == AudioVisualizerStyle::StereoDensity {
            set_density_cell(&mut audio, 0, 0.5);
        }
        set_spatial_bin(&mut audio, -1.0, 0.5);
        plot.update(&audio);
        let resumed = publication(&plot).unwrap();
        let gpui::GpuContent::Field {
            values: resumed_values,
            params,
            ..
        } = resumed.content()
        else {
            panic!("expected resumed numerical field");
        };
        assert_eq!(
            params.mapping,
            GpuValueMapping::Logarithmic { db_range: 50.0 }
        );
        assert_eq!(resumed_values.as_ref(), plot.data.borrow().field());
        assert_ne!(resumed_values, values);
        assert_eq!(plot.data.borrow().sample_time, Some(audio.sample_time));
        assert!(!plot.data.borrow().retained);
        plot.update(&audio);
        assert!(Arc::ptr_eq(&resumed, &publication(&plot).unwrap()));
    }
}

#[test]
fn hidden_range_round_trip_reuses_publication_and_visible_round_trip_remaps() {
    for style in [
        AudioVisualizerStyle::StereoDensity,
        AudioVisualizerStyle::SpatialSpectrum,
    ] {
        let plot = plot(style);
        plot.update(&frame(style));
        let original = publication(&plot).unwrap();
        plot.set_visible(false);
        let mut config = Config {
            reactive_db_range: Some(50.0),
            ..Config::default()
        };
        plot.configure_config(&config);
        config.reactive_db_range = None;
        plot.configure_config(&config);
        plot.set_visible(true);
        assert!(Arc::ptr_eq(&original, &publication(&plot).unwrap()));
        assert!(!plot.data.borrow().publication_pending);
        assert_eq!(
            plot.data.borrow().display_db_range(),
            config.reactive_db_range()
        );
        config.reactive_db_range = Some(50.0);
        plot.configure_config(&config);
        assert_eq!(plot.data.borrow().display_db_range(), 50.0);
        config.reactive_db_range = None;
        plot.configure_config(&config);
        let returned = publication(&plot).unwrap();
        assert!(!Arc::ptr_eq(&original, &returned));
        let gpui::GpuContent::Field {
            values: original_values,
            ..
        } = original.content()
        else {
            panic!("expected original numerical field");
        };
        let gpui::GpuContent::Field { values, params, .. } = returned.content() else {
            panic!("expected returned numerical field");
        };
        assert_eq!(values, original_values);
        assert_eq!(
            params.mapping,
            GpuValueMapping::Logarithmic {
                db_range: config.reactive_db_range()
            }
        );
        assert_eq!(
            plot.data.borrow().display_db_range(),
            config.reactive_db_range()
        );
        assert!(plot.data.borrow().field().is_empty());
        assert_eq!(plot.data.borrow().sample_time, None);
    }
}

#[test]
fn simultaneous_analysis_styles_keep_independent_retained_slots() {
    let density = plot(AudioVisualizerStyle::StereoDensity);
    let spatial = plot(AudioVisualizerStyle::SpatialSpectrum);
    let mut frame = frame(AudioVisualizerStyle::StereoDensity);
    frame.visualizer.demand.spatial_spectrum = true;
    frame.visualizer.demand.band_energy = true;
    set_density_cell(&mut frame, 0, 0.25);
    density.update(&frame);
    spatial.update(&frame);
    assert_eq!(density.data.borrow().field()[0], 0.25);
    assert!(spatial.data.borrow().field.iter().any(|value| *value > 0.0));
    let density_slot = Arc::clone(density.data.borrow().gpu.as_ref().unwrap());
    let spatial_publication = publication(&spatial).unwrap();
    let config = Config {
        default_visualizer_style: AudioVisualizerStyle::FractalFlow,
        ..Config::default()
    };
    assert!(!density.configure_config(&config));
    assert!(!spatial.configure_config(&config));
    density.set_visible(false);
    assert!(density_slot.snapshot().is_some());
    assert_eq!(density.data.borrow().field.capacity(), 0);
    assert!(Arc::ptr_eq(
        &spatial_publication,
        &publication(&spatial).unwrap()
    ));
    frame.sequence += 1;
    frame.sample_time += Duration::from_millis(50);
    set_spatial_bin(&mut frame, 0.0, 0.1);
    density.update(&frame);
    spatial.update(&frame);
    assert!(publication(&density).is_some());
    assert!(!Arc::ptr_eq(
        &spatial_publication,
        &publication(&spatial).unwrap()
    ));
}
