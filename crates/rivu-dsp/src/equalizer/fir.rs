//! Linear-phase equalization with a bounded, uniformly partitioned FIR.
//!
//! The desired magnitude is the selected parametric EQ's settled response. A
//! frequency-sampled, Blackman-windowed symmetric impulse approximates that
//! magnitude; it deliberately does not preserve the IIR's nonlinear phase.
//! Preparation owns FFT planning and allocation. Processing uses fixed 256-frame
//! partitions, no allocation, no file access, and no output limiting. The causal
//! delay includes both the symmetric kernel's group delay and one partition of
//! buffering. Offline callers flush zeros, discard `latency_frames()`, and keep
//! their original frame count to obtain source-aligned, zero-extended audio.
use std::{
    f64::consts::PI,
    sync::{Arc, Mutex},
};

use rustfft::{Fft, FftPlanner, num_complex::Complex};

use super::config::{ChannelTarget, EqualizerConfig, FilterKind, MAX_CHANNELS, validate_taps};
use anyhow::{Result, ensure};

/// Causal block buffering included in FIR latency and tail lengths.
pub const PARTITION: usize = 256;
const FFT_SIZE: usize = PARTITION * 2;

pub struct FirEqualizer {
    channels: usize,
    taps: usize,
    bypass: bool,
    poisoned: bool,
    partitions: usize,
    position: usize,
    history_position: usize,
    kernels: Vec<Complex<f32>>,
    channel_kernels: Vec<usize>,
    histories: Vec<Complex<f32>>,
    output: Vec<f32>,
    overlap: Vec<f32>,
    sum: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    forward: Option<Arc<dyn Fft<f32>>>,
    inverse: Option<Arc<dyn Fft<f32>>>,
}

impl FirEqualizer {
    pub fn new(
        config: &EqualizerConfig,
        sample_rate: u32,
        channels: usize,
        taps: usize,
    ) -> Result<Self> {
        validate_taps(taps)?;
        config.validate_for_stream(sample_rate, channels)?;
        ensure!(
            channels <= MAX_CHANNELS,
            "FIR supports at most {MAX_CHANNELS} channels"
        );
        let bypass = !config.enabled;
        let (forward, inverse, scratch_len) = if bypass {
            (None, None, 0)
        } else {
            let mut planner = FftPlanner::new();
            let forward = planner.plan_fft_forward(FFT_SIZE);
            let inverse = planner.plan_fft_inverse(FFT_SIZE);
            let scratch_len = forward
                .get_inplace_scratch_len()
                .max(inverse.get_inplace_scratch_len());
            (Some(forward), Some(inverse), scratch_len)
        };
        let partitions = if bypass { 0 } else { taps.div_ceil(PARTITION) };
        let spectra_len = channels * partitions * FFT_SIZE;
        // Share immutable spectra only for identical ordered effective filters.
        // Histories, overlap, and output remain channel-local.
        let mut representatives = [0; MAX_CHANNELS];
        let mut banks = 0;
        let mut channel_kernels = Vec::with_capacity(if bypass { 0 } else { channels });
        if !bypass {
            for channel in 0..channels {
                let bank = representatives[..banks]
                    .iter()
                    .position(|&other| same_selection(config, channel, other))
                    .unwrap_or_else(|| {
                        representatives[banks] = channel;
                        banks += 1;
                        banks - 1
                    });
                channel_kernels.push(bank);
            }
        }
        let mut equalizer = Self {
            channels,
            taps,
            bypass,
            poisoned: false,
            partitions,
            position: 0,
            history_position: 0,
            kernels: vec![Complex::default(); banks * partitions * FFT_SIZE],
            channel_kernels,
            histories: vec![Complex::default(); spectra_len],
            output: vec![0.0; if bypass { 0 } else { channels * PARTITION }],
            overlap: vec![0.0; if bypass { 0 } else { channels * PARTITION }],
            sum: vec![Complex::default(); if bypass { 0 } else { FFT_SIZE }],
            scratch: vec![Complex::default(); scratch_len],
            forward,
            inverse,
        };
        if !bypass {
            KernelDesigner::with_cached(sample_rate, taps, |designer| -> Result<()> {
                for (bank, &channel) in representatives[..banks].iter().enumerate() {
                    let impulse = designer.design(config, sample_rate, channels, channel)?;
                    let bank_start = bank * partitions * FFT_SIZE;
                    let kernels =
                        &mut equalizer.kernels[bank_start..bank_start + partitions * FFT_SIZE];
                    for (kernel, coefficients) in kernels
                        .as_chunks_mut::<FFT_SIZE>()
                        .0
                        .iter_mut()
                        .zip(impulse.chunks(PARTITION))
                    {
                        // Each kernel starts zeroed, including its FFT padding.
                        for (bin, &value) in kernel.iter_mut().zip(coefficients) {
                            bin.re = value;
                        }
                        equalizer
                            .forward
                            .as_ref()
                            .expect("active FIR has FFT plans")
                            .process_with_scratch(kernel, &mut equalizer.scratch);
                        ensure!(finite_complex(kernel), "FIR kernel FFT overflow");
                    }
                }
                Ok(())
            })?;
        }
        Ok(equalizer)
    }

