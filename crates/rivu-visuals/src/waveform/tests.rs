#[test]
fn streamed_chunks_publish_before_completion_and_never_overwrite_newer_live_bins() {
    let mut waveform = Waveform::test_preview(frame(vec![Some(1.0), None]));
    let (request, _) = waveform.start_full(DecoderHint::Auto);
    let mut live = frame(vec![Some(0.25), None]);
    live.revision = 2;
    live.bin_revisions = vec![2, 0];
    live.bin_epochs = vec![2, 0];
    *waveform.shared.write() = live;
    assert!(waveform.update_full(request, &frame(vec![Some(1.0), Some(0.75)])));
    assert!(
        waveform.manual.is_some(),
        "a chunk does not retire the physical request"
    );
    assert!(!waveform.full.as_ref().unwrap().frame.complete);
    assert_eq!(
        waveform.full.as_ref().unwrap().frame.peaks,
        [Some(0.25), Some(0.75)]
    );
    assert!(waveform.update_full(request, &frame(vec![Some(0.9), Some(0.5)])));
    assert_eq!(
        waveform.full.as_ref().unwrap().frame.peaks,
        [Some(0.25), Some(0.5)]
    );
    waveform.cancel_pending();
    assert!(!waveform.update_full(request, &frame(vec![Some(1.0); 2])));
    assert_eq!(
        waveform.full.as_ref().unwrap().frame.peaks,
        [Some(0.25), Some(0.5)]
    );
}

#[test]
fn full_paint_releases_shared_lock_and_global_off_retains_statistics() {
    let mut waveform = Waveform::test_preview(frame(vec![Some(0.25); 2]));
    let source = Rc::clone(waveform.source.as_ref().unwrap());
    let (generation, _) = waveform.start_full(DecoderHint::Auto);
    assert!(waveform.finish_full(generation, Ok(frame(vec![Some(0.75); 2]))));
    let selected = waveform.paint_frame(&source, Some(generation)).unwrap();
    assert!(matches!(&selected, PaintFrame::Full(_)));
    assert!(
        waveform.shared.try_write().is_some(),
        "independent full pooling must not lock playback"
    );
    drop(selected);
    advance_request_epoch(&mut waveform.shared.write());
    assert!(waveform.paint_frame(&source, Some(generation)).is_some());
    let selected = waveform.paint_frame(&source, None).unwrap();
    let PaintFrame::Progressive(frame) = &selected else {
        panic!("progressive scene must continue borrowing playback");
    };
    assert_eq!(frame.peaks, [Some(0.25); 2]);
    assert!(
        waveform.shared.try_write().is_none(),
        "progressive paint borrows without copying"
    );
    drop(selected);
    assert!(waveform.shared.try_write().is_some());
}

#[test]
fn equivalent_panels_share_columns_and_revision_publications_then_fork() {
    let palette_id = rivu_format::config::VisualizationPalette::Deadbeef;
    let palette = super::super::palette::active_palette_lut(palette_id);
    let mut data = frame(vec![Some(0.25), None, Some(0.0)]);
    let mut plot = WaveformPlot::default();
    plot.columns(1, 100, &data);
    plot.columns(2, 100, &data);
    assert!(Rc::ptr_eq(&plot.columns[&1].data, &plot.columns[&2].data));
    let initial = plot.publication(1, palette_id, &palette).unwrap().unwrap();
    let sibling = plot.publication(2, palette_id, &palette).unwrap().unwrap();
    assert!(Arc::ptr_eq(&initial, &sibling));

    data.revision += 1;
    plot.columns(1, 200, &data);
    plot.columns(2, 100, &data);
    assert!(Rc::ptr_eq(&plot.columns[&1].data, &plot.columns[&2].data));
    let revised = plot.publication(2, palette_id, &palette).unwrap().unwrap();
    assert!(Arc::ptr_eq(&initial, &revised));

    let mapping = WaveformMapping {
        rms_gain: 2.0,
        peak_gain: 2.0,
        peak_gamma: 1.0,
    };
    plot.mapped_columns(1, 100, &data, mapping);
    assert!(!Rc::ptr_eq(&plot.columns[&1].data, &plot.columns[&2].data));
    assert_ne!(plot.columns[&1].data.values, plot.columns[&2].data.values);
    let unchanged = plot.publication(2, palette_id, &palette).unwrap().unwrap();
    assert!(Arc::ptr_eq(&initial, &unchanged));
    plot.columns(1, 1, &data);
    assert_eq!(plot.columns[&1].data.values.len(), 1);
    assert_eq!(plot.columns[&2].data.values.len(), 3);
}

#[test]
fn mapping_changes_reuse_zero_and_saturated_output_but_fork_changed_values() {
    let palette_id = rivu_format::config::VisualizationPalette::Deadbeef;
    let palette = super::super::palette::active_palette_lut(palette_id);
    let data = frame(vec![Some(0.0), Some(1.0), None]);
    for with_sibling in [false, true] {
        let mut plot = WaveformPlot::default();
        plot.columns(1, 3, &data);
        if with_sibling {
            plot.columns(2, 3, &data);
        }
        let initial = plot.publication(1, palette_id, &palette).unwrap().unwrap();
        let boosted = WaveformMapping {
            rms_gain: 2.0,
            peak_gain: 2.0,
            peak_gamma: 0.5,
        };
        plot.mapped_columns(1, 3, &data, boosted);
        let unchanged = plot.publication(1, palette_id, &palette).unwrap().unwrap();
        assert!(Arc::ptr_eq(&initial, &unchanged));
        assert!(plot.columns[&1].key.mapping == boosted);
        if with_sibling {
            assert!(plot.columns[&1].key.mapping != plot.columns[&2].key.mapping);
            assert!(Rc::ptr_eq(&plot.columns[&1].data, &plot.columns[&2].data));
        }

        let attenuated = WaveformMapping {
            rms_gain: 0.5,
            peak_gain: 0.5,
            peak_gamma: 1.0,
        };
        plot.mapped_columns(1, 3, &data, attenuated);
        let changed = plot.publication(1, palette_id, &palette).unwrap().unwrap();
        assert!(!Arc::ptr_eq(&initial, &changed));
        assert!(plot.columns[&1].key.mapping == attenuated);
        assert_eq!(plot.columns[&1].data.values[0].left_peak, Some(0.0));
        assert_eq!(plot.columns[&1].data.values[1].left_peak, Some(0.5));
        assert_eq!(plot.columns[&1].data.values[2].left_peak, None);
        if with_sibling {
            assert!(!Rc::ptr_eq(&plot.columns[&1].data, &plot.columns[&2].data));
            assert_eq!(plot.columns[&2].data.values[1].left_peak, Some(1.0));
            let sibling = plot.publication(2, palette_id, &palette).unwrap().unwrap();
            assert!(Arc::ptr_eq(&initial, &sibling));
        }
    }
}

#[test]
fn removing_a_sibling_retains_only_the_live_shared_owner() {
    let palette_id = rivu_format::config::VisualizationPalette::Deadbeef;
    let palette = super::super::palette::active_palette_lut(palette_id);
    let data = frame(vec![Some(0.25); 4]);
    let mut plot = WaveformPlot::default();
    plot.columns(1, 4, &data);
    plot.columns(2, 4, &data);
    let scene = plot.publication(1, palette_id, &palette).unwrap().unwrap();
    let publication = Arc::downgrade(&scene);
    let columns = Rc::downgrade(&plot.columns[&1].data);
    drop(scene);
    plot.retain_panels(|id| id == 2);
    assert!(columns.upgrade().is_some());
    let sibling = plot.publication(2, palette_id, &palette).unwrap().unwrap();
    assert!(Arc::ptr_eq(&publication.upgrade().unwrap(), &sibling));
    drop(sibling);
    plot.retain_panels(|_| false);
    assert!(columns.upgrade().is_none());
    assert!(publication.upgrade().is_none());
}

