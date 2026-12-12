//! GUI-owned whole-track amplitude previews from shared or finite PCM streams.
//!
//! Explicit loads provide a bounded baseline for one rolling display. New live
//! PCM replaces visited bins; untouched bins retain their previous statistics.
//! Actual source changes retire results; seeks, signal/EQ edits and hiding do not.
//! Equivalent visible panels share immutable numerical columns and publications;
//! placement-only changes reuse them. RMS pooling weights decoded sample counts,
//! preserving missing bins. Rational sample geometry excludes merely adjacent
//! source bins from pooling.
//!
//! Pointer captures require a live interactive panel, not just cached peaks.
//! Losing that surface cancels its generation and the matching window seek;
//! ordinary MouseUp keeps the queued final Seek valid until consumption.
use crate::VisualLabels;

use std::{
    cell::RefCell,
    collections::HashMap,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use gpui::{
    AnyElement, Bounds, Context, EventEmitter, GpuFrame, GpuLimits, GpuSource, GpuWaveformColumn,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, SharedString, Window,
    canvas, div, fill, point, prelude::*, px, rgb, size,
};
use parking_lot::RwLock;

use crate::VisualParameters;
use rivu_format::decoder_hint::DecoderHint;
use rivu_protocol::audio::PlaybackRange;
use rivu_protocol::model::Track;
use summary::{WaveformFrame, WaveformIdentity};

pub(crate) mod summary;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

#[derive(Clone, PartialEq)]
struct Source {
    path: PathBuf,
    range: Option<PlaybackRange>,
    fingerprint: Option<String>,
    decoder_hint: DecoderHint,
    saved_decoder_hint: DecoderHint,
}

impl Source {
    #[cfg(any(test, feature = "test-support"))]
    fn from_frame(frame: &WaveformFrame) -> Option<Self> {
        frame.path.as_ref().map(|path| Self {
            path: path.clone(),
            range: frame.range,
            fingerprint: None,
            decoder_hint: frame.decoder_hint,
            saved_decoder_hint: frame.decoder_hint,
        })
    }

    fn matches(&self, frame: &WaveformFrame) -> bool {
        frame.matches(&self.path, self.range, self.decoder_hint)
    }

    fn same_target(&self, other: &Self) -> bool {
        self.path == other.path
            && self.range == other.range
            && self.fingerprint == other.fingerprint
            && self.saved_decoder_hint == other.saved_decoder_hint
    }

    fn matches_target(&self, frame: &WaveformFrame) -> bool {
        frame.path.as_ref() == Some(&self.path) && frame.range == self.range
    }
}

struct ManualRequest {
    source: Rc<Source>,
    request_epoch: u64,
    live_generation: Option<u64>,
    cancelled: Arc<AtomicBool>,
    remote_cancel: Option<futures::channel::oneshot::Sender<()>>,
    progressive_revision: u64,
    identity: Option<WaveformIdentity>,
}

struct FullPreview {
    source: Rc<Source>,
    generation: u64,
    live_generation: Option<u64>,
    frame: WaveformFrame,
    progressive_revision: u64,
    baseline_revision: u64,
    identity: Option<WaveformIdentity>,
}

impl FullPreview {
    fn matches_progressive(&self, progressive: &WaveformFrame) -> bool {
        !self.source.matches_target(progressive)
            || (self
                .identity
                .is_none_or(|identity| progressive.identity == Some(identity))
                && (self.frame.source_generation.is_some()
                    || self.live_generation == progressive.source_generation)
                && scan_matches_progressive(&self.frame, progressive))
    }
}

fn scan_matches_progressive(scan: &WaveformFrame, progressive: &WaveformFrame) -> bool {
    if let (Some(scanned), Some(current)) = (scan.source_generation, progressive.source_generation)
    {
        return scanned == current;
    }
    match (
        scan.identity.and_then(|identity| identity.content),
        progressive.identity.and_then(|identity| identity.content),
    ) {
        (Some(scanned), Some(current)) => scanned == current,
        _ => true,
    }
}

#[derive(Clone, Copy)]
struct WaveformBinGeometry {
    numerator: u128,
    denominator: u128,
    sample_rate: u32,
}

fn waveform_gcd(mut left: u128, mut right: u128) -> u128 {
    while right != 0 {
        (left, right) = (right, left % right);
    }
    left
}

impl WaveformBinGeometry {
    fn from_frame(frame: &WaveformFrame) -> Option<Self> {
        let sample_rate = frame.identity.map_or(0, |identity| identity.sample_rate);
        if frame.bin_frames == 0 || frame.bin_count == 0 || sample_rate == 0 {
            return None;
        }
        let denominator = u128::from(frame.bin_count) * u128::from(sample_rate);
        let divisor = waveform_gcd(frame.bin_frames, denominator);
        Some(Self {
            numerator: frame.bin_frames / divisor,
            denominator: denominator / divisor,
            sample_rate,
        })
    }

    /// Express both widths in common integer ticks, cancelling before products.
    /// EOF truncation changes array lengths, not these rational bin widths.
    fn relative_widths(self, source: Self) -> (u128, u128) {
        let numerator_divisor = waveform_gcd(self.numerator, source.numerator);
        let denominator_divisor = waveform_gcd(self.denominator, source.denominator);
        (
            (self.numerator / numerator_divisor) * (source.denominator / denominator_divisor),
            (source.numerator / numerator_divisor) * (self.denominator / denominator_divisor),
        )
    }
}

/// Overlay new playback intervals. Only an unfinished display can grow to
/// follow PCM beyond its current span.
fn merge_progressive(
    display: &mut WaveformFrame,
    progressive: &WaveformFrame,
    after: u64,
    baseline: u64,
) {
    if progressive.peaks.is_empty() {
        return;
    }
    let Some(progressive_geometry) = WaveformBinGeometry::from_frame(progressive) else {
        return;
    };
    let display_geometry = if display.peaks.is_empty() {
        display.identity = progressive.identity;
        progressive_geometry
    } else if let Some(geometry) = WaveformBinGeometry::from_frame(display) {
        geometry
    } else {
        return;
    };
    let (width, source_width) = display_geometry.relative_widths(progressive_geometry);
    let exceeds_display = || {
        progressive
            .rms_spans
            .iter()
            .flatten()
            .map(|span| span.end)
            .max()
            .map_or_else(
                || {
                    progressive
                        .peaks
                        .iter()
                        .rposition(Option::is_some)
                        .is_some_and(|bin| {
                            (bin as u128 + 1) * source_width > display.peaks.len() as u128 * width
                        })
                },
                |end| {
                    u128::from(end) * display_geometry.denominator
                        > display_geometry.numerator
                            * display.peaks.len() as u128
                            * u128::from(progressive_geometry.sample_rate)
                },
            )
    };
    let geometry_changed = !display.complete && (display.peaks.is_empty() || exceeds_display());
    if geometry_changed {
        let bins = progressive.peaks.len();
        let (width, source_width) = progressive_geometry.relative_widths(display_geometry);
        for (peaks, rms, counts) in [
            (
                &mut display.peaks,
                &mut display.rms,
                &mut display.rms_counts,
            ),
            (
                &mut display.left_peaks,
                &mut display.left_rms,
                &mut display.left_rms_counts,
            ),
            (
                &mut display.right_peaks,
                &mut display.right_rms,
                &mut display.right_rms_counts,
            ),
        ] {
            // Only geometry growth needs replacement storage; never clone the
            // frame's unrelated history, identities or channel metadata.
            let old_peaks = std::mem::take(peaks);
            let old_rms = std::mem::take(rms);
            let old_counts = std::mem::take(counts);
            peaks.reserve(bins);
            rms.reserve(bins);
            counts.reserve(bins);
            let source = ChannelBins {
                peaks: &old_peaks,
                rms: &old_rms,
                counts: &old_counts,
            };
            let source_len = old_peaks.len() as u128;
            for bin in 0..bins {
                let start = bin as u128 * width;
                let end = start + width;
                let first = (start / source_width).min(source_len) as usize;
                let last = end.div_ceil(source_width).min(source_len) as usize;
                let (peak, rms_value, rms_count) =
                    source.rebin(first..last, start..end, source_width, |_| true);
                peaks.push(peak);
                rms.push(rms_value);
                counts.push(rms_count);
            }
        }
        display.span_seconds = progressive.span_seconds;
        // Keep the display's source identity, expressing the new width in its
        // sample-rate domain even if a scan used another decoder's sample rate.
        let divisor = waveform_gcd(
            u128::from(display_geometry.sample_rate),
            progressive_geometry.denominator,
        );
        display.bin_frames =
            progressive_geometry.numerator * (u128::from(display_geometry.sample_rate) / divisor);
        display.bin_count = (progressive_geometry.denominator / divisor) as u64;
    }
    let mut changed = geometry_changed;
    let (width, source_width) = if geometry_changed {
        (1, 1)
    } else {
        (width, source_width)
    };
    let identical_geometry = width == source_width;
    for bin in 0..display.peaks.len() {
        let start = bin as u128 * width;
        let end = (bin as u128 + 1) * width;
        let (first, last) = if identical_geometry {
            let first = bin.min(progressive.peaks.len());
            (first, (bin + 1).min(progressive.peaks.len()))
        } else {
            (
                (start / source_width).min(progressive.peaks.len() as u128) as usize,
                end.div_ceil(source_width)
                    .min(progressive.peaks.len() as u128) as usize,
            )
        };
        if !(first..last).any(|source| {
            progressive
                .bin_revisions
                .get(source)
                .is_some_and(|revision| *revision > after)
        }) {
            continue;
        }
        let epoch = if identical_geometry {
            0
        } else {
            (first..last)
                .filter(|source| {
                    progressive
                        .bin_revisions
                        .get(*source)
                        .is_some_and(|revision| *revision > baseline)
                })
                .map(|source| progressive.bin_epochs.get(source).copied().unwrap_or(0))
                .max()
                .unwrap_or(0)
        };
        for (peaks, rms, counts, source_peaks, source_rms, source_counts) in [
            (
                &mut display.peaks,
                &mut display.rms,
                &mut display.rms_counts,
                &progressive.peaks,
                &progressive.rms,
                &progressive.rms_counts,
            ),
            (
                &mut display.left_peaks,
                &mut display.left_rms,
                &mut display.left_rms_counts,
                &progressive.left_peaks,
                &progressive.left_rms,
                &progressive.left_rms_counts,
            ),
            (
                &mut display.right_peaks,
                &mut display.right_rms,
                &mut display.right_rms_counts,
                &progressive.right_peaks,
                &progressive.right_rms,
                &progressive.right_rms_counts,
            ),
        ] {
            if identical_geometry {
                let included = progressive.bin_revisions[bin] > baseline;
                peaks[bin] = source_peaks
                    .get(bin)
                    .copied()
                    .flatten()
                    .filter(|_| included);
                let value = source_rms.get(bin).copied().flatten().filter(|_| included);
                let count = if value.is_some() {
                    source_counts.get(bin).copied().unwrap_or(0)
                } else {
                    0
                };
                rms[bin] = value.filter(|_| count > 0);
                counts[bin] = count;
                continue;
            }
            let source = ChannelBins {
                peaks: source_peaks,
                rms: source_rms,
                counts: source_counts,
            };
            let (peak, rms_value, rms_count) =
                source.rebin(first..last, start..end, source_width, |index| {
                    progressive
                        .bin_revisions
                        .get(index)
                        .is_some_and(|revision| *revision > baseline)
                        && progressive.bin_epochs.get(index).copied().unwrap_or(0) == epoch
                });
            peaks[bin] = peak;
            rms[bin] = rms_value;
            counts[bin] = rms_count;
        }
        changed = true;
    }
    if changed {
        display.duration = display.duration.or(progressive.duration);
        // Pooling and replacement use identical bins for combined and stereo
        // peaks, preserving combined = max(left, right) from both PCM owners.
        display.max_peak = display.peaks.iter().flatten().copied().fold(1.0, f32::max);
        display.revision = display.revision.wrapping_add(1);
    }
}

enum PaintFrame<'a> {
    Full(&'a FullPreview),
    Progressive(parking_lot::RwLockReadGuard<'a, WaveformFrame>),
}

fn track_range(track: &Track) -> Option<PlaybackRange> {
    track.cue.as_ref().map(|cue| PlaybackRange {
        start_seconds: cue.start_seconds(),
        end_seconds: cue.end_seconds(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct WaveformColumn {
    left_rms: Option<f32>,
    left_peak: Option<f32>,
    right_rms: Option<f32>,
    right_peak: Option<f32>,
}

#[derive(Clone, Copy, PartialEq)]
struct WaveformMapping {
    rms_gain: f32,
    peak_gain: f32,
    peak_gamma: f32,
}

#[derive(Clone)]
enum DisplayIdentity {
    Progressive {
        source: Rc<Source>,
        decoder_hint: DecoderHint,
    },
    // Request generations are unique within this plot's Waveform owner.
    Full(u64),
}

impl PartialEq for DisplayIdentity {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Progressive {
                    source,
                    decoder_hint,
                },
                Self::Progressive {
                    source: other_source,
                    decoder_hint: other_hint,
                },
            ) => {
                (Rc::ptr_eq(source, other_source) || source == other_source)
                    && decoder_hint == other_hint
            }
            (Self::Full(generation), Self::Full(other)) => generation == other,
            _ => false,
        }
    }
}

#[derive(PartialEq)]
struct ColumnsKey {
    identity: DisplayIdentity,
    revision: u64,
    count: usize,
    mapping: WaveformMapping,
}

struct ColumnData {
    values: Vec<WaveformColumn>,
    has_known_component: bool,
    publication: RefCell<Option<(rivu_format::config::VisualizationPalette, Arc<GpuFrame>)>>,
}

struct Columns {
    key: ColumnsKey,
    data: Rc<ColumnData>,
}

#[derive(Default)]
struct WaveformPlot {
    // Only live panels own entries: no historical sizes, sources or revisions.
    columns: HashMap<u64, Columns>,
}

fn waveform_level(value: f32, gain: f32, gamma: f32) -> f32 {
    (value * gain).clamp(0.0, 1.0).powf(gamma)
}

fn pooled_side(
    peaks: &[Option<f32>],
    rms: &[Option<f32>],
    counts: &[u64],
    first: usize,
    end: usize,
    scale: f32,
    mapping: WaveformMapping,
) -> (Option<f32>, Option<f32>) {
    let peak = peaks[first..end]
        .iter()
        .flatten()
        .copied()
        .reduce(f32::max)
        .map(|value| waveform_level(value * scale, mapping.peak_gain, mapping.peak_gamma));
    let mut energy = 0.0_f64;
    let mut known = 0.0_f64;
    for (value, &count) in rms[first..end].iter().zip(&counts[first..end]) {
        if let Some(value) = value {
            let value = f64::from(*value);
            energy += value * value * count as f64;
            known += count as f64;
        }
    }
    let rms = (known != 0.0).then(|| {
        waveform_level(
            (energy / known).sqrt() as f32 * scale,
            mapping.rms_gain,
            0.86,
        )
    });
    (rms, peak)
}

impl WaveformPlot {
    fn retain_panels(&mut self, mut keep: impl FnMut(u64) -> bool) {
        self.columns.retain(|id, _| keep(*id));
    }

    fn clear_cache(&mut self) {
        self.columns.clear();
    }

    fn publication(
        &mut self,
        panel_id: u64,
        palette_id: rivu_format::config::VisualizationPalette,
        palette: &super::palette::PaletteLut,
    ) -> Result<Option<Arc<GpuFrame>>, String> {
        let columns = &self.columns.get(&panel_id).unwrap().data;
        if !columns.has_known_component {
            return Ok(None);
        }
        if let Some((retained_palette, frame)) = &*columns.publication.borrow()
            && *retained_palette == palette_id
        {
            return Ok(Some(Arc::clone(frame)));
        }
        let values: Vec<_> = columns
            .values
            .iter()
            .map(|column| GpuWaveformColumn {
                levels: [
                    column.left_rms,
                    column.left_peak,
                    column.right_rms,
                    column.right_peak,
                ]
                .map(|value| value.unwrap_or(f32::NAN)),
            })
            .collect();
        let gpu_palette = palette.waveform_gpu_palette()?;
        let max_palette_colors = gpu_palette.colors().len();
        let max_waveform_columns = values.len();
        let frame = GpuFrame::waveform(
            values,
            gpu_palette,
            gpui::GpuWaveformParams::default(),
            GpuLimits {
                max_waveform_columns,
                max_palette_colors,
                ..Default::default()
            },
        )
        .map_err(|error| error.to_string())?;
        *columns.publication.borrow_mut() = Some((palette_id, Arc::clone(&frame)));
        Ok(Some(frame))
    }
    #[cfg(test)]
    fn columns(&mut self, panel_id: u64, width: usize, frame: &WaveformFrame) -> &[WaveformColumn] {
        self.mapped_columns(
            panel_id,
            width,
            frame,
            WaveformMapping {
                rms_gain: 1.0,
                peak_gain: 1.0,
                peak_gamma: 1.0,
            },
        )
    }

    #[cfg(test)]
    fn mapped_columns(
        &mut self,
        panel_id: u64,
        width: usize,
        frame: &WaveformFrame,
        mapping: WaveformMapping,
    ) -> &[WaveformColumn] {
        let identity = DisplayIdentity::Progressive {
            source: Rc::new(Source::from_frame(frame).expect("test frame has a source")),
            decoder_hint: frame.decoder_hint,
        };
        self.columns_for_frame(panel_id, width, frame, identity, mapping);
        &self.columns[&panel_id].data.values
    }

    fn columns_for_frame(
        &mut self,
        panel_id: u64,
        width: usize,
        frame: &WaveformFrame,
        identity: DisplayIdentity,
        mapping: WaveformMapping,
    ) {
        let left_peaks = if frame.left_peaks.is_empty() {
            &frame.peaks
        } else {
            &frame.left_peaks
        };
        let (left_rms, left_counts) = if frame.left_rms.is_empty() {
            (&frame.rms, &frame.rms_counts)
        } else {
            (&frame.left_rms, &frame.left_rms_counts)
        };
        let right_peaks = if frame.right_peaks.is_empty() {
            &frame.peaks
        } else {
            &frame.right_peaks
        };
        let (right_rms, right_counts) = if frame.right_rms.is_empty() {
            (&frame.rms, &frame.rms_counts)
        } else {
            (&frame.right_rms, &frame.right_rms_counts)
        };
        let count = width.max(1).min(left_peaks.len());
        let key = ColumnsKey {
            identity,
            revision: frame.revision,
            count,
            mapping,
        };
        if self
            .columns
            .get(&panel_id)
            .is_some_and(|columns| columns.key == key)
        {
            return;
        }
        if let Some(data) = self
            .columns
            .values()
            .find(|columns| columns.key == key)
            .map(|columns| Rc::clone(&columns.data))
        {
            self.columns.insert(panel_id, Columns { key, data });
            return;
        }
        let previous = self
            .columns
            .remove(&panel_id)
            .filter(|columns| columns.key.identity == key.identity && columns.key.count == count);
        let scale = frame.max_peak.max(1.0).recip();
        let mut has_known_component = false;
        let values = (0..count).map(|column| {
            let first = column * left_peaks.len() / count;
            let end = (column + 1) * left_peaks.len() / count;
            let (left_rms, left_peak) = pooled_side(
                left_peaks,
                left_rms,
                left_counts,
                first,
                end,
                scale,
                mapping,
            );
            let (right_rms, right_peak) = pooled_side(
                right_peaks,
                right_rms,
                right_counts,
                first,
                end,
                scale,
                mapping,
            );
            has_known_component |= left_rms.is_some()
                || left_peak.is_some()
                || right_rms.is_some()
                || right_peak.is_some();
            WaveformColumn {
                left_rms,
                left_peak,
                right_rms,
                right_peak,
            }
        });
        let data = if let Some(mut previous) = previous {
            if let Some(data) = Rc::get_mut(&mut previous.data) {
                let mut changed = false;
                for (old, value) in data.values.iter_mut().zip(values) {
                    changed |= *old != value;
                    *old = value;
                }
                data.has_known_component = has_known_component;
                if changed {
                    *data.publication.get_mut() = None;
                }
                previous.data
            } else {
                // A revision may leave the display unchanged. Compare lazily so
                // siblings keep sharing without allocating or copying columns.
                let mut replacement: Option<Vec<WaveformColumn>> = None;
                for (index, value) in values.enumerate() {
                    if let Some(replacement) = &mut replacement {
                        replacement.push(value);
                    } else if previous.data.values[index] != value {
                        let mut changed = Vec::with_capacity(count);
                        changed.extend_from_slice(&previous.data.values[..index]);
                        changed.push(value);
                        replacement = Some(changed);
                    }
                }
                if let Some(values) = replacement {
                    Rc::new(ColumnData {
                        values,
                        has_known_component,
                        publication: RefCell::new(None),
                    })
                } else {
                    previous.data
                }
            }
        } else {
            let values = values.collect();
            Rc::new(ColumnData {
                values,
                has_known_component,
                publication: RefCell::new(None),
            })
        };
        self.columns.insert(panel_id, Columns { key, data });
    }
}

fn smooth_ping_pong(position: f64, period: f64) -> f64 {
    let phase = position.rem_euclid(period) / period;
    let ramp = if phase <= 0.5 {
        phase * 2.0
    } else {
        (1.0 - phase) * 2.0
    };
    let eased = ramp * ramp * (3.0 - 2.0 * ramp);
    eased * 2.0 - 1.0
}

/// A slow, periodic spline-like motion. Both ends have zero velocity, so the
/// playhead changes direction rhythmically instead of vibrating at high speed.
fn cursor_wobble(position: f64) -> f32 {
    if !position.is_finite() {
        return 0.0;
    }
    (0.68 * smooth_ping_pong(position, 5.0) + 0.32 * smooth_ping_pong(position + 1.4, 8.0)) as f32
}

fn preview_available(source: &Source, frame: &WaveformFrame) -> bool {
    source.matches_target(frame) && frame.peaks.iter().any(Option::is_some)
}

fn timeline(frame: &WaveformFrame, duration: Option<f64>) -> Option<f64> {
    if frame.complete {
        return frame.duration;
    }
    if frame.span_seconds.is_finite() && frame.span_seconds > 0.0 {
        Some(frame.span_seconds)
    } else {
        frame.duration.or(duration)
    }
}

fn progress(position: f64, duration: Option<f64>) -> Option<f32> {
    duration
        .filter(|value| value.is_finite() && *value > 0.0 && position.is_finite())
        .map(|duration| (position / duration).clamp(0.0, 1.0) as f32)
}
fn seek_seconds(position: Pixels, left: Pixels, width: Pixels, duration: f64) -> f64 {
    let fraction = ((position - left) / width.max(px(1.0))).clamp(0.0, 1.0);
    f64::from(fraction) * duration
}

#[derive(Default)]
struct WaveformInteraction {
    panels: HashMap<u64, (Bounds<Pixels>, Option<f64>)>,
    active_panel: Option<u64>,
    // Pointer interpretation is fixed at press; playback can change mid-drag.
    seek_duration: Option<f64>,
}

impl WaveformInteraction {
    fn seek_seconds(&self, position: Point<Pixels>, panel_id: Option<u64>) -> Option<f64> {
        let panel_id = panel_id.or(self.active_panel)?;
        let (bounds, _) = self.panels.get(&panel_id)?;
        if bounds.size.width <= px(0.0) || bounds.size.height <= px(0.0) {
            return None;
        }
        Some(seek_seconds(
            position.x,
            bounds.left(),
            bounds.size.width,
            self.seek_duration?,
        ))
    }
}

pub enum WaveformEvent {
    Preview { generation: u64, seconds: f64 },
    Seek { generation: u64, seconds: f64 },
    Cancelled { generation: u64 },
}
impl EventEmitter<WaveformEvent> for Waveform {}

#[derive(Clone, Copy, Debug)]
pub struct WaveformViewState {
    pub panel_id: u64,
    pub position: f64,
    pub duration: Option<f64>,
    pub options: rivu_format::config::AudioVisualizerOptions,
}

pub struct Waveform {
    enabled: bool,
    shared: Arc<RwLock<WaveformFrame>>,
    source: Option<Rc<Source>>,
    revision: Option<u64>,
    plot: Rc<RefCell<WaveformPlot>>,
    generation: u64,
    manual: Option<ManualRequest>,
    full: Option<FullPreview>,
    manual_error: Option<SharedString>,
    interaction: Rc<RefCell<WaveformInteraction>>,
    dragging: bool,
    seek_generation: u64,
    seek_enabled: bool,
}

impl Waveform {
    pub fn new(shared: Arc<RwLock<WaveformFrame>>) -> Self {
        Self {
            enabled: true,
            shared,
            source: None,
            revision: None,
            plot: Rc::new(RefCell::new(WaveformPlot::default())),
            generation: 0,
            manual: None,
            full: None,
            manual_error: None,
            interaction: Rc::new(RefCell::new(WaveformInteraction::default())),
            dragging: false,
            seek_generation: 0,
            seek_enabled: true,
        }
    }

    /// Suspend display work and cancel pending scans while retaining bounded
    /// statistics. Resuming ordinary sync never starts a decoder scan.
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        if enabled {
            return;
        }
        self.cancel_pending();
        self.revision = None;
        self.plot.borrow_mut().columns = HashMap::new();
        *self.interaction.borrow_mut() = WaveformInteraction::default();
        let _ = self.set_seek_enabled(false);
    }

    fn release_seek_capture(&mut self) {
        self.dragging = false;
        let mut interaction = self.interaction.borrow_mut();
        interaction.active_panel = None;
        interaction.seek_duration = None;
    }

    pub fn cancel_seek(&mut self) {
        self.seek_generation = self.seek_generation.wrapping_add(1);
        self.release_seek_capture();
    }

    pub fn accepts_seek_event(&self, generation: u64) -> bool {
        self.seek_enabled && self.seek_generation == generation
    }

    /// Called after the window's release dispatch. A normally released capture
    /// must keep its queued Seek valid; only an unhandled release is cancelled.
    pub fn cancel_unreleased_seek(&mut self) -> Option<u64> {
        if !self.dragging {
            return None;
        }
        let generation = self.seek_generation;
        self.cancel_seek();
        Some(generation)
    }

    fn cancel_unavailable_capture(&mut self) -> Option<u64> {
        let unavailable = {
            let interaction = self.interaction.borrow();
            interaction
                .active_panel
                .is_some_and(|id| !interaction.panels.contains_key(&id))
        };
        unavailable.then(|| self.cancel_unreleased_seek()).flatten()
    }

    fn remove_interaction_panel(&mut self, panel_id: u64) -> Option<u64> {
        self.interaction.borrow_mut().panels.remove(&panel_id);
        self.cancel_unavailable_capture()
    }

    fn retain_interaction_panels(&mut self, mut keep: impl FnMut(u64) -> bool) -> Option<u64> {
        self.interaction
            .borrow_mut()
            .panels
            .retain(|id, _| keep(*id));
        self.cancel_unavailable_capture()
    }

    /// Returns the generation whose preview or queued seek was invalidated.
    pub fn set_seek_enabled(&mut self, enabled: bool) -> Option<u64> {
        if self.seek_enabled == enabled {
            return None;
        }
        self.seek_enabled = enabled;
        if enabled {
            return None;
        }
        let generation = self.seek_generation;
        self.cancel_seek();
        Some(generation)
    }

    pub fn retain_panels(&mut self, keep: impl Fn(u64) -> bool, cx: &mut Context<Self>) {
        self.plot.borrow_mut().retain_panels(&keep);
        if let Some(generation) = self.retain_interaction_panels(keep) {
            cx.emit(WaveformEvent::Cancelled { generation });
        }
    }
    /// The caller chooses the playing track, or the selected track before play.
    /// Content fingerprints invalidate previews; metadata and visibility do not.
    pub fn sync(&mut self, track: Option<&Track>, cx: &mut Context<Self>) {
        if self.sync_state(track) {
            cx.notify();
        }
    }

    fn sync_state(&mut self, track: Option<&Track>) -> bool {
        if !self.enabled {
            return false;
        }
        let source_changed = self.sync_source(track);
        let requests_retired = self
            .manual
            .as_ref()
            .is_some_and(|request| request.request_epoch != self.shared.read().request_epoch);
        if requests_retired {
            self.cancel_pending();
        }
        let (revision, provenance_changed) = {
            let shared = self.shared.read();
            let changed = self
                .full
                .as_ref()
                .is_some_and(|full| !full.matches_progressive(&shared))
                || self.manual.as_ref().is_some_and(|request| {
                    request.source.matches_target(&shared)
                        && request
                            .identity
                            .is_some_and(|identity| shared.identity != Some(identity))
                });
            (shared.revision, changed)
        };
        if provenance_changed {
            self.cancel_full();
        }
        if let Some(full) = self.full.as_mut() {
            let shared = self.shared.read();
            if shared.revision != full.progressive_revision
                && full.source.matches_target(&shared)
                && full.matches_progressive(&shared)
            {
                merge_progressive(
                    &mut full.frame,
                    &shared,
                    full.progressive_revision,
                    full.baseline_revision,
                );
                full.progressive_revision = shared.revision;
            }
        }
        let changed = source_changed
            || requests_retired
            || provenance_changed
            || self.revision != Some(revision);
        self.revision = Some(revision);
        changed
    }

    fn sync_source(&mut self, track: Option<&Track>) -> bool {
        let target = if let Some(track) = track {
            let shared = self.shared.read();
            let active = shared.source_generation.is_some() && shared.path.is_some();
            let path = if active {
                shared.path.as_ref().unwrap()
            } else {
                &track.path
            };
            let range = if active {
                shared.range
            } else {
                track_range(track)
            };
            if self.source.as_ref().is_some_and(|source| {
                source.path == *path
                    && source.range == range
                    && source.fingerprint == track.fingerprint
                    && source.saved_decoder_hint == track.decoder_hint
            }) {
                return false;
            }
            Some(Source {
                path: path.clone(),
                range,
                fingerprint: track.fingerprint.clone(),
                saved_decoder_hint: track.decoder_hint,
                decoder_hint: if active {
                    shared.decoder_hint
                } else {
                    track.decoder_hint
                },
            })
        } else {
            if self.source.is_none() {
                return false;
            }
            None
        };
        self.cancel_full();
        self.plot.borrow_mut().clear_cache();
        self.source = target.map(Rc::new);
        true
    }

    /// Capture display identity for an authoritative remote full scan.
    /// Replacing or releasing the request also closes its remote connection.
    pub fn prepare_full(
        &mut self,
        track: &Track,
        cx: &mut Context<Self>,
    ) -> (u64, futures::channel::oneshot::Receiver<()>) {
        self.sync(Some(track), cx);
        let (generation, _) = self.start_full(track.decoder_hint);
        let (cancel, cancelled) = futures::channel::oneshot::channel();
        self.manual
            .as_mut()
            .expect("full request is present")
            .remote_cancel = Some(cancel);
        cx.notify();
        (generation, cancelled)
    }

    pub fn complete_full(
        &mut self,
        generation: u64,
        result: anyhow::Result<WaveformFrame>,
        cx: &mut Context<Self>,
    ) {
        if self.finish_full(generation, result) {
            cx.notify();
        }
    }

    pub fn progress_full(
        &mut self,
        generation: u64,
        frame: &WaveformFrame,
        cx: &mut Context<Self>,
    ) {
        if self.update_full(generation, frame) {
            cx.notify();
        }
    }

    fn update_full(&mut self, generation: u64, frame: &WaveformFrame) -> bool {
        let Some(request) = self.manual.as_ref() else {
            return false;
        };
        let shared = self.shared.read();
        let live_target = request.source.matches_target(&shared);
        if generation != self.generation
            || request.cancelled.load(Ordering::Relaxed)
            || request.request_epoch != shared.request_epoch
            || !self
                .source
                .as_ref()
                .is_some_and(|source| source.same_target(&request.source))
            || !request.source.matches(frame)
            || (live_target && !scan_matches_progressive(frame, &shared))
        {
            return false;
        }
        let reuse = self.full.as_ref().is_some_and(|full| {
            full.source.same_target(&request.source) && full.matches_progressive(&shared)
        });
        if !reuse {
            self.full = Some(FullPreview {
                source: Rc::clone(&request.source),
                generation,
                live_generation: request.live_generation,
                frame: if live_target {
                    shared.clone()
                } else {
                    frame.clone()
                },
                progressive_revision: shared.revision,
                baseline_revision: request.progressive_revision,
                identity: request.identity,
            });
            self.plot.borrow_mut().clear_cache();
        }
        let full = self.full.as_mut().unwrap();
        full.generation = generation;
        full.baseline_revision = request.progressive_revision;
        if reuse || live_target {
            merge_progressive(&mut full.frame, frame, 0, 0);
        }
        if let (Some(display), Some(result)) = (&mut full.frame.identity, frame.identity) {
            display.content = result.content;
        }
        full.frame.source_generation = frame.source_generation;
        if live_target {
            merge_progressive(
                &mut full.frame,
                &shared,
                request.progressive_revision,
                request.progressive_revision,
            );
        }
        full.frame.complete = false;
        full.progressive_revision = shared.revision;
        true
    }

    fn start_full(&mut self, decoder_hint: DecoderHint) -> (u64, Arc<AtomicBool>) {
        self.cancel_pending();
        let cancelled = Arc::new(AtomicBool::new(false));
        cancelled.store(!self.enabled, Ordering::Relaxed);
        let shared = self.shared.read();
        self.manual = Some(ManualRequest {
            source: Rc::new(Source {
                decoder_hint,
                ..self
                    .source
                    .as_deref()
                    .expect("full preview source is present")
                    .clone()
            }),
            request_epoch: shared.request_epoch,
            live_generation: shared.source_generation,
            cancelled: Arc::clone(&cancelled),
            remote_cancel: None,
            progressive_revision: shared.revision,
            identity: self
                .source
                .as_ref()
                .filter(|source| source.matches_target(&shared))
                .and(shared.identity),
        });
        self.manual_error = None;
        (self.generation, cancelled)
    }

    fn cancel_full(&mut self) {
        self.cancel_pending();
        if self.full.take().is_some() {
            self.plot.borrow_mut().clear_cache();
        }
        self.manual_error = None;
    }

    fn cancel_pending(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(request) = self.manual.take() {
            request.cancelled.store(true, Ordering::Relaxed);
        }
        self.manual_error = None;
    }

    fn finish_full(&mut self, generation: u64, result: anyhow::Result<WaveformFrame>) -> bool {
        let Some(request) = self.manual.as_ref() else {
            return false;
        };
        if generation != self.generation {
            return false;
        }
        let mut completed = None;
        let result = (|| {
            let shared = self.shared.read();
            if request.cancelled.load(Ordering::Relaxed)
                || request.request_epoch != shared.request_epoch
            {
                return Ok(());
            }
            let mut result = result?;
            if !self
                .source
                .as_ref()
                .is_some_and(|source| source.same_target(&request.source))
                || !request.source.matches(&result)
                || (request.source.matches_target(&shared)
                    && request
                        .identity
                        .is_some_and(|identity| shared.identity != Some(identity)))
                || (request.source.matches_target(&shared)
                    && !scan_matches_progressive(&result, &shared))
            {
                anyhow::bail!("Full waveform source changed before completion");
            }
            result.complete = true;
            if request.source.matches_target(&shared) {
                merge_progressive(
                    &mut result,
                    &shared,
                    request.progressive_revision,
                    request.progressive_revision,
                );
            }
            completed = Some(FullPreview {
                source: Rc::clone(&request.source),
                generation,
                live_generation: request.live_generation,
                frame: result,
                progressive_revision: shared.revision,
                baseline_revision: request.progressive_revision,
                identity: request.identity,
            });
            Ok(())
        })();
        if let Some(completed) = completed {
            self.plot.borrow_mut().clear_cache();
            self.full = Some(completed);
        }
        self.manual = None;
        self.manual_error = result.err().map(|error| format!("{error:#}").into());
        true
    }

    fn full_preview(&self, progressive: &WaveformFrame) -> Option<&FullPreview> {
        self.full.as_ref().filter(|full| {
            full.matches_progressive(progressive)
                && self
                    .source
                    .as_ref()
                    .is_some_and(|source| source.same_target(&full.source))
        })
    }

    fn paint_frame(&self, source: &Source, generation: Option<u64>) -> Option<PaintFrame<'_>> {
        if !self.enabled
            || !self
                .source
                .as_ref()
                .is_some_and(|current| current.same_target(source))
        {
            return None;
        }
        let progressive = self.shared.read();
        if let Some(generation) = generation {
            // Cached scenes may observe rolling updates to their scan, but must
            // never adopt a replacement scan or revive an invalidated source.
            let full = self
                .full_preview(&progressive)
                .filter(|full| full.generation == generation)?;
            drop(progressive);
            Some(PaintFrame::Full(full))
        } else {
            // Borrow progressive bins only while pooling, not during GPU paint.
            Some(PaintFrame::Progressive(progressive))
        }
    }

    fn display_frame<'a>(&'a self, progressive: &'a WaveformFrame) -> &'a WaveformFrame {
        self.full_preview(progressive)
            .map_or(progressive, |full| &full.frame)
    }

    fn manual_message(&self, i18n: &VisualLabels) -> Option<SharedString> {
        self.manual_error
            .as_ref()
            .map(|error| i18n.waveform_error(error.as_ref()).into())
    }

    fn seek_from_position(
        &mut self,
        position: Point<Pixels>,
        panel_id: Option<u64>,
        preview: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.seek_enabled {
            return;
        }
        let Some(seconds) = self.interaction.borrow().seek_seconds(position, panel_id) else {
            return;
        };
        cx.emit(if preview {
            WaveformEvent::Preview {
                generation: self.seek_generation,
                seconds,
            }
        } else {
            WaveformEvent::Seek {
                generation: self.seek_generation,
                seconds,
            }
        });
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.seek_enabled {
            return;
        }
        let capture =
            self.interaction
                .borrow()
                .panels
                .iter()
                .find_map(|(id, (bounds, duration))| {
                    bounds.contains(&event.position).then_some((*id, *duration))
                });
        let Some((panel_id, Some(duration))) = capture else {
            return;
        };
        self.seek_generation = self.seek_generation.wrapping_add(1);
        self.dragging = true;
        {
            let mut interaction = self.interaction.borrow_mut();
            interaction.active_panel = Some(panel_id);
            interaction.seek_duration = Some(duration);
        }
        self.seek_from_position(event.position, Some(panel_id), true, cx);
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.dragging {
            self.seek_from_position(event.position, None, true, cx);
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.dragging {
            self.seek_from_position(event.position, None, false, cx);
        }
        // Keep the just-emitted Seek valid until its subscriber consumes it.
        self.release_seek_capture();
    }

    /// Position and duration are relative to the selected track/CUE segment.
    /// Pass position zero for a selection preview rather than another track's
    /// playback position. The caller observes this entity for data changes.
    pub fn view(
        &mut self,
        theme: &'static rivu_format::palette::Palette,
        i18n: &Arc<VisualLabels>,
        state: WaveformViewState,
        config: &VisualParameters,
        background_alpha: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let WaveformViewState {
            panel_id,
            position,
            duration,
            options,
        } = state;
        let panel = div()
            .id(("waveform", panel_id))
            .relative()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(rgb(config.visualization_background.rgb()).alpha(background_alpha));
        let Some(source) = self.source.as_deref() else {
            self.plot.borrow_mut().columns.remove(&panel_id);
            if let Some(generation) = self.remove_interaction_panel(panel_id) {
                cx.emit(WaveformEvent::Cancelled { generation });
            }
            return panel.into_any_element();
        };
        let status = self.manual_message(i18n);
        let (available, label_duration, full_generation, source) = {
            let shared = self.shared.read();
            let frame = self.display_frame(&shared);
            let full = self.full_preview(&shared);
            (
                preview_available(source, frame),
                timeline(frame, duration),
                full.map(|full| full.generation),
                Rc::clone(full.map_or_else(
                    || self.source.as_ref().expect("preview source is present"),
                    |full| &full.source,
                )),
            )
        };
        if !available {
            self.plot.borrow_mut().columns.remove(&panel_id);
            if let Some(generation) = self.remove_interaction_panel(panel_id) {
                cx.emit(WaveformEvent::Cancelled { generation });
            }
            return panel
                .children(status.map(super::visualization_status))
                .into_any_element();
        }
        let waveform = Rc::clone(&self.plot);
        let palette = super::palette::active_palette_lut(config.visualization_palette);
        let config_palette = config.visualization_palette;
        let error_i18n = Arc::clone(i18n);
        let error_theme = theme;
        let water = rgb(config.waveform_cursor_color.rgb());
        let glow = config.waveform_glow;
        let labels = options.labels;
        let rms_gain = config.waveform_rms_gain;
        let peak_gain = config.waveform_peak_gain;
        let peak_gamma = config.waveform_peak_gamma;
        let interaction = Rc::clone(&self.interaction);
        if label_duration.is_some() {
            interaction
                .borrow_mut()
                .panels
                .insert(panel_id, (Bounds::default(), label_duration));
        } else if let Some(generation) = self.remove_interaction_panel(panel_id) {
            cx.emit(WaveformEvent::Cancelled { generation });
        }
        let prepaint_interaction = Rc::clone(&interaction);
        let owner = cx.entity().downgrade();
        let paint_owner = owner.clone();
        let mouse_down = cx.listener(Self::mouse_down);
        let mouse_move = cx.listener(Self::mouse_move);
        let mouse_up = cx.listener(Self::mouse_up);
        let mouse_up_out = cx.listener(Self::mouse_up);
        gpui::container_query(move |available, _, cx| {
            let labels = labels && available.height > px(32.0);
            if available.width <= px(16.0) || available.height <= px(16.0) {
                waveform.borrow_mut().columns.remove(&panel_id);
                let _ = owner.update(cx, |waveform, cx| {
                    if let Some(generation) = waveform.remove_interaction_panel(panel_id) {
                        cx.emit(WaveformEvent::Cancelled { generation });
                    }
                });
                return panel
                    .children(status.map(super::visualization_status))
                    .into_any_element();
            }
            panel
                .child(
                    div()
                        .size_full()
                        .on_mouse_down(MouseButton::Left, mouse_down)
                        .on_mouse_move(mouse_move)
                        .on_mouse_up(MouseButton::Left, mouse_up)
                        .on_mouse_up_out(MouseButton::Left, mouse_up_out)
                        .child(
                            canvas(
                                move |bounds, _, _| {
                                    let plot = (bounds.size.width > px(16.0)
                                        && bounds.size.height
                                            > px(if labels { 32.0 } else { 16.0 }))
                                    .then(|| {
                                        Bounds::new(
                                            bounds.origin + point(px(8.0), px(8.0)),
                                            size(
                                                bounds.size.width - px(16.0),
                                                bounds.size.height
                                                    - px(if labels { 32.0 } else { 16.0 }),
                                            ),
                                        )
                                    });
                                    if let Some(entry) =
                                        prepaint_interaction.borrow_mut().panels.get_mut(&panel_id)
                                    {
                                        entry.0 = plot.unwrap_or_default();
                                    }
                                },
                                move |bounds, _, window, cx| {
                                    if bounds.size.width <= px(16.0)
                                        || bounds.size.height
                                            <= px(if labels { 32.0 } else { 16.0 })
                                    {
                                        waveform.borrow_mut().columns.remove(&panel_id);
                                        return;
                                    }
                                    let plot = Bounds::new(
                                        bounds.origin + point(px(8.0), px(8.0)),
                                        size(
                                            bounds.size.width - px(16.0),
                                            bounds.size.height
                                                - px(if labels { 32.0 } else { 16.0 }),
                                        ),
                                    );
                                    let mut waveform = waveform.borrow_mut();
                                    let progress = {
                                        let Some(owner) = paint_owner.upgrade() else {
                                            waveform.columns.remove(&panel_id);
                                            return;
                                        };
                                        let Some(selected) =
                                            owner.read(cx).paint_frame(&source, full_generation)
                                        else {
                                            waveform.columns.remove(&panel_id);
                                            return;
                                        };
                                        let (frame, identity) = match &selected {
                                            PaintFrame::Full(full) => (
                                                &full.frame,
                                                DisplayIdentity::Full(full.generation),
                                            ),
                                            PaintFrame::Progressive(frame) => (
                                                &**frame,
                                                DisplayIdentity::Progressive {
                                                    source: Rc::clone(&source),
                                                    decoder_hint: frame.decoder_hint,
                                                },
                                            ),
                                        };
                                        if !source.matches_target(frame) {
                                            waveform.columns.remove(&panel_id);
                                            return;
                                        }
                                        waveform.columns_for_frame(
                                            panel_id,
                                            (plot.size.width / px(1.0)) as usize,
                                            frame,
                                            identity,
                                            WaveformMapping {
                                                rms_gain,
                                                peak_gain,
                                                peak_gamma,
                                            },
                                        );
                                        progress(position, timeline(frame, duration))
                                    };
                                    let width_px = (plot.size.width / px(1.0)).ceil().max(1.0);
                                    let result = (|| {
                                        if let Some(frame) = waveform.publication(
                                            panel_id,
                                            config_palette,
                                            &palette,
                                        )? {
                                            window
                                                .paint_gpu(
                                                    Bounds::new(
                                                        plot.origin,
                                                        size(px(width_px), plot.size.height),
                                                    ),
                                                    GpuSource::Fixed(frame),
                                                )
                                                .map_err(|error| error.to_string())?;
                                        }
                                        Ok::<(), String>(())
                                    })();
                                    if let Err(error) = result {
                                        window.paint_quad(fill(
                                            Bounds::new(
                                                plot.origin,
                                                size(plot.size.width, px(22.0)),
                                            ),
                                            rgb(error_theme.error_bg),
                                        ));
                                        super::labels::paint_label(
                                            error_i18n.visual_error(error.as_str()).into(),
                                            plot.origin + point(px(6.0), px(3.0)),
                                            error_theme.error,
                                            window,
                                            cx,
                                        );
                                        return;
                                    }
                                    if let Some(fraction) = progress {
                                        // Slow periodic easing gives the droplet a deliberate rhythm;
                                        // it never snaps at a cycle boundary.
                                        let jitter = cursor_wobble(position) * 0.8;
                                        let cursor_center = plot.center().y + px(jitter);
                                        let scale = window.scale_factor();
                                        let line_width = px((1.5 * scale).round().max(1.0) / scale);
                                        let line_left = px((f32::from(
                                            plot.left() + plot.size.width * fraction
                                                - line_width * 0.5,
                                        ) * scale)
                                            .round()
                                            / scale);
                                        let x = line_left + line_width * 0.5;
                                        let cursor_top = (cursor_center - px(22.0)).max(plot.top());
                                        let cursor_bottom =
                                            (cursor_center + px(22.0)).min(plot.bottom());
                                        if glow > 0.0 {
                                            window.paint_quad(fill(
                                                Bounds::new(
                                                    point(x - px(2.0), cursor_top),
                                                    size(px(4.0), cursor_bottom - cursor_top),
                                                ),
                                                water.alpha(0.06 * glow),
                                            ));
                                        }
                                        // Keep the short line close to the droplet, without
                                        // cutting through its body. Small panels use only the line.
                                        let line_gap = if plot.size.height >= px(24.0) {
                                            px(5.0)
                                        } else {
                                            px(0.0)
                                        };
                                        for (top, bottom) in [
                                            (cursor_top, cursor_center - line_gap),
                                            (cursor_center + line_gap, cursor_bottom),
                                        ] {
                                            if bottom > top {
                                                window.paint_quad(fill(
                                                    Bounds::new(
                                                        point(line_left, top),
                                                        size(line_width, bottom - top),
                                                    ),
                                                    water.alpha(0.7),
                                                ));
                                            }
                                        }
                                        if plot.size.height >= px(24.0) {
                                            if glow > 0.0 {
                                                let mut halo = fill(
                                                    Bounds::new(
                                                        point(x - px(5.5), cursor_center - px(6.0)),
                                                        size(px(11.0), px(12.0)),
                                                    ),
                                                    water.alpha(0.08 * glow),
                                                );
                                                halo.corner_radii = px(5.5).into();
                                                window.paint_quad(halo);
                                            }
                                            window.paint_quad(fill(
                                                Bounds::new(
                                                    point(x - px(1.0), cursor_center - px(5.0)),
                                                    size(px(2.0), px(2.0)),
                                                ),
                                                water,
                                            ));
                                            let mut droplet = fill(
                                                Bounds::new(
                                                    point(x - px(3.5), cursor_center - px(4.0)),
                                                    size(px(7.0), px(8.0)),
                                                ),
                                                water,
                                            );
                                            droplet.corner_radii = px(3.5).into();
                                            window.paint_quad(droplet);
                                        }
                                    }
                                },
                            )
                            .size_full(),
                        ),
                )
                .when(labels, |panel| {
                    panel.child(
                        rivu_ui::row()
                            .absolute()
                            .bottom_0()
                            .left_0()
                            .w_full()
                            .px_2()
                            .justify_between()
                            .text_xs()
                            .text_color(rgb(0xb1bbc5))
                            .child("0:00")
                            .child(
                                label_duration.map_or_else(
                                    || "—".into(),
                                    rivu_presentation::time::format_time,
                                ),
                            ),
                    )
                })
                .children(status.map(|message| {
                    super::visualization_status(message)
                        .absolute()
                        .top_0()
                        .left_0()
                }))
                .into_any_element()
        })
        .into_any_element()
    }
}

impl Drop for Waveform {
    fn drop(&mut self) {
        self.cancel_full();
    }
}

struct ChannelBins<'a> {
    peaks: &'a [Option<f32>],
    rms: &'a [Option<f32>],
    counts: &'a [u64],
}

impl ChannelBins<'_> {
    #[inline]
    fn rebin(
        &self,
        sources: std::ops::Range<usize>,
        range: std::ops::Range<u128>,
        source_width: u128,
        include: impl Fn(usize) -> bool,
    ) -> (Option<f32>, Option<f32>, u64) {
        let len = self.peaks.len();
        let first = sources.start.min(len);
        let last = sources.end.min(len);
        let mut peak: Option<f32> = None;
        let mut energy = 0.0;
        let mut count = 0.0;
        for source in first..last {
            if !include(source) {
                continue;
            }
            if let Some(value) = self.peaks[source] {
                peak = Some(peak.unwrap_or(0.0).max(value));
            }
            if let Some(value) = self.rms.get(source).copied().flatten() {
                let overlap = range.end.min((source as u128 + 1) * source_width)
                    - range.start.max(source as u128 * source_width);
                let weight = self.counts.get(source).copied().unwrap_or(0) as f64
                    * (overlap as f64 / source_width as f64);
                energy += f64::from(value).powi(2) * weight;
                count += weight;
            }
        }
        let rms = (count > 0.0).then(|| (energy / count).sqrt() as f32);
        let rounded_count = if count > 0.0 {
            (count.round() as u64).max(1)
        } else {
            0
        };
        (peak, rms, rounded_count)
    }
}

#[cfg(test)]
mod tests;