    /// Causal latency and tail for validated controls, without preparing FFT state.
    pub fn timing_frames(config: &EqualizerConfig, taps: usize) -> (usize, usize) {
        Self::timing(!config.enabled, taps)
    }

    pub fn latency_frames(&self) -> usize {
        Self::timing(self.bypass, self.taps).0
    }

    /// Zeros required after the final input to exhaust the complete causal tail.
    pub fn tail_frames(&self) -> usize {
        Self::timing(self.bypass, self.taps).1
    }

    fn timing(bypass: bool, taps: usize) -> (usize, usize) {
        if bypass {
            (0, 0)
        } else {
            ((taps - 1) / 2 + PARTITION, taps - 1 + PARTITION)
        }
    }

    /// Plot the realized zero-phase magnitude of the kernel `new` prepares for
    /// `channel`, excluding the constant group delay. Unlike the parametric
    /// response this includes truncation and windowing error. Call outside
    /// audio callbacks; work is bounded by `taps * frequencies_hz.len()`.
    #[allow(clippy::too_many_arguments)]
    pub fn sample_response_db(
        config: &EqualizerConfig,
        sample_rate: u32,
        channels: usize,
        channel: usize,
        taps: usize,
        frequencies_hz: &[f64],
        decibels: &mut [f64],
    ) -> Result<()> {
        validate_taps(taps)?;
        config.validate_for_stream(sample_rate, channels)?;
        ensure!(
            frequencies_hz.len() == decibels.len(),
            "FIR response buffers differ in length"
        );
        ensure!(channel < channels, "FIR response channel is out of range");
        let nyquist = f64::from(sample_rate) * 0.5;
        ensure!(
            frequencies_hz
                .iter()
                .all(|frequency| frequency.is_finite() && (0.0..=nyquist).contains(frequency)),
            "FIR response frequency must be between DC and Nyquist"
        );
        if !config.enabled {
            // Disabled FIR processing is a bit-exact bypass, not a unity kernel.
            decibels.fill(0.0);
            return Ok(());
        }
        KernelDesigner::with_cached(sample_rate, taps, |designer| {
            let impulse = designer.design(config, sample_rate, channels, channel)?;
            let center = (taps - 1) / 2;
            for (&frequency, decibel) in frequencies_hz.iter().zip(decibels.iter_mut()) {
                // Symmetric kernel: A(w) = h[c] + 2 sum h[c-k] cos(kw). The
                // Chebyshev recurrence avoids one trigonometric call per tap.
                let omega = 2.0 * PI * frequency / f64::from(sample_rate);
                let twice_cos = 2.0 * omega.cos();
                let (mut previous, mut current) = (1.0, omega.cos());
                let mut amplitude = f64::from(impulse[center]);
                for offset in 1..=center {
                    amplitude += 2.0 * f64::from(impulse[center - offset]) * current;
                    (previous, current) = (current, twice_cos * current - previous);
                }
                *decibel = 20.0 * amplitude.abs().log10();
            }
            Ok(())
        })
    }

    pub fn reset(&mut self) {
        self.poisoned = false;
        self.position = 0;
        self.history_position = 0;
        self.histories.fill(Complex::default());
        self.output.fill(0.0);
        self.overlap.fill(0.0);
    }