#[test]
fn same_revision_different_sources_and_full_results_do_not_alias() {
    let palette_id = rivu_format::config::VisualizationPalette::Deadbeef;
    let palette = super::super::palette::active_palette_lut(palette_id);
    let data = frame(vec![Some(0.25); 2]);
    let mut other = frame(vec![Some(0.25); 2]);
    other.path = Some("other.flac".into());
    let mut plot = WaveformPlot::default();
    plot.columns(1, 2, &data);
    let progressive = plot.publication(1, palette_id, &palette).unwrap().unwrap();
    plot.columns(2, 2, &other);
    assert!(!Rc::ptr_eq(&plot.columns[&1].data, &plot.columns[&2].data));
    let other_scene = plot.publication(2, palette_id, &palette).unwrap().unwrap();
    assert!(!Arc::ptr_eq(&progressive, &other_scene));
    other.path = data.path.clone();
    other.decoder_hint = DecoderHint::Ffmpeg;
    plot.columns(2, 2, &other);
    assert!(!Rc::ptr_eq(&plot.columns[&1].data, &plot.columns[&2].data));

    let source = Rc::new(Source::from_frame(&data).unwrap());
    let mut full = FullPreview {
        source,
        generation: 1,
        live_generation: data.source_generation,
        progressive_revision: data.revision,
        baseline_revision: data.revision,
        identity: data.identity,
        frame: frame(vec![Some(0.25); 2]),
    };
    let mapping = WaveformMapping {
        rms_gain: 1.0,
        peak_gain: 1.0,
        peak_gamma: 1.0,
    };
    plot.columns_for_frame(
        2,
        2,
        &full.frame,
        DisplayIdentity::Full(full.generation),
        mapping,
    );
    plot.columns_for_frame(
        3,
        2,
        &full.frame,
        DisplayIdentity::Full(full.generation),
        mapping,
    );
    assert!(!Rc::ptr_eq(&plot.columns[&1].data, &plot.columns[&2].data));
    assert!(Rc::ptr_eq(&plot.columns[&2].data, &plot.columns[&3].data));
    let full_scene = plot.publication(2, palette_id, &palette).unwrap().unwrap();
    assert!(!Arc::ptr_eq(&progressive, &full_scene));

    // Rolling PCM may update the preview without changing pooled values.
    // The cache must not hold the full payload or discard its publication.
    full.frame.revision += 1;
    plot.columns_for_frame(
        2,
        2,
        &full.frame,
        DisplayIdentity::Full(full.generation),
        mapping,
    );
    let rolling_scene = plot.publication(2, palette_id, &palette).unwrap().unwrap();
    assert!(Arc::ptr_eq(&full_scene, &rolling_scene));

    // A replacement scan is a different result even at the same revision.
    full.generation += 1;
    plot.columns_for_frame(
        2,
        2,
        &full.frame,
        DisplayIdentity::Full(full.generation),
        mapping,
    );
    let replacement_scene = plot.publication(2, palette_id, &palette).unwrap().unwrap();
    assert!(!Arc::ptr_eq(&rolling_scene, &replacement_scene));
}

#[test]
fn removed_panels_retire_without_repainting() {
    let mut plot = WaveformPlot::default();
    let data = frame(vec![Some(0.25); 100]);
    let palette = super::super::palette::active_palette_lut(
        rivu_format::config::VisualizationPalette::Deadbeef,
    );
    plot.columns(1, 100, &data);
    let scene = plot
        .publication(
            1,
            rivu_format::config::VisualizationPalette::Deadbeef,
            &palette,
        )
        .unwrap()
        .unwrap();
    let publication = Arc::downgrade(&scene);
    plot.retain_panels(|_| false);
    assert!(plot.columns.is_empty());
    assert!(
        publication.upgrade().is_some(),
        "a captured scene must survive panel removal"
    );
    drop(scene);
    assert!(publication.upgrade().is_none());
}

#[test]
fn unchanged_columns_reuse_publication_across_resize_and_revisions() {
    let palette_id = rivu_format::config::VisualizationPalette::Deadbeef;
    let palette = super::super::palette::active_palette_lut(palette_id);
    let mut data = frame(vec![Some(0.25), None, Some(0.0)]);
    let mut plot = WaveformPlot::default();
    plot.columns(1, 100, &data);
    let initial = plot.publication(1, palette_id, &palette).unwrap().unwrap();
    // Widths above the source bin count, height and position only change placement.
    plot.columns(1, 200, &data);
    let resized = plot.publication(1, palette_id, &palette).unwrap().unwrap();
    assert!(Arc::ptr_eq(&initial, &resized));
    data.revision += 1;
    plot.columns(1, 200, &data);
    let revised = plot.publication(1, palette_id, &palette).unwrap().unwrap();
    assert!(
        Arc::ptr_eq(&initial, &revised),
        "missing values must compare as unchanged"
    );
    data.left_peaks[1] = Some(0.0);
    data.revision += 1;
    plot.columns(1, 200, &data);
    let silence = plot.publication(1, palette_id, &palette).unwrap().unwrap();
    assert!(
        !Arc::ptr_eq(&initial, &silence),
        "known silence differs from missing"
    );
    plot.columns(1, 1, &data);
    let pooled = plot.publication(1, palette_id, &palette).unwrap().unwrap();
    assert!(!Arc::ptr_eq(&silence, &pooled));
    plot.clear_cache();
    plot.columns(1, 1, &data);
    let switched = plot.publication(1, palette_id, &palette).unwrap().unwrap();
    assert!(
        !Arc::ptr_eq(&pooled, &switched),
        "source/full switches invalidate"
    );
}

#[test]
fn unknown_silence_and_partially_known_transitions_control_publication() {
    let palette_id = rivu_format::config::VisualizationPalette::Deadbeef;
    let palette = super::super::palette::active_palette_lut(palette_id);
    let mut plot = WaveformPlot::default();
    let mut data = frame(vec![None; 2]);
    let mapping = WaveformMapping {
        rms_gain: 1.0,
        peak_gain: 1.0,
        peak_gamma: 1.0,
    };
    for known in [None, Some(0.0), None, Some(0.5), None] {
        data.right_peaks[1] = known;
        data.revision += 1;
        plot.mapped_columns(1, 2, &data, mapping);
        plot.mapped_columns(2, 2, &data, mapping);
        assert!(Rc::ptr_eq(&plot.columns[&1].data, &plot.columns[&2].data));
        let published = plot.publication(1, palette_id, &palette).unwrap();
        assert_eq!(published.is_some(), known.is_some());
        let sibling = plot.publication(2, palette_id, &palette).unwrap();
        assert_eq!(sibling.is_some(), known.is_some());
        if let (Some(published), Some(sibling)) = (&published, &sibling) {
            assert!(Arc::ptr_eq(published, sibling));
        }
        if let Some(published) = published {
            let gpui::GpuContent::Waveform { columns, .. } = published.content() else {
                panic!("expected waveform");
            };
            assert!(columns[0].levels.iter().all(|level| level.is_nan()));
            assert!(columns[1].levels[..3].iter().all(|level| level.is_nan()));
            assert_eq!(columns[1].levels[3], known.unwrap());
            let repeated = plot.publication(1, palette_id, &palette).unwrap().unwrap();
            assert!(Arc::ptr_eq(&published, &repeated));
        } else {
            assert!(plot.columns[&1].data.publication.borrow().is_none());
            assert!(plot.publication(1, palette_id, &palette).unwrap().is_none());
        }
    }
}

#[test]
fn numerical_publication_preserves_asymmetric_stereo_and_mono_duplication() {
    let palette_id = rivu_format::config::VisualizationPalette::Deadbeef;
    let palette = super::super::palette::active_palette_lut(palette_id);
    let mut data = frame(vec![Some(0.25), None]);
    data.left_rms[0] = Some(0.2);
    data.left_peaks[0] = Some(0.4);
    data.right_rms[0] = Some(0.6);
    data.right_peaks[0] = Some(0.8);
    let mut plot = WaveformPlot::default();
    plot.columns(1, 2, &data);
    let stereo = plot.publication(1, palette_id, &palette).unwrap().unwrap();
    let gpui::GpuContent::Waveform { columns, params } = stereo.content() else {
        panic!("expected waveform");
    };
    assert_eq!(
        columns[0].levels,
        [
            waveform_level(0.2, 1.0, 0.86),
            0.4,
            waveform_level(0.6, 1.0, 0.86),
            0.8,
        ]
    );
    assert!(columns[1].levels.iter().all(|value| value.is_nan()));
    assert_eq!(params.palette_start, 0.0);

    data.left_rms.clear();
    data.left_peaks.clear();
    data.left_rms_counts.clear();
    data.right_rms.clear();
    data.right_peaks.clear();
    data.right_rms_counts.clear();
    data.revision += 1;
    plot.columns(1, 2, &data);
    let mono = plot.publication(1, palette_id, &palette).unwrap().unwrap();
    let gpui::GpuContent::Waveform { columns, .. } = mono.content() else {
        panic!("expected waveform");
    };
    assert_eq!(
        columns[0].levels,
        [
            waveform_level(0.25, 1.0, 0.86),
            0.25,
            waveform_level(0.25, 1.0, 0.86),
            0.25,
        ]
    );
}

use super::test_support::{frame, track};
use super::*;
#[test]
fn seek_seconds_clamps_drag_to_timeline_bounds() {
    assert_eq!(seek_seconds(px(8.0), px(8.0), px(100.0), 10.0), 0.0);
    assert_eq!(seek_seconds(px(58.0), px(8.0), px(100.0), 10.0), 5.0);
    assert_eq!(seek_seconds(px(108.0), px(8.0), px(100.0), 10.0), 10.0);
    assert_eq!(seek_seconds(px(200.0), px(8.0), px(100.0), 10.0), 10.0);
    assert_eq!(seek_seconds(px(-20.0), px(8.0), px(100.0), 10.0), 0.0);
}

#[test]
fn collapsed_waveform_geometry_cannot_produce_a_seek() {
    let position = point(px(60.0), px(5.0));
    let bounds = Bounds::new(point(px(10.0), px(0.0)), size(px(100.0), px(20.0)));
    let mut interaction = WaveformInteraction {
        panels: HashMap::from([(1, (bounds, Some(20.0)))]),
        active_panel: Some(1),
        seek_duration: Some(20.0),
    };
    assert_eq!(interaction.seek_seconds(position, None), Some(10.0));
    for size in [size(px(0.0), px(20.0)), size(px(100.0), px(0.0))] {
        interaction
            .panels
            .insert(1, (Bounds::new(bounds.origin, size), Some(20.0)));
        assert_eq!(interaction.seek_seconds(position, None), None);
    }
    interaction.panels.insert(1, (bounds, Some(20.0)));
    assert_eq!(interaction.seek_seconds(position, Some(1)), Some(10.0));
}

/// A session disable publishes a new request epoch; re-enabling publishes nothing.
fn advance_request_epoch(frame: &mut WaveformFrame) {
    frame.request_epoch = frame.request_epoch.wrapping_add(1);
}

fn geometry_frame(
    peaks: Vec<Option<f32>>,
    bin_frames: u128,
    bin_count: u64,
    sample_rate: u32,
) -> WaveformFrame {
    let mut result = frame(peaks);
    result.bin_frames = bin_frames;
    result.bin_count = bin_count;
    result.span_seconds =
        result.peaks.len() as f64 * bin_frames as f64 / bin_count as f64 / f64::from(sample_rate);
    result.duration = Some(result.span_seconds);
    result.identity = Some(WaveformIdentity {
        content: None,
        sample_rate,
    });
    result
}

fn amplitudes(columns: &[WaveformColumn]) -> Vec<Option<f32>> {
    columns.iter().map(|column| column.left_peak).collect()
}

#[test]
fn resized_columns_preserve_transients_and_track_wide_peak_ratios() {
    let frame = frame(vec![Some(0.0), Some(0.5), Some(2.0), Some(0.25), Some(0.0)]);
    let mut plot = WaveformPlot::default();
    let fine = amplitudes(plot.columns(2, 5, &frame));
    assert_eq!(fine[0], Some(0.0));
    assert_eq!(fine[2], Some(1.0));
    assert_eq!(fine[4], Some(0.0));
    assert!(fine[3].unwrap() < fine[1].unwrap());
    assert!(fine[1].unwrap() < fine[2].unwrap());
    assert_eq!(
        amplitudes(plot.columns(1, 2, &frame)),
        vec![fine[1], fine[2]]
    );
    assert_eq!(plot.columns(1, 1, &frame)[0].left_peak, Some(1.0));
    assert_eq!(amplitudes(plot.columns(2, 5, &frame)), fine);
}

#[test]
fn pooled_rms_weights_boundary_counts_and_matching_channel_fallbacks() {
    let mut data = frame(vec![Some(0.0), Some(1.0), None, Some(0.0), Some(1.0)]);
    data.rms_counts = vec![3, 1, 100, 2, 0];
    data.left_rms.clear();
    // A missing channel RMS uses the mono values and their counts together.
    data.left_rms_counts = vec![999; 5];
    data.right_rms = vec![Some(1.0), Some(0.0), None, Some(0.0), Some(1.0)];
    data.right_rms_counts = vec![1, 3, 100, 2, 0];
    let mut plot = WaveformPlot::default();
    let columns = plot.columns(1, 2, &data);
    let expected = waveform_level(0.5, 1.0, 0.86);
    assert_eq!(columns[0].left_rms, Some(expected));
    assert_eq!(columns[0].right_rms, Some(expected));
    // Unknown and zero-count bins contribute no weight; known silence does.
    assert_eq!(columns[1].left_rms, Some(0.0));
    assert_eq!(columns[1].right_rms, Some(0.0));
    assert!(columns.iter().all(|column| column.left_peak == Some(1.0)));
    assert!(columns.iter().all(|column| column.right_peak == Some(1.0)));
}

#[test]
fn low_amplitude_rms_stays_within_peak_after_display_mapping() {
    for scale in [1.0, 0.5] {
        for (rms, peak) in [(0.1, 0.15), (0.01, 0.02), (0.00025, 0.0005), (0.2, 0.2)] {
            let (rms_height, peak_height) = pooled_side(
                &[Some(peak)],
                &[Some(rms)],
                &[1],
                0,
                1,
                scale,
                WaveformMapping {
                    rms_gain: 1.0,
                    peak_gain: 1.0,
                    peak_gamma: 0.86,
                },
            );
            let rms_height = rms_height.unwrap();
            let peak_height = peak_height.unwrap();
            assert!(rms_height > 0.0);
            assert!(peak_height > 0.0);
            assert!(rms_height <= peak_height);
            if rms == peak {
                assert_eq!(rms_height, peak_height);
            }
        }
    }
}

#[test]
fn unknown_intervals_stay_blank_and_known_silence_stays_known() {
    let frame = frame(vec![None, None, Some(0.0), None, Some(0.25), None]);
    let mut plot = WaveformPlot::default();
    let fine = amplitudes(plot.columns(1, 6, &frame));
    assert_eq!(fine[..4], [None, None, Some(0.0), None]);
    assert!(fine[4].unwrap() > 0.0);
    assert_eq!(fine[5], None);
    assert_eq!(
        amplitudes(plot.columns(1, 3, &frame)),
        vec![None, Some(0.0), fine[4]]
    );
    assert_eq!(plot.columns(2, 1, &frame)[0].left_peak, fine[4]);
}