    /// Whole frames only. Invalid active input is rejected before mutation.
    /// Disabled EQ preserves every input bit, including non-finite payloads.
    /// Numerical failure may advance a finite prefix and requires reset; no
    /// invalid FFT, convolution, or overlap-add sample is published.
    pub fn process_interleaved(&mut self, samples: &mut [f32]) -> Result<()> {
        ensure!(
            samples.len().is_multiple_of(self.channels),
            "incomplete FIR frame"
        );
        ensure!(!self.poisoned, "FIR numerical failure requires reset");
        if self.bypass {
            return Ok(());
        }
        ensure!(
            samples.iter().all(|value| value.is_finite()),
            "FIR input is not finite"
        );
        for frame in samples.chunks_exact_mut(self.channels) {
            for (channel, value) in frame.iter_mut().enumerate() {
                // The next write slot holds the partition that just aged out.
                let start = (channel * self.partitions + self.history_position) * FFT_SIZE;
                self.histories[start + self.position] = Complex::new(*value, 0.0);
                *value = self.output[channel * PARTITION + self.position];
            }
            self.position += 1;
            if self.position == PARTITION {
                if let Err(error) = self.convolve_partition() {
                    self.poisoned = true;
                    return Err(error);
                }
                self.position = 0;
            }
        }
        Ok(())
    }

    fn convolve_partition(&mut self) -> Result<()> {
        for channel in 0..self.channels {
            let start = (channel * self.partitions + self.history_position) * FFT_SIZE;
            let slot = &mut self.histories[start..start + FFT_SIZE];
            slot[PARTITION..].fill(Complex::default());
            self.forward
                .as_ref()
                .expect("active FIR has FFT plans")
                .process_with_scratch(slot, &mut self.scratch);
            ensure!(finite_complex(slot), "FIR input FFT overflow");
            self.sum.fill(Complex::default());
            for partition in 0..self.partitions {
                let history =
                    (self.history_position + self.partitions - partition) % self.partitions;
                let input = (channel * self.partitions + history) * FFT_SIZE;
                let kernel =
                    (self.channel_kernels[channel] * self.partitions + partition) * FFT_SIZE;
                for ((sum, signal), filter) in self
                    .sum
                    .iter_mut()
                    .zip(&self.histories[input..input + FFT_SIZE])
                    .zip(&self.kernels[kernel..kernel + FFT_SIZE])
                {
                    *sum += *signal * *filter;
                }
            }
            ensure!(finite_complex(&self.sum), "FIR convolution overflow");
            self.inverse
                .as_ref()
                .expect("active FIR has FFT plans")
                .process_with_scratch(&mut self.sum, &mut self.scratch);
            ensure!(finite_complex(&self.sum), "FIR inverse FFT overflow");
            for index in 0..PARTITION {
                let output = channel * PARTITION + index;
                self.output[output] = self.sum[index].re / FFT_SIZE as f32 + self.overlap[output];
                self.overlap[output] = self.sum[index + PARTITION].re / FFT_SIZE as f32;
                ensure!(
                    self.output[output].is_finite() && self.overlap[output].is_finite(),
                    "FIR overlap-add overflow"
                );
            }
        }
        self.history_position = (self.history_position + 1) % self.partitions;
        Ok(())
    }
}

fn finite_complex(values: &[Complex<f32>]) -> bool {
    values
        .iter()
        .all(|value| value.re.is_finite() && value.im.is_finite())
}

fn same_selection(config: &EqualizerConfig, left: usize, right: usize) -> bool {
    let selected = |channel| {
        config
            .effective_bands()
            .map(|(_, band)| band)
            .filter(move |band| match &band.channels {
                ChannelTarget::All => true,
                ChannelTarget::Selected(channels) => channels.contains(&channel),
            })
            .map(|band| {
                let (gain, q, slope) = match band.kind {
                    FilterKind::Peak => (band.gain_db, band.q, 0.0),
                    FilterKind::LowShelf | FilterKind::HighShelf => {
                        (band.gain_db, 0.0, band.shelf_slope)
                    }
                    _ => (0.0, band.q, 0.0),
                };
                (
                    band.kind,
                    band.frequency_hz.to_bits(),
                    gain.to_bits(),
                    q.to_bits(),
                    slope.to_bits(),
                    band.stages,
                )
            })
    };
    selected(left).eq(selected(right))
}

// A checked-out designer is exclusively owned by one construction. Only one
// idle workspace survives, independent of how many workers have constructed EQ.
// Validated taps bound its arrays and the single retained FFT plan; convolution
// histories and the finished kernels remain owned by each FirEqualizer.
static IDLE_KERNEL_DESIGNER: Mutex<Option<KernelDesigner>> = Mutex::new(None);

/// Reusable preparation storage, never used by the audio processing path.
struct KernelDesigner {
    sample_rate: u32,
    frequencies: Vec<f64>,
    decibels: Vec<f64>,
    spectrum: Vec<Complex<f64>>,
    inverse: Arc<dyn Fft<f64>>,
    scratch: Vec<Complex<f64>>,
    window: Vec<f64>,
    impulse: Vec<f32>,
}