#[test]
fn revised_peaks_update_same_width_and_rescale_existing_columns() {
    let mut frame = frame(vec![Some(0.25), None]);
    let mut plot = WaveformPlot::default();
    let original = amplitudes(plot.columns(1, 2, &frame));
    assert!(original[0].unwrap() > 0.0);
    assert_eq!(original[1], None);
    frame.peaks[1] = Some(2.0);
    frame.left_peaks[1] = Some(2.0);
    frame.right_peaks[1] = Some(2.0);
    frame.max_peak = 2.0;
    frame.revision += 1;
    let revised = amplitudes(plot.columns(1, 2, &frame));
    assert!(revised[0].unwrap() < original[0].unwrap());
    assert_eq!(revised[1], Some(1.0));
}

#[test]
fn zero_and_extreme_widths_are_bounded_and_empty_data_has_no_columns() {
    let data = frame(vec![Some(0.0), None, Some(0.5)]);
    let mut plot = WaveformPlot::default();
    let fine = amplitudes(plot.columns(1, usize::MAX, &data));
    assert_eq!(fine.len(), 3);
    assert_eq!(plot.columns(1, 0, &data).len(), 1);
    assert_eq!(plot.columns(1, 0, &data)[0].left_peak, fine[2]);
    let empty = frame(Vec::new());
    assert!(plot.columns(1, 0, &empty).is_empty());
    assert!(plot.columns(1, usize::MAX, &empty).is_empty());
}

#[test]
fn unavailable_or_different_sources_cannot_reuse_old_peaks() {
    let mut frame = frame(vec![Some(0.0)]);
    let source = Source {
        path: PathBuf::from("track.flac"),
        range: None,
        fingerprint: None,
        decoder_hint: DecoderHint::Auto,
        saved_decoder_hint: DecoderHint::Auto,
    };
    assert!(preview_available(&source, &frame));
    frame.decoder_hint = DecoderHint::Ffmpeg;
    assert!(preview_available(&source, &frame));
    frame.decoder_hint = DecoderHint::Auto;
    frame.path = Some(PathBuf::from("other.flac"));
    assert!(!preview_available(&source, &frame));
    frame.path = Some(source.path.clone());
    frame.range = Some(PlaybackRange {
        start_seconds: 2.0,
        end_seconds: Some(4.0),
    });
    assert!(!preview_available(&source, &frame));
    frame.range = None;
    frame.peaks[0] = None;
    assert!(!preview_available(&source, &frame));
}

#[test]
fn waveform_seek_keeps_press_duration_and_cancellation_clears_capture() {
    let mut waveform = Waveform::test_preview(WaveformFrame::default());
    {
        let mut interaction = waveform.interaction.borrow_mut();
        let bounds = Bounds::new(
            gpui::point(px(10.0), px(0.0)),
            gpui::size(px(100.0), px(20.0)),
        );
        interaction.panels.insert(1, (bounds, Some(20.0)));
        interaction.active_panel = Some(1);
        interaction.seek_duration = Some(20.0);
        interaction.panels.insert(1, (bounds, Some(200.0)));
        assert_eq!(
            interaction.seek_seconds(gpui::point(px(60.0), px(5.0)), None),
            Some(10.0)
        );
    }
    waveform.dragging = true;
    let generation = waveform.seek_generation;
    assert!(waveform.accepts_seek_event(generation));
    waveform.cancel_seek();
    assert!(!waveform.accepts_seek_event(generation));
    assert!(!waveform.dragging);
    assert_eq!(
        waveform
            .interaction
            .borrow()
            .seek_seconds(gpui::point(px(60.0), px(5.0)), None),
        None
    );
}

#[test]
fn disabling_seek_invalidates_a_released_event_once() {
    let mut waveform = Waveform::test_preview(WaveformFrame::default());
    let generation = waveform.seek_generation;
    waveform.release_seek_capture();
    assert_eq!(waveform.set_seek_enabled(true), None);
    assert!(waveform.accepts_seek_event(generation));
    assert_eq!(waveform.set_seek_enabled(false), Some(generation));
    assert_eq!(waveform.set_seek_enabled(false), None);
    assert_eq!(waveform.set_seek_enabled(true), None);
    assert!(!waveform.accepts_seek_event(generation));
}

#[test]
fn unknown_duration_cursor_uses_the_progressive_span_and_clamps_endpoints() {
    let mut frame = frame(vec![Some(0.25), None]);
    frame.duration = None;
    frame.span_seconds = 20.0;
    assert_eq!(progress(5.0, timeline(&frame, Some(10.0))), Some(0.25));
    assert_eq!(progress(-1.0, timeline(&frame, None)), Some(0.0));
    assert_eq!(progress(25.0, timeline(&frame, None)), Some(1.0));
    assert_eq!(progress(f64::NAN, timeline(&frame, None)), None);
    assert_eq!(progress(1.0, Some(0.0)), None);
    assert_eq!(progress(1.0, Some(f64::INFINITY)), None);
}

#[test]
fn completed_waveform_right_edge_seeks_to_exact_eof() {
    let mut frame = frame(vec![Some(0.25), Some(0.5)]);
    frame.complete = true;
    frame.duration = Some(1.75);
    frame.span_seconds = 2.0;
    let duration = timeline(&frame, Some(1.5)).unwrap();
    assert_eq!(seek_seconds(px(100.0), px(0.0), px(100.0), duration), 1.75);
}

#[test]
fn disabling_cancels_full_scan_and_retires_display_before_resume() {
    let data = frame(vec![Some(0.25), None]);
    let mut waveform = Waveform::test_preview(data);
    waveform.revision = Some(1);
    let (generation, cancelled) = waveform.start_full(DecoderHint::Auto);
    let palette = super::super::palette::active_palette_lut(
        rivu_format::config::VisualizationPalette::Deadbeef,
    );
    let cached = {
        let mut plot = waveform.plot.borrow_mut();
        plot.columns(1, 100, &waveform.shared.read());
        let frame = plot
            .publication(
                1,
                rivu_format::config::VisualizationPalette::Deadbeef,
                &palette,
            )
            .unwrap()
            .unwrap();
        Arc::downgrade(&frame)
    };
    waveform.dragging = true;
    {
        let mut interaction = waveform.interaction.borrow_mut();
        interaction
            .panels
            .insert(1, (Bounds::default(), Some(10.0)));
        interaction.active_panel = Some(1);
        interaction.seek_duration = Some(10.0);
    }
    waveform.set_enabled(false);
    waveform.set_enabled(false);
    assert!(cancelled.load(Ordering::Relaxed));
    assert!(waveform.manual.is_none());
    assert!(!waveform.dragging);
    assert!(waveform.interaction.borrow().panels.is_empty());
    assert!(waveform.interaction.borrow().active_panel.is_none());
    assert!(waveform.interaction.borrow().seek_duration.is_none());
    assert!(waveform.revision.is_none());
    assert!(waveform.source.is_some());
    {
        let plot = waveform.plot.borrow();
        assert!(plot.columns.is_empty());
        assert!(cached.upgrade().is_none());
    }
    waveform.set_enabled(true);
    assert!(waveform.manual.is_none());
    assert!(!waveform.finish_full(generation, Ok(frame(vec![Some(1.0), Some(1.0)]))));
}

#[test]
fn session_disable_epoch_rejects_manual_results_before_view_cancellation() {
    for decoder_cancelled in [false, true] {
        let mut waveform = Waveform::test_preview(frame(vec![Some(0.25), None]));
        let source = Rc::clone(waveform.source.as_ref().unwrap());
        let (request, _) = waveform.start_full(DecoderHint::Auto);
        advance_request_epoch(&mut waveform.shared.write());
        let result = if decoder_cancelled {
            Err(anyhow::anyhow!("Waveform loading cancelled"))
        } else {
            Ok(frame(vec![Some(1.0), Some(1.0)]))
        };
        assert!(waveform.finish_full(request, result));
        assert!(waveform.manual.is_none());
        assert!(waveform.manual_error.is_none());
        assert!(waveform.full.is_none());
        assert!(waveform.paint_frame(&source, Some(request)).is_none());
    }
}

#[test]
fn global_off_on_preserves_completed_preview_without_rescanning() {
    let mut waveform = Waveform::test_preview(frame(vec![Some(0.25), None]));
    let (request, _) = waveform.start_full(DecoderHint::Auto);
    assert!(waveform.finish_full(request, Ok(frame(vec![Some(0.5), Some(0.75)]))));
    let source = Rc::clone(waveform.source.as_ref().unwrap());
    waveform.set_enabled(false);
    assert!(waveform.paint_frame(&source, Some(request)).is_none());
    assert_eq!(waveform.shared.read().peaks, [Some(0.25), None]);
    waveform.set_enabled(true);
    assert!(waveform.paint_frame(&source, Some(request)).is_some());
    assert!(waveform.manual.is_none(), "ordinary resume never rescans");
}

#[test]
fn scan_registered_while_disabled_stays_cancelled_after_resume() {
    for decoder_cancelled in [false, true] {
        let mut waveform = Waveform::test_preview(frame(vec![Some(0.25), None]));
        let source = Rc::clone(waveform.source.as_ref().unwrap());
        waveform.set_enabled(false);
        let (request, cancelled) = waveform.start_full(DecoderHint::Auto);
        assert!(cancelled.load(Ordering::Relaxed));
        waveform.set_enabled(true);
        let result = if decoder_cancelled {
            Err(anyhow::anyhow!("Waveform loading cancelled"))
        } else {
            Ok(frame(vec![Some(1.0), Some(1.0)]))
        };
        assert!(waveform.finish_full(request, result));
        assert!(waveform.manual.is_none());
        assert!(waveform.manual_error.is_none());
        assert!(waveform.full.is_none());
        assert!(waveform.paint_frame(&source, Some(request)).is_none());
    }
}

fn cue_track() -> Track {
    let mut track = track("track.flac", DecoderHint::Auto);
    track.cue = Some(rivu_protocol::model::CueSegment {
        sheet: PathBuf::from("track.cue"),
        number: 2,
        start_frame: 150,
        end_frame: Some(300),
    });
    track
}

#[test]
fn explicit_reload_replaces_pending_request_with_latest_hint() {
    let mut waveform = Waveform::test_preview(frame(vec![Some(0.25), None]));
    let (first, cancelled) = waveform.start_full(DecoderHint::Auto);
    let (latest, _) = waveform.start_full(DecoderHint::Ffmpeg);
    assert!(cancelled.load(Ordering::Relaxed));
    assert_eq!(
        waveform.manual.as_ref().unwrap().source.decoder_hint,
        DecoderHint::Ffmpeg
    );
    assert!(!waveform.finish_full(first, Ok(frame(vec![Some(1.0), Some(1.0)]))));
    assert!(waveform.manual.is_some());
    let mut result = frame(vec![Some(0.5), Some(0.75)]);
    result.decoder_hint = DecoderHint::Ffmpeg;
    assert!(waveform.finish_full(latest, Ok(result)));
    assert_eq!(waveform.shared.read().peaks, vec![Some(0.25), None]);
    assert_eq!(
        waveform.full.as_ref().unwrap().frame.peaks,
        vec![Some(0.5), Some(0.75)]
    );
    assert!(!waveform.finish_full(latest, Ok(frame(vec![Some(1.0), Some(1.0)]))));
    assert_eq!(
        waveform.full.as_ref().unwrap().frame.peaks,
        vec![Some(0.5), Some(0.75)]
    );
}

#[test]
fn loading_and_failures_preserve_progressive_frame() {
    let mut waveform = Waveform::test_preview(frame(vec![Some(0.25), None]));
    let (generation, _) = waveform.start_full(DecoderHint::Auto);
    assert_eq!(waveform.shared.read().peaks, vec![Some(0.25), None]);
    assert!(waveform.finish_full(generation, Err(anyhow::anyhow!("decode failed"))));
    assert!(
        waveform
            .manual_error
            .as_ref()
            .unwrap()
            .contains("decode failed")
    );
    assert!(waveform.full.is_none());
    let (generation, _) = waveform.start_full(DecoderHint::Auto);
    waveform.shared.write().revision = 40;
    assert!(waveform.finish_full(generation, Ok(frame(vec![Some(0.5), Some(0.75)]))));
    let shared = waveform.shared.read();
    assert_eq!(shared.revision, 40);
    assert!(!shared.complete);
    assert_eq!(shared.peaks, vec![Some(0.25), None]);
    assert!(waveform.full.as_ref().unwrap().frame.complete);
    assert!(waveform.manual_error.is_none());
}

#[test]
fn late_full_scan_preserves_new_pcm_and_remains_progressively_overwritable() {
    let mut waveform = Waveform::test_preview(frame(vec![Some(1.0), None]));
    let (request, _) = waveform.start_full(DecoderHint::Auto);
    let mut fresh = frame(vec![Some(0.25), None]);
    fresh.revision = 2;
    fresh.bin_revisions = vec![2, 0];
    *waveform.shared.write() = fresh;
    assert!(waveform.finish_full(request, Ok(frame(vec![Some(1.0), Some(0.75)]))));
    {
        let shared = waveform.shared.read();
        let display = waveform.display_frame(&shared);
        assert_eq!(display.peaks, [Some(0.25), Some(0.75)]);
        assert_eq!(display.rms, [Some(0.25), Some(0.75)]);
        assert_eq!(display.left_peaks, [Some(0.25), Some(0.75)]);
    }
    let mut replay = frame(vec![Some(0.125), Some(0.0625)]);
    replay.revision = 3;
    replay.bin_revisions = vec![2, 3];
    *waveform.shared.write() = replay;
    waveform.sync_state(Some(&track("track.flac", DecoderHint::Auto)));
    let shared = waveform.shared.read();
    let display = waveform.display_frame(&shared);
    // Bin zero was not revisited in revision three.
    assert_eq!(display.peaks, [Some(0.25), Some(0.0625)]);
    assert_eq!(display.rms, [Some(0.25), Some(0.0625)]);
    assert_eq!(display.right_rms_counts, [1, 1]);
}

#[test]
fn cached_full_scene_observes_merges_but_rejects_replacement_and_cancellation() {
    let mut waveform = Waveform::test_preview(frame(vec![Some(1.0), None]));
    let source = Rc::clone(waveform.source.as_ref().unwrap());
    let (first, _) = waveform.start_full(DecoderHint::Auto);
    assert!(waveform.finish_full(first, Ok(frame(vec![Some(0.5), Some(0.75)]))));
    {
        let PaintFrame::Full(full) = waveform.paint_frame(&source, Some(first)).unwrap() else {
            panic!("the original scene must paint its scan");
        };
        assert_eq!(full.frame.peaks, [Some(0.5), Some(0.75)]);
    }
    let mut fresh = frame(vec![Some(0.125), None]);
    fresh.revision = 2;
    fresh.bin_revisions = vec![2, 0];
    *waveform.shared.write() = fresh;
    waveform.sync_state(Some(&track("track.flac", DecoderHint::Auto)));
    {
        let PaintFrame::Full(full) = waveform.paint_frame(&source, Some(first)).unwrap() else {
            panic!("a cached scene must see new PCM in the same full generation");
        };
        assert_eq!(full.frame.peaks, [Some(0.125), Some(0.75)]);
        assert_eq!(full.frame.rms, [Some(0.125), Some(0.75)]);
    }
    let (obsolete, cancelled) = waveform.start_full(DecoderHint::Auto);
    let (failed, _) = waveform.start_full(DecoderHint::Auto);
    assert!(cancelled.load(Ordering::Relaxed));
    assert!(!waveform.finish_full(obsolete, Ok(frame(vec![Some(1.0); 2]))));
    assert!(waveform.finish_full(failed, Err(anyhow::anyhow!("decode failed"))));
    {
        let PaintFrame::Full(full) = waveform.paint_frame(&source, Some(first)).unwrap() else {
            panic!("a cancelled or failed reload must preserve the rolling baseline");
        };
        assert_eq!(full.frame.peaks, [Some(0.125), Some(0.75)]);
    }
    let (replacement, _) = waveform.start_full(DecoderHint::Ffmpeg);
    let mut result = frame(vec![Some(0.25); 2]);
    result.decoder_hint = DecoderHint::Ffmpeg;
    assert!(waveform.finish_full(replacement, Ok(result)));
    assert!(waveform.paint_frame(&source, Some(first)).is_none());
    let replacement_source = Rc::clone(&waveform.full.as_ref().unwrap().source);
    {
        let PaintFrame::Full(full) = waveform
            .paint_frame(&replacement_source, Some(replacement))
            .unwrap()
        else {
            panic!("a new scene must accept the replacement scan");
        };
        // PCM preceding this explicit request must not overwrite its baseline.
        assert_eq!(full.frame.peaks, [Some(0.25); 2]);
        assert_eq!(full.frame.decoder_hint, DecoderHint::Ffmpeg);
    }
    waveform.cancel_full();
    assert!(
        waveform
            .paint_frame(&replacement_source, Some(replacement))
            .is_none()
    );
    assert!(!waveform.finish_full(replacement, Ok(frame(vec![Some(1.0); 2]))));
}