impl KernelDesigner {
    fn with_cached<T>(sample_rate: u32, taps: usize, design: impl FnOnce(&mut Self) -> T) -> T {
        // Poisoning disables this optional optimization, not FIR construction.
        // Both planning and design happen after the short checkout lock ends.
        let cached = IDLE_KERNEL_DESIGNER
            .lock()
            .ok()
            .and_then(|mut idle| idle.take());
        let mut designer = if let Some(mut designer) = cached {
            designer.prepare(sample_rate, taps);
            designer
        } else {
            Self::new(sample_rate, taps)
        };
        // A fallible design returns its workspace too. Unwinding instead drops
        // the exclusive workspace without ever poisoning the cache's mutex.
        let result = design(&mut designer);
        if let Ok(mut idle) = IDLE_KERNEL_DESIGNER.lock()
            && idle.is_none()
        {
            *idle = Some(designer);
        }
        // If another constructor filled the slot, drop this designer only after
        // releasing the lock, including its potentially large arrays and plan.
        result
    }

    fn new(sample_rate: u32, taps: usize) -> Self {
        let size = (taps * 8).next_power_of_two();
        let frequencies: Vec<_> = (0..=size / 2)
            .map(|bin| bin as f64 * f64::from(sample_rate) / size as f64)
            .collect();
        let inverse = FftPlanner::new().plan_fft_inverse(size);
        let scratch = vec![Complex::default(); inverse.get_inplace_scratch_len()];
        let window = (0..=(taps - 1) / 2)
            .map(|index| {
                let phase = 2.0 * PI * index as f64 / (taps - 1) as f64;
                0.42 - 0.5 * phase.cos() + 0.08 * (2.0 * phase).cos()
            })
            .collect();
        Self {
            sample_rate,
            decibels: vec![0.0; frequencies.len()],
            frequencies,
            spectrum: vec![Complex::default(); size],
            inverse,
            scratch,
            window,
            impulse: vec![0.0; taps],
        }
    }

    fn prepare(&mut self, sample_rate: u32, taps: usize) {
        let size = (taps * 8).next_power_of_two();
        if self.spectrum.len() != size {
            // Replace rather than shrink in place: idle retention follows the
            // latest design size, not the largest one ever prepared.
            *self = Self::new(sample_rate, taps);
            return;
        }
        if self.sample_rate != sample_rate {
            for (bin, frequency) in self.frequencies.iter_mut().enumerate() {
                *frequency = bin as f64 * f64::from(sample_rate) / size as f64;
            }
            self.sample_rate = sample_rate;
        }
        if self.impulse.len() != taps {
            self.impulse.resize(taps, 0.0);
            self.window.resize((taps - 1) / 2 + 1, 0.0);
            for (index, window) in self.window.iter_mut().enumerate() {
                let phase = 2.0 * PI * index as f64 / (taps - 1) as f64;
                *window = 0.42 - 0.5 * phase.cos() + 0.08 * (2.0 * phase).cos();
            }
        }
    }

    fn design(
        &mut self,
        config: &EqualizerConfig,
        sample_rate: u32,
        channels: usize,
        channel: usize,
    ) -> Result<&[f32]> {
        config.sample_response_db(
            sample_rate,
            channels,
            channel,
            &self.frequencies,
            &mut self.decibels,
        )?;
        let size = self.spectrum.len();
        // The previous inverse FFT leaves imaginary components as well as real
        // values; each channel starts from the same real, even target spectrum.
        self.spectrum.fill(Complex::default());
        for (bin, &db) in self.decibels.iter().enumerate() {
            let magnitude = 10.0_f64.powf(db / 20.0);
            ensure!(magnitude.is_finite(), "FIR target response is not finite");
            self.spectrum[bin].re = magnitude;
            if bin != 0 && bin != size / 2 {
                self.spectrum[size - bin].re = magnitude;
            }
        }
        self.inverse
            .process_with_scratch(&mut self.spectrum, &mut self.scratch);
        let taps = self.impulse.len();
        let center = (taps - 1) / 2;
        for (index, &window) in self.window.iter().enumerate() {
            let lag = (index + size - center) % size;
            let value = (self.spectrum[lag].re * window / size as f64) as f32;
            ensure!(value.is_finite(), "FIR impulse is not finite");
            self.impulse[index] = value;
            self.impulse[taps - 1 - index] = value;
        }
        Ok(&self.impulse)
    }
}

#[cfg(test)]
mod tests;