#[test]
fn full_after_progressive_installs_baseline_then_maps_different_geometries() {
    let mut waveform = Waveform::test_preview(frame(vec![Some(0.25), None]));
    let (request, _) = waveform.start_full(DecoderHint::Auto);
    assert!(waveform.finish_full(request, Ok(frame(vec![Some(1.0); 4]))));
    let mut progress = frame(vec![Some(0.125), None]);
    progress.revision = 2;
    progress.bin_revisions = vec![2, 0];
    *waveform.shared.write() = progress;
    waveform.sync_state(Some(&track("track.flac", DecoderHint::Auto)));
    let shared = waveform.shared.read();
    let display = waveform.display_frame(&shared);
    assert_eq!(
        display.peaks,
        [Some(0.125), Some(0.125), Some(1.0), Some(1.0)]
    );
    assert_eq!(display.left_rms, display.peaks);
    assert_eq!(display.span_seconds, 10.0);
}

#[test]
fn coarse_full_bins_pool_new_packets_but_do_not_mix_traversals() {
    let mut display = frame(vec![Some(1.0); 2]);
    let mut progress = frame(vec![Some(0.25), None, None, None]);
    progress.bin_revisions = vec![2, 0, 0, 0];
    progress.bin_epochs = vec![2, 0, 0, 0];
    merge_progressive(&mut display, &progress, 1, 1);
    assert_eq!(display.left_rms[0], Some(0.25));
    let mut next = frame(vec![Some(0.25), Some(0.75), None, None]);
    next.bin_revisions = vec![2, 3, 0, 0];
    next.bin_epochs = vec![2, 2, 0, 0];
    merge_progressive(&mut display, &next, 2, 1);
    assert_eq!(display.peaks[0], Some(0.75));
    assert!((display.left_rms[0].unwrap() - (0.3125_f32).sqrt()).abs() < 1e-6);
    assert_eq!(display.left_rms_counts[0], 2);
    let mut replay = frame(vec![Some(0.125), Some(0.75), None, None]);
    replay.bin_revisions = vec![4, 3, 0, 0];
    replay.bin_epochs = vec![3, 2, 0, 0];
    merge_progressive(&mut display, &replay, 3, 1);
    assert_eq!(display.peaks, [Some(0.125), Some(1.0)]);
    assert_eq!(display.left_rms[0], Some(0.125));
    assert_eq!(display.left_rms_counts[0], 1);
}

#[test]
fn live_replacement_lowers_scanned_normalization_in_either_channel() {
    for rate in [4, 8] {
        let mut scan = summary::WaveformSummary::default();
        scan.select(
            std::path::Path::new("track.flac"),
            None,
            DecoderHint::Auto,
            Some(2.0),
            Some(1),
            Some(summary::WaveformIdentity {
                content: None,
                sample_rate: 4,
            }),
        );
        scan.push_mapped(0.0, 0.25, [[3.0, 0.5]; 8].into_iter());
        scan.finish(2.0);
        let mut display = scan.frame;
        let mut live = summary::WaveformSummary::default();
        live.select(
            std::path::Path::new("track.flac"),
            None,
            DecoderHint::Auto,
            Some(2.0),
            Some(1),
            Some(summary::WaveformIdentity {
                content: None,
                sample_rate: rate,
            }),
        );
        let samples = (rate * 2) as usize;
        let step = f64::from(rate).recip();
        live.push_mapped(0.0, step, std::iter::repeat_n([4.0, 1.0], samples));
        let baseline = live.frame.revision;
        live.begin_traversal();
        live.push_mapped(0.0, step, [[0.25, 1.5]].into_iter());
        merge_progressive(&mut display, &live.frame, baseline, baseline);
        assert_eq!(display.peaks[0], Some(1.5));
        assert_eq!(display.left_peaks[0], Some(0.25));
        assert_eq!(display.right_peaks[0], Some(1.5));
        assert_eq!(display.max_peak, 3.0, "unvisited scan bins remain");

        let after = live.frame.revision;
        live.push_mapped(step, step, std::iter::repeat_n([0.25, 1.5], samples - 1));
        merge_progressive(&mut display, &live.frame, after, baseline);
        assert_eq!(display.peaks, vec![Some(1.5); 8]);
        assert_eq!(display.left_peaks, vec![Some(0.25); 8]);
        assert_eq!(display.right_peaks, vec![Some(1.5); 8]);
        assert_eq!(display.max_peak, 1.5);

        let after = live.frame.revision;
        live.begin_traversal();
        live.push_mapped(0.0, step, std::iter::repeat_n([0.5, 0.125], samples));
        merge_progressive(&mut display, &live.frame, after, baseline);
        assert_eq!(display.peaks, vec![Some(0.5); 8]);
        assert_eq!(display.left_peaks, vec![Some(0.5); 8]);
        assert_eq!(display.right_peaks, vec![Some(0.125); 8]);
        assert_eq!(display.max_peak, 1.0);
    }
}

#[test]
fn identical_geometry_preserves_the_unvisited_neighbor_at_point_three_seconds() {
    for source_bins in [1024, 4] {
        let mut display = geometry_frame(vec![Some(1.0); 1024], 1_024_000, 1024, 10_000);
        let mut progress = geometry_frame(vec![Some(0.125); source_bins], 1_024_000, 1024, 10_000);
        progress.bin_revisions[3] = 2;
        progress.bin_epochs = vec![2; source_bins];
        progress.rms_spans = vec![None; source_bins];
        progress.rms_spans[3] = Some(3_000..4_000);
        progress.rms_counts[3] = 700;
        progress.left_rms_counts[3] = 700;
        progress.right_rms_counts[3] = 700;
        merge_progressive(&mut display, &progress, 1, 1);

        let mut expected = vec![Some(1.0); 1024];
        expected[3] = Some(0.125);
        for values in [
            &display.peaks,
            &display.rms,
            &display.left_peaks,
            &display.right_peaks,
            &display.left_rms,
            &display.right_rms,
        ] {
            assert_eq!(values, &expected);
        }
        let mut expected_counts = vec![1; 1024];
        expected_counts[3] = 700;
        for counts in [
            &display.rms_counts,
            &display.left_rms_counts,
            &display.right_rms_counts,
        ] {
            assert_eq!(counts, &expected_counts);
        }
        assert_eq!(display.span_seconds, 102.4);
    }
}

#[test]
fn rational_different_geometries_exclude_adjacent_bins_and_weight_partial_overlap() {
    let mut display = geometry_frame(vec![Some(1.0); 512], 512_000, 512, 10_000);
    // Source bins are 1/15 second at another sample rate; display bins are 1/10.
    let mut progress = geometry_frame(vec![Some(0.25); 768], 768_000, 768, 15_000);
    progress.bin_epochs = vec![1; 768];
    progress.bin_revisions[6] = 2;
    progress.bin_epochs[6] = 2;
    progress.rms_counts.fill(600);
    progress.left_rms_counts.fill(600);
    progress.right_rms_counts.fill(600);
    merge_progressive(&mut display, &progress, 1, 1);
    assert_eq!(display.peaks[3], Some(1.0));
    assert_eq!(display.peaks[4], Some(0.25));
    assert_eq!(display.left_rms_counts[4], 600);

    for values in [
        &mut progress.peaks,
        &mut progress.rms,
        &mut progress.left_peaks,
        &mut progress.right_peaks,
        &mut progress.left_rms,
        &mut progress.right_rms,
    ] {
        values[7] = Some(0.75);
    }
    progress.bin_revisions[7] = 3;
    progress.bin_epochs[7] = 2;
    merge_progressive(&mut display, &progress, 2, 1);
    // Display bin four includes all 600 samples of source bin six and half
    // of source bin seven's 600 samples, not the old scan or another epoch.
    let expected_rms = ((0.25_f32.powi(2) * 600.0 + 0.75_f32.powi(2) * 300.0) / 900.0).sqrt();
    for values in [&display.rms, &display.left_rms, &display.right_rms] {
        assert!((values[4].unwrap() - expected_rms).abs() < 1e-6);
        assert_eq!(values[3], Some(1.0));
        assert_eq!(values[5], Some(0.75));
        assert_eq!(values[6], Some(1.0));
    }
    for counts in [
        &display.rms_counts,
        &display.left_rms_counts,
        &display.right_rms_counts,
    ] {
        assert_eq!(&counts[3..7], &[1, 900, 300, 1]);
    }
    assert_eq!(
        &display.peaks[3..7],
        &[Some(1.0), Some(0.75), Some(0.75), Some(1.0)]
    );
}

#[test]
fn geometry_growth_remaps_without_spilling_peaks_then_accepts_direct_updates() {
    let mut old = vec![Some(0.125); 1024];
    old[6] = Some(1.0);
    let mut display = geometry_frame(old, 409_600, 1024, 8_000);
    let mut progress = geometry_frame(vec![Some(0.25); 1024], 1_024_000, 1024, 10_000);
    progress.bin_epochs = vec![1; 1024];
    progress.bin_revisions[600] = 2;
    progress.bin_epochs[600] = 2;
    progress.rms_spans = vec![None; 1024];
    progress.rms_spans[600] = Some(600_000..601_000);
    merge_progressive(&mut display, &progress, 1, 1);
    assert_eq!(display.span_seconds, 102.4);
    for values in [&display.peaks, &display.left_peaks, &display.right_peaks] {
        assert_eq!(values[2], Some(0.125));
        assert_eq!(values[3], Some(1.0));
        assert_eq!(values[600], Some(0.25));
    }
    let pooled_rms = ((1.0_f32 + 0.125_f32.powi(2)) / 2.0).sqrt();
    for values in [&display.rms, &display.left_rms, &display.right_rms] {
        assert_eq!(values[2], Some(0.125));
        assert!((values[3].unwrap() - pooled_rms).abs() < 1e-6);
    }
    assert_eq!(&display.left_rms_counts[2..4], &[2, 2]);

    for values in [
        &mut progress.peaks,
        &mut progress.rms,
        &mut progress.left_peaks,
        &mut progress.right_peaks,
        &mut progress.left_rms,
        &mut progress.right_rms,
    ] {
        values[601] = Some(0.375);
    }
    progress.bin_revisions[601] = 3;
    progress.bin_epochs[601] = 2;
    progress.rms_spans[601] = Some(601_000..602_000);
    merge_progressive(&mut display, &progress, 2, 1);
    assert_eq!(display.peaks[2], Some(0.125));
    assert_eq!(display.peaks[3], Some(1.0));
    assert_eq!(&display.peaks[600..602], &[Some(0.25), Some(0.375)]);
    assert_eq!(&display.left_rms_counts[600..602], &[1, 1]);
}

#[test]
fn scan_provenance_retires_a_preplay_baseline_when_actual_source_changes() {
    let original = rivu_protocol::audio::SourceIdentity::Pcm {
        storage: 1,
        start: 0,
        frames: 80_000,
    };
    let replacement = rivu_protocol::audio::SourceIdentity::Pcm {
        storage: 2,
        start: 0,
        frames: 80_000,
    };
    let mut waveform = Waveform::test_preview(frame(vec![None; 2]));
    let (request, _) = waveform.start_full(DecoderHint::Auto);
    let mut baseline = frame(vec![Some(0.75); 2]);
    baseline.identity.as_mut().unwrap().content = Some(original);
    assert!(waveform.finish_full(request, Ok(baseline)));
    let source = Rc::clone(waveform.source.as_ref().unwrap());
    {
        let mut shared = waveform.shared.write();
        shared.identity = Some(WaveformIdentity {
            content: Some(replacement),
            sample_rate: 8_000,
        });
        shared.revision += 1;
    }
    assert!(waveform.paint_frame(&source, Some(request)).is_none());
    assert!(waveform.sync_state(Some(&track("track.flac", DecoderHint::Auto))));
    assert!(waveform.full.is_none());
    let shared = waveform.shared.read();
    assert!(std::ptr::eq(waveform.display_frame(&shared), &*shared));
}

#[test]
fn full_completion_rejects_wrong_path_cue_and_decoder_hint() {
    for wrong in 0..3 {
        let mut waveform = Waveform::test_preview(frame(vec![Some(0.25), None]));
        let (generation, _) = waveform.start_full(DecoderHint::Auto);
        let mut result = frame(vec![Some(1.0), Some(1.0)]);
        match wrong {
            0 => result.path = Some(PathBuf::from("other.flac")),
            1 => result.range = track_range(&cue_track()),
            _ => result.decoder_hint = DecoderHint::Ffmpeg,
        }
        assert!(waveform.finish_full(generation, Ok(result)));
        assert!(waveform.full.is_none());
        assert!(waveform.manual_error.is_some());
        assert_eq!(waveform.shared.read().peaks, vec![Some(0.25), None]);
    }
}

#[test]
fn selected_unplayed_preview_does_not_replace_playback_frame() {
    let mut waveform = Waveform::test_preview(frame(vec![Some(0.25), None]));
    assert!(waveform.sync_source(Some(&track("selected.flac", DecoderHint::Ffmpeg))));
    let (generation, _) = waveform.start_full(DecoderHint::Ffmpeg);
    let mut selected = frame(vec![Some(0.5), Some(0.75)]);
    selected.path = Some(PathBuf::from("selected.flac"));
    selected.decoder_hint = DecoderHint::Ffmpeg;
    assert!(waveform.update_full(generation, &selected));
    assert_eq!(
        waveform.full.as_ref().unwrap().frame.peaks,
        [Some(0.5), Some(0.75)]
    );
    assert!(waveform.finish_full(generation, Ok(selected)));
    let shared = waveform.shared.read();
    assert_eq!(
        shared.path.as_deref(),
        Some(std::path::Path::new("track.flac"))
    );
    assert_eq!(shared.peaks, vec![Some(0.25), None]);
    assert!(preview_available(
        waveform.source.as_deref().unwrap(),
        waveform.display_frame(&shared)
    ));
    assert_eq!(
        waveform.display_frame(&shared).peaks,
        vec![Some(0.5), Some(0.75)]
    );
}

/// A full scan of the current source, optionally completed.
struct Scan {
    source: Rc<Source>,
    generation: u64,
    cancelled: Arc<AtomicBool>,
    complete: bool,
}

impl Scan {
    fn start(waveform: &mut Waveform, complete: bool) -> Self {
        let (generation, cancelled) = waveform.start_full(DecoderHint::Auto);
        if complete {
            assert!(waveform.finish_full(generation, Ok(frame(vec![Some(0.5), Some(0.75)]))));
        }
        Self {
            source: Rc::clone(waveform.source.as_ref().unwrap()),
            generation,
            cancelled,
            complete,
        }
    }

    /// The retired scan neither paints nor installs a late result.
    fn assert_retired(&self, waveform: &mut Waveform) {
        assert!(self.complete || self.cancelled.load(Ordering::Relaxed));
        assert!(waveform.manual.is_none());
        assert!(waveform.full.is_none());
        assert!(waveform.manual_error.is_none());
        assert!(
            waveform
                .paint_frame(&self.source, Some(self.generation))
                .is_none()
        );
        let late = frame(vec![Some(1.0), Some(1.0)]);
        assert!(!waveform.finish_full(self.generation, Ok(late)));
    }
}

#[test]
fn authoritative_hint_sync_retires_pending_and_completed_previews() {
    for complete in [false, true] {
        let mut waveform = Waveform::test_preview(frame(vec![Some(0.25), None]));
        let scan = Scan::start(&mut waveform, complete);
        assert!(waveform.sync_state(Some(&track("track.flac", DecoderHint::Ffmpeg))));
        scan.assert_retired(&mut waveform);
        let shared = waveform.shared.read();
        assert_eq!(shared.decoder_hint, DecoderHint::Auto);
        assert_eq!(shared.revision, 1);
        assert!(std::ptr::eq(waveform.display_frame(&shared), &*shared));
    }
}

#[test]
fn saved_hint_and_open_decoder_are_independent_preview_facts() {
    let mut progressive = frame(vec![Some(0.25), None]);
    progressive.source_generation = Some(7);
    let mut waveform = Waveform::test_preview(progressive);
    let saved = track("track.flac", DecoderHint::Ffmpeg);
    assert!(waveform.sync_source(Some(&saved)));
    let (generation, cancelled) = waveform.start_full(DecoderHint::Ffmpeg);
    assert!(!waveform.sync_source(Some(&saved)));
    assert!(!cancelled.load(Ordering::Relaxed));
    let mut result = frame(vec![Some(0.5), Some(0.75)]);
    result.decoder_hint = DecoderHint::Ffmpeg;
    result.source_generation = Some(7);
    assert!(waveform.finish_full(generation, Ok(result)));
    let source = Rc::clone(waveform.source.as_ref().unwrap());
    assert!(!waveform.sync_source(Some(&saved)));
    let selected = waveform.paint_frame(&source, Some(generation)).unwrap();
    let PaintFrame::Full(full) = selected else {
        panic!("unchanged saved hint must preserve its completed preview");
    };
    assert_eq!(full.frame.peaks, [Some(0.5), Some(0.75)]);
    assert_eq!(
        waveform.source.as_ref().unwrap().decoder_hint,
        DecoderHint::Auto
    );
    assert_eq!(waveform.shared.read().decoder_hint, DecoderHint::Auto);
}

#[test]
fn changed_content_cancels_pending_and_completed_previews_at_the_same_path() {
    for complete in [false, true] {
        for (before, after) in [
            (Some("old"), Some("new")),
            (None, Some("new")),
            (Some("old"), None),
        ] {
            let mut original = track("track.flac", DecoderHint::Auto);
            original.fingerprint = before.map(str::to_owned);
            let mut waveform = Waveform::test_preview(frame(vec![Some(0.25), None]));
            waveform.sync_state(Some(&original));
            let scan = Scan::start(&mut waveform, complete);
            let mut replaced = original.clone();
            replaced.fingerprint = after.map(str::to_owned);
            assert!(waveform.sync_state(Some(&replaced)));
            scan.assert_retired(&mut waveform);
            let shared = waveform.shared.read();
            assert_eq!(shared.peaks, vec![Some(0.25), None]);
            assert!(std::ptr::eq(waveform.display_frame(&shared), &*shared));
        }
    }
}

#[test]
fn content_identity_is_checked_at_completion_and_display() {
    for complete in [false, true] {
        let mut original = track("track.flac", DecoderHint::Auto);
        original.fingerprint = Some("old".into());
        let mut waveform = Waveform::test_preview(frame(vec![Some(0.25), None]));
        waveform.sync_state(Some(&original));
        let (generation, _) = waveform.start_full(DecoderHint::Auto);
        if complete {
            assert!(waveform.finish_full(generation, Ok(frame(vec![Some(0.5); 2]))));
        }
        let source = Rc::clone(waveform.source.as_ref().unwrap());
        // Exercise the install/display guards independently of sync's cancellation.
        Rc::make_mut(waveform.source.as_mut().unwrap()).fingerprint = Some("new".into());
        if !complete {
            assert!(waveform.finish_full(generation, Ok(frame(vec![Some(1.0); 2]))));
            assert!(waveform.full.is_none());
        }
        assert!(waveform.paint_frame(&source, Some(generation)).is_none());
        let shared = waveform.shared.read();
        assert!(std::ptr::eq(waveform.display_frame(&shared), &*shared));
        assert!(waveform.full_preview(&shared).is_none());
    }
}

#[test]
fn same_content_metadata_and_hidden_panels_retain_manual_preview() {
    let mut original = track("track.flac", DecoderHint::Auto);
    original.fingerprint = Some("same-content".into());
    let mut waveform = Waveform::test_preview(frame(vec![Some(0.25), None]));
    waveform.sync_state(Some(&original));
    let source = Rc::clone(waveform.source.as_ref().unwrap());
    let (generation, cancelled) = waveform.start_full(DecoderHint::Auto);
    let mut edited = original.clone();
    edited.title = "renamed".into();
    edited.favorite = true;
    edited.play_count += 1;
    for complete in [false, true] {
        assert!(!waveform.sync_state(Some(&edited)));
        // These are the same owners retained by sync when no panel is visible.
        waveform.plot.borrow_mut().retain_panels(|_| false);
        assert_eq!(waveform.retain_interaction_panels(|_| false), None);
        assert!(!cancelled.load(Ordering::Relaxed));
        assert!(Rc::ptr_eq(waveform.source.as_ref().unwrap(), &source));
        if !complete {
            assert!(waveform.manual.is_some());
            assert!(waveform.finish_full(generation, Ok(frame(vec![Some(0.5); 2]))));
        } else {
            let shared = waveform.shared.read();
            assert_eq!(waveform.display_frame(&shared).peaks, vec![Some(0.5); 2]);
        }
    }
    edited.decoder_hint = DecoderHint::Ffmpeg;
    assert!(waveform.sync_state(Some(&edited)));
    let shared = waveform.shared.read();
    assert_eq!(shared.decoder_hint, DecoderHint::Auto);
    assert!(preview_available(
        waveform.source.as_deref().unwrap(),
        &shared
    ));
    assert!(std::ptr::eq(waveform.display_frame(&shared), &*shared));
}

#[test]
fn target_path_or_cue_switch_cancels_pending_and_clears_completed_preview() {
    for complete in [false, true] {
        for changed in [track("other.flac", DecoderHint::Auto), cue_track()] {
            let mut waveform = Waveform::test_preview(frame(vec![Some(0.25), None]));
            let scan = Scan::start(&mut waveform, complete);
            assert!(waveform.sync_source(Some(&changed)));
            scan.assert_retired(&mut waveform);
        }
    }
}

#[test]
fn replacing_and_dropping_full_request_retires_remote_connection() {
    let mut waveform = Waveform::test_preview(frame(vec![Some(0.25), None]));
    waveform.start_full(DecoderHint::Auto);
    let (cancel, mut cancelled) = futures::channel::oneshot::channel();
    waveform.manual.as_mut().unwrap().remote_cancel = Some(cancel);
    waveform.cancel_pending();
    assert!(cancelled.try_recv().is_err());

    let (_, scan_cancelled) = waveform.start_full(DecoderHint::Auto);
    let (cancel, mut cancelled) = futures::channel::oneshot::channel();
    waveform.manual.as_mut().unwrap().remote_cancel = Some(cancel);
    drop(waveform);
    assert!(cancelled.try_recv().is_err());
    assert!(scan_cancelled.load(Ordering::Relaxed));
}
