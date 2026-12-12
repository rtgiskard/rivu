use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::Arc;

use anyhow::bail;
use rustfft::{Fft, FftPlanner, num_complex::Complex32};

use super::*;

const MIN_POWER: f32 = 1.0e-30;

fn window(size: usize) -> Vec<f32> {
    (0..size)
        .map(|i| (0.5 - 0.5 * (2.0 * PI * i as f32 / size as f32).cos()).sqrt())
        .collect()
}

fn window_energy(window: &[f32]) -> f32 {
    window.iter().map(|x| x * x).sum()
}

fn emission_weights(window: &[f32], hop: usize) -> Vec<f32> {
    // Two leading hops are discarded. The first emitted hop has three windows,
    // then every hop has four. Sum oldest first, as in chronological overlap-add.
    let mut weights = Vec::with_capacity(2 * hop);
    for overlaps in [3, 4] {
        for phase in 0..hop {
            let mut weight = 0.0;
            for age in (0..overlaps).rev() {
                let w = window[age * hop + phase];
                weight += w * w;
            }
            weights.push(weight);
        }
    }
    weights
}

fn validate_block(input: &[f32], channels: usize) -> Result<usize> {
    ensure!(
        input.len().is_multiple_of(channels),
        "partial interleaved audio frame"
    );
    let frames = input.len() / channels;
    ensure!(
        frames <= MAX_BLOCK_FRAMES,
        "audio block exceeds {MAX_BLOCK_FRAMES} frames"
    );
    ensure!(
        input.iter().all(|x| x.is_finite()),
        "audio block contains non-finite samples"
    );
    Ok(frames)
}

/// Incremental selected-segment capture. max_frames is a required explicit upper
/// bound; crossing it errors before consuming the block. No full-clip retention.
pub struct ProfileCollector {
    sample_rate: u32,
    channels: usize,
    size: usize,
    max_frames: u64,
    captured_frames: u64,
    input: Vec<f32>,
    filled: usize,
    window: Vec<f32>,
    full_energy: Option<f32>,
    fft: Arc<dyn Fft<f32>>,
    spectrum: Vec<Complex32>,
    scratch: Vec<Complex32>,
    power: Vec<f64>,
    observations: usize,
    poisoned: bool,
}

impl ProfileCollector {
    pub fn new(
        sample_rate: u32,
        channels: usize,
        fft_size: usize,
        max_frames: u64,
    ) -> Result<Self> {
        validate_format(sample_rate, channels)?;
        validate_fft_size(fft_size)?;
        ensure!(
            max_frames > 0,
            "profile capture needs an explicit nonzero frame bound"
        );
        let fft = FftPlanner::new().plan_fft_forward(fft_size);
        let scratch = vec![Complex32::default(); fft.get_inplace_scratch_len()];
        let window = window(fft_size);
        Ok(Self {
            sample_rate,
            channels,
            size: fft_size,
            max_frames,
            captured_frames: 0,
            input: vec![0.0; fft_size * channels],
            filled: 0,
            full_energy: None,
            window,
            fft,
            spectrum: vec![Complex32::default(); fft_size],
            scratch,
            power: vec![0.0; fft_size / 2 + 1],
            observations: 0,
            poisoned: false,
        })
    }

    pub fn push_block(&mut self, input: &[f32], cancel: &mut impl FnMut() -> bool) -> Result<()> {
        ensure!(!self.poisoned, "noise profile failure requires reset");
        let frames = validate_block(input, self.channels)?;
        ensure!(
            frames as u64 <= self.max_frames - self.captured_frames,
            "selected noise segment exceeds its explicit frame bound"
        );
        if cancel() {
            self.poisoned = true;
            bail!("noise profile capture cancelled");
        }
        let mut remaining = input;
        while !remaining.is_empty() {
            let start = self.filled * self.channels;
            let count = remaining.len().min(self.input.len() - start);
            let (chunk, rest) = remaining.split_at(count);
            self.input[start..start + count].copy_from_slice(chunk);
            remaining = rest;
            let copied_frames = count / self.channels;
            self.filled += copied_frames;
            self.captured_frames += copied_frames as u64;
            if self.filled == self.size {
                if cancel() {
                    self.poisoned = true;
                    bail!("noise profile capture cancelled");
                }
                self.observe(self.size)?;
                let hop = self.size / 2;
                self.input.copy_within(hop * self.channels.., 0);
                self.filled -= hop;
            }
        }
        Ok(())
    }

    fn observe(&mut self, valid: usize) -> Result<()> {
        // Center partial selections in the window; normalize using only actual
        // selected samples, never the zero-padding support.
        let offset = (self.size - valid) / 2;
        let energy = if valid == self.size {
            *self
                .full_energy
                .get_or_insert_with(|| window_energy(&self.window))
        } else {
            window_energy(&self.window[offset..offset + valid])
        };
        if energy <= MIN_POWER {
            return Ok(());
        }
        self.poisoned = true;
        let scale = (self.size as f32 / 2.0) / energy / self.channels as f32;
        for ch in 0..self.channels {
            for i in 0..self.size {
                self.spectrum[i] = Complex32::new(
                    if (offset..offset + valid).contains(&i) {
                        self.input[(i - offset) * self.channels + ch] * self.window[i]
                    } else {
                        0.0
                    },
                    0.0,
                );
            }
            self.fft
                .process_with_scratch(&mut self.spectrum, &mut self.scratch);
            ensure!(
                self.spectrum
                    .iter()
                    .all(|bin| bin.re.is_finite() && bin.im.is_finite()),
                "noise profile FFT overflow"
            );
            for (sum, bin) in self.power.iter_mut().zip(&self.spectrum) {
                let power = bin.norm_sqr() * scale;
                ensure!(power.is_finite(), "noise profile power overflow");
                *sum += f64::from(power);
                ensure!(sum.is_finite(), "noise profile accumulation overflow");
            }
        }
        self.observations += 1;
        self.poisoned = false;
        Ok(())
    }

    pub fn finish(mut self) -> Result<NoiseProfile> {
        ensure!(!self.poisoned, "failed noise profile cannot be published");
        ensure!(
            self.captured_frames > 0,
            "select a nonempty noise-only segment first"
        );
        if self.observations == 0 || self.filled > self.size / 2 {
            self.observe(self.filled)?;
        }
        ensure!(
            self.observations > 0,
            "noise segment has no measurable window support"
        );
        let profile = NoiseProfile {
            sample_rate: self.sample_rate,
            channels: self.channels,
            fft_size: self.size,
            captured_frames: self.captured_frames,
            power: self
                .power
                .iter()
                .map(|x| (*x / self.observations as f64) as f32)
                .collect(),
        };
        profile.validate(self.sample_rate, self.channels, self.size)?;
        Ok(profile)
    }

    pub fn reset(&mut self) {
        self.input.fill(0.0);
        self.power.fill(0.0);
        self.filled = 0;
        self.captured_frames = 0;
        self.observations = 0;
        self.poisoned = false;
    }
}

struct HumNotch {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    state: Vec<[f64; 2]>,
}

impl HumNotch {
    fn new(rate: u32, channels: usize, hz: f32, q: f32) -> Self {
        let omega = 2.0 * std::f64::consts::PI * f64::from(hz) / f64::from(rate);
        let alpha = omega.sin() / (2.0 * f64::from(q));
        let a0 = 1.0 + alpha;
        Self {
            b0: 1.0 / a0,
            b1: -2.0 * omega.cos() / a0,
            b2: 1.0 / a0,
            a1: -2.0 * omega.cos() / a0,
            a2: (1.0 - alpha) / a0,
            state: vec![[0.0; 2]; channels],
        }
    }

    fn process(&mut self, ch: usize, input: f32) -> f32 {
        let x = f64::from(input);
        let state = &mut self.state[ch];
        let y = self.b0 * x + state[0];
        state[0] = self.b1 * x - self.a1 * y + state[1];
        state[1] = self.b2 * x - self.a2 * y;
        y as f32
    }
}

/// Bounded centered context. Repaired runs replace their pending samples, so a
/// later center sees repaired left history rather than repeatedly detecting them.
struct ImpulseRepair {
    config: ImpulseConfig,
    channels: usize,
    radius: usize,
    floor: f32,
    data: Vec<f32>,
    head: usize,
    filled: usize,
    processed: u64,
    frame: Vec<f32>,
}

impl ImpulseRepair {
    fn new(config: ImpulseConfig, channels: usize) -> Self {
        let radius = config.radius();
        let floor = 10.0_f32.powf(config.floor_dbfs / 20.0);
        Self {
            config,
            channels,
            radius,
            floor,
            data: vec![0.0; (2 * radius + 1) * channels],
            head: 0,
            filled: radius,
            processed: 0,
            frame: vec![0.0; channels],
        }
    }

    fn push(&mut self, frame: &[f32], final_frames: Option<u64>) -> Result<bool> {
        let c = self.channels;
        let len = 2 * self.radius + 1;
        let tail = window_index(self.head, self.filled, len) * c;
        self.data[tail..tail + c].copy_from_slice(frame);
        self.filled += 1;
        if self.filled < len {
            return Ok(false);
        }
        let interior = self.processed >= self.radius as u64
            && final_frames.is_none_or(|total| self.processed + (self.radius as u64) < total);
        if interior {
            self.repair()?;
        }
        let center = window_index(self.head, self.radius, len) * c;
        self.frame.copy_from_slice(&self.data[center..center + c]);
        self.head = window_index(self.head, 1, len);
        self.filled -= 1;
        self.processed += 1;
        Ok(true)
    }

    fn repair(&mut self) -> Result<()> {
        let r = self.radius;
        let c = self.channels;
        let floor = self.floor;
        let head = self.head;
        let sample = |frame, ch| window_index(head, frame, 2 * r + 1) * c + ch;
        for ch in 0..c {
            let left = self.data[sample(r - 1, ch)];
            let center = self.data[sample(r, ch)];
            let mut differences = [0.0_f32; 32];
            let mut count = 0;
            for i in 1..r {
                differences[count] =
                    (self.data[sample(i, ch)] - self.data[sample(i - 1, ch)]).abs();
                count += 1;
            }
            for i in r + self.config.max_width + 1..2 * r + 1 {
                differences[count] =
                    (self.data[sample(i, ch)] - self.data[sample(i - 1, ch)]).abs();
                count += 1;
            }
            ensure!(
                differences[..count].iter().all(|value| value.is_finite()),
                "denoise repair difference overflow"
            );
            differences[..count].sort_unstable_by(f32::total_cmp);
            let scale = differences[count / 2].max(floor);
            let jump = (center - left).abs();
            ensure!(
                jump.is_finite() && (self.config.threshold * scale).is_finite(),
                "denoise repair threshold overflow"
            );
            if jump <= self.config.threshold * scale {
                continue;
            }
            for width in 1..=self.config.max_width {
                let right = self.data[sample(r + width, ch)];
                let allowed_drift =
                    self.config.threshold * scale + (1.0 - self.config.transient_protection) * jump;
                ensure!(
                    allowed_drift.is_finite() && (right - left).is_finite(),
                    "denoise repair drift overflow"
                );
                if (right - left).abs() > allowed_drift {
                    continue;
                }
                // A sustained step or broad onset does not return to its local
                // baseline within max_width and therefore cannot enter here.
                let following = self.data[sample(r + width + 1, ch)];
                ensure!(
                    (following - right).is_finite(),
                    "denoise repair context overflow"
                );
                if (following - right).abs() > self.config.threshold * scale {
                    continue;
                }
                for i in 0..width {
                    let t = (i + 1) as f32 / (width + 1) as f32;
                    let index = sample(r + i, ch);
                    self.data[index] = left + t * (right - left);
                    ensure!(
                        self.data[index].is_finite(),
                        "denoise repair interpolation overflow"
                    );
                }
                break;
            }
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.data.fill(0.0);
        self.frame.fill(0.0);
        self.head = 0;
        self.filled = self.radius;
        self.processed = 0;
    }
}

fn window_index(head: usize, offset: usize, len: usize) -> usize {
    let index = head + offset;
    if index < len { index } else { index - len }
}

/// Streaming finite-file denoiser. `process_block` appends zero or more frames;
/// output is delayed until sufficient analysis/repair lookahead is available.
/// Call `finish` once at EOF, then reset before another source or seek.
pub struct Denoiser {
    config: DenoiseConfig,
    sample_rate: u32,
    channels: usize,
    size: usize,
    hop: usize,
    bypass: bool,
    received: u64,
    emitted: u64,
    finished: bool,
    poisoned: bool,
    dry: VecDeque<f32>,
    hum: Vec<HumNotch>,
    impulse: Option<ImpulseRepair>,
    frame: Vec<f32>,
    input: Vec<f32>,
    filled: usize,
    frame_start: i64,
    window: Vec<f32>,
    forward: Option<Arc<dyn Fft<f32>>>,
    inverse: Option<Arc<dyn Fft<f32>>>,
    spectra: Vec<Complex32>,
    scratch: Vec<Complex32>,
    overlap: Vec<f32>,
    weights: Vec<f32>,
    power: Vec<f32>,
    smoothed_power: Vec<f32>,
    noise: Vec<f32>,
    local_energy: Vec<f32>,
    minimum: Vec<f32>,
    temporary_minimum: Vec<f32>,
    presence: Vec<f32>,
    previous_power: Vec<f32>,
    previous_clean: Vec<f32>,
    gain: Vec<f32>,
    target_gain: Vec<f32>,
    analyzed: usize,
    minimum_period: usize,
    attack: f32,
    release: f32,
    floor: f32,
    adaptive_smoothing: f32,
    adaptive_base: f32,
}

impl Denoiser {
    // Heap payload only: BlockDenoiser charges the containing object once.
    pub(super) fn estimated_heap_bytes(config: &DenoiseConfig, channels: usize) -> usize {
        if config.is_bypassed() {
            return 0;
        }
        let mut bytes = channels * size_of::<f32>(); // working frame
        if config.hum.enabled {
            bytes +=
                config.hum.harmonics * (size_of::<HumNotch>() + channels * size_of::<[f64; 2]>());
        }
        if config.impulse.enabled {
            // ImpulseRepair itself is inline in Denoiser, not another allocation.
            bytes += (2 * config.impulse.radius() + 2) * channels * size_of::<f32>();
        }
        let delay = config.lookahead_frames();
        if config.wet < 1.0 && delay > 0 {
            bytes += (delay + 1) * channels * size_of::<f32>();
        }
        if config.mode != DenoiseMode::Off {
            let size = config.fft_size;
            let bins = size / 2 + 1;
            // Input, overlap, window, two hops of emission weights, six PSD/gain
            // arrays, plus five MCRA arrays only in Adaptive mode.
            bytes += (2 * size * channels + size + size / 2 + 6 * bins) * size_of::<f32>();
            bytes += size * channels * size_of::<Complex32>();
            if config.mode == DenoiseMode::Adaptive {
                bytes += 5 * bins * size_of::<f32>();
            }
            // RustFFT 6 power-of-two plans: reserve 2N complex scratch entries
            // and 64N bytes for both retained plan trees (twiddles, butterflies,
            // Arc headers and alignment). This backend-specific allowance is
            // independent of channel buffers; never multiply the whole estimate.
            bytes += 2 * size * size_of::<Complex32>() + 64 * size;
        }
        bytes
    }

    pub fn new(
        sample_rate: u32,
        channels: usize,
        config: DenoiseConfig,
        profile: Option<NoiseProfile>,
    ) -> Result<Self> {
        config.validate_for_processor(sample_rate, channels, profile.as_ref())?;
        let size = config.fft_size;
        let hop = size / 4;
        let bypass = config.is_bypassed();
        let spectral = !bypass && config.mode != DenoiseMode::Off;
        let spectral_size = if spectral { size } else { 0 };
        let bins = if spectral { size / 2 + 1 } else { 0 };
        let adaptive_bins = if spectral && config.mode == DenoiseMode::Adaptive {
            bins
        } else {
            0
        };
        let (forward, inverse, scratch_len) = if spectral {
            let mut planner = FftPlanner::new();
            let forward = planner.plan_fft_forward(size);
            let inverse = planner.plan_fft_inverse(size);
            let scratch_len = forward
                .get_inplace_scratch_len()
                .max(inverse.get_inplace_scratch_len());
            (Some(forward), Some(inverse), scratch_len)
        } else {
            (None, None, 0)
        };
        let noise = if !spectral {
            Vec::new()
        } else if config.mode == DenoiseMode::Profile {
            // Caller spare capacity is not part of the validated profile shape
            // or the configuration-only state estimate. Exact-capacity input
            // keeps its allocation; oversized input sheds only unused storage.
            profile
                .expect("profile validated above")
                .power
                .into_boxed_slice()
                .into_vec()
        } else {
            let stationary_power =
                10.0_f32.powf(config.stationary_noise_dbfs / 10.0) * size as f32 / 2.0;
            vec![stationary_power; bins]
        };
        let mut hum = Vec::with_capacity(if !bypass && config.hum.enabled {
            config.hum.harmonics
        } else {
            0
        });
        if !bypass && config.hum.enabled {
            for harmonic in 1..=config.hum.harmonics {
                hum.push(HumNotch::new(
                    sample_rate,
                    channels,
                    config.hum.fundamental_hz * harmonic as f32,
                    config.hum.q,
                ));
            }
        }
        let impulse = (!bypass && config.impulse.enabled)
            .then(|| ImpulseRepair::new(config.impulse.clone(), channels));
        let coefficient = |ms: f32| {
            if !spectral || ms == 0.0 {
                0.0
            } else {
                (-(hop as f32) / (sample_rate as f32 * ms * 0.001)).exp()
            }
        };
        let attack = coefficient(config.attack_ms);
        let release = coefficient(config.release_ms);
        let (floor, adaptive_smoothing, adaptive_base) = if spectral {
            (
                10.0_f32.powf(config.spectral_gain_floor_db / 20.0),
                (-(hop as f32) / (0.08 * sample_rate as f32)).exp(),
                (-(hop as f32) / (0.25 * sample_rate as f32)).exp(),
            )
        } else {
            (0.0, 0.0, 0.0)
        };
        // Retain dry samples only when a partial blend actually has lookahead.
        let delay = config.lookahead_frames();
        let dry_capacity = if !bypass && config.wet < 1.0 && delay > 0 {
            (delay + 1) * channels
        } else {
            0
        };
        let window = window(spectral_size);
        let weights = if spectral {
            emission_weights(&window, hop)
        } else {
            Vec::new()
        };
        Ok(Self {
            config,
            sample_rate,
            channels,
            size,
            hop,
            bypass,
            received: 0,
            emitted: 0,
            finished: false,
            poisoned: false,
            dry: VecDeque::with_capacity(dry_capacity),
            hum,
            impulse,
            frame: vec![0.0; if bypass { 0 } else { channels }],
            input: vec![0.0; spectral_size * channels],
            filled: spectral_size / 2,
            frame_start: -(size as i64 / 2),
            window,
            forward,
            inverse,
            spectra: vec![Complex32::default(); spectral_size * channels],
            scratch: vec![Complex32::default(); scratch_len],
            overlap: vec![0.0; spectral_size * channels],
            weights,
            power: vec![0.0; bins],
            smoothed_power: vec![0.0; bins],
            noise,
            local_energy: vec![0.0; adaptive_bins],
            minimum: vec![0.0; adaptive_bins],
            temporary_minimum: vec![0.0; adaptive_bins],
            presence: vec![0.0; adaptive_bins],
            previous_power: vec![0.0; bins],
            previous_clean: vec![0.0; adaptive_bins],
            gain: vec![1.0; bins],
            target_gain: vec![1.0; bins],
            analyzed: 0,
            minimum_period: ((sample_rate as usize) / hop).max(1),
            attack,
            release,
            floor,
            adaptive_smoothing,
            adaptive_base,
        })
    }

    pub fn config(&self) -> &DenoiseConfig {
        &self.config
    }
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    pub fn channels(&self) -> usize {
        self.channels
    }
    pub fn input_frames(&self) -> u64 {
        self.received
    }
    pub fn output_frames(&self) -> u64 {
        self.emitted
    }
    /// Maximum withheld source frames before EOF (not a playback delay).
    pub fn lookahead_frames(&self) -> usize {
        self.config.lookahead_frames()
    }

    fn check_cancel(&mut self, cancel: &mut impl FnMut() -> bool) -> Result<()> {
        if cancel() {
            self.poisoned = true;
            bail!("denoise job cancelled; discard partial output");
        }
        Ok(())
    }

    pub fn process_block(
        &mut self,
        input: &[f32],
        output: &mut Vec<f32>,
        cancel: &mut impl FnMut() -> bool,
    ) -> Result<()> {
        ensure!(
            !self.finished && !self.poisoned,
            "denoise job must be reset before reuse"
        );
        let frames = validate_block(input, self.channels)?;
        ensure!(
            self.received <= (i64::MAX as u64) - frames as u64 - self.size as u64,
            "audio frame counter overflow"
        );
        self.check_cancel(cancel)?;
        if self.bypass {
            output.extend_from_slice(input);
            self.received += frames as u64;
            self.emitted += frames as u64;
            return Ok(());
        }
        // Any failure after consuming source invalidates the timeline until reset.
        self.poisoned = true;
        for (index, frame) in input.chunks_exact(self.channels).enumerate() {
            if index % self.hop == 0 {
                self.check_cancel(cancel)?;
            }
            if self.dry.capacity() > 0 {
                self.dry.extend(frame.iter().copied());
            }
            self.received += 1;
            if let Some(repair) = &mut self.impulse {
                if !repair.push(frame, None)? {
                    continue;
                }
                self.frame.copy_from_slice(&repair.frame);
            } else {
                self.frame.copy_from_slice(frame);
            }
            self.push_prepared(output, cancel, self.impulse.is_none().then_some(frame))?;
        }
        self.poisoned = false;
        Ok(())
    }

    fn emit(
        &mut self,
        wet_frame: usize,
        weight: f32,
        output: &mut Vec<f32>,
        immediate_dry: Option<&[f32]>,
    ) -> Result<()> {
        let wet = self.config.wet;
        let mut frame = [0.0; MAX_CHANNELS];
        for (ch, sample) in frame[..self.channels].iter_mut().enumerate() {
            let processed = if self.config.mode == DenoiseMode::Off {
                self.frame[ch]
            } else {
                self.overlap[wet_frame * self.channels + ch] / weight
            };
            ensure!(processed.is_finite(), "denoise output overflow");
            *sample = if wet == 1.0 {
                processed
            } else {
                let dry = if let Some(dry) = immediate_dry {
                    dry[ch]
                } else {
                    self.dry
                        .pop_front()
                        .expect("source precedes aligned output")
                };
                // A convex blend must not overflow merely because its f32
                // difference would. This does not limit either signal.
                (f64::from(dry) * (1.0 - f64::from(wet)) + f64::from(processed) * f64::from(wet))
                    as f32
            };
            ensure!(sample.is_finite(), "denoise wet blend overflow");
        }
        output.extend_from_slice(&frame[..self.channels]);
        self.emitted += 1;
        Ok(())
    }

    fn push_prepared(
        &mut self,
        output: &mut Vec<f32>,
        cancel: &mut impl FnMut() -> bool,
        immediate_dry: Option<&[f32]>,
    ) -> Result<()> {
        for ch in 0..self.channels {
            for notch in &mut self.hum {
                self.frame[ch] = notch.process(ch, self.frame[ch]);
                ensure!(self.frame[ch].is_finite(), "denoise hum filter overflow");
            }
        }
        ensure!(
            self.frame.iter().all(|sample| sample.is_finite()),
            "denoise repair overflow"
        );
        if self.config.mode == DenoiseMode::Off {
            self.emit(0, 1.0, output, immediate_dry)?;
            return Ok(());
        }
        self.input[self.filled * self.channels..(self.filled + 1) * self.channels]
            .copy_from_slice(&self.frame);
        self.filled += 1;
        if self.filled == self.size {
            self.analyze(output, cancel)?;
        }
        Ok(())
    }

    fn analyze(&mut self, output: &mut Vec<f32>, cancel: &mut impl FnMut() -> bool) -> Result<()> {
        self.check_cancel(cancel)?;
        self.power.fill(0.0);
        for ch in 0..self.channels {
            let spectrum = &mut self.spectra[ch * self.size..(ch + 1) * self.size];
            for (i, bin) in spectrum.iter_mut().enumerate() {
                *bin = Complex32::new(self.input[i * self.channels + ch] * self.window[i], 0.0);
            }
            self.forward
                .as_ref()
                .expect("spectral denoise has FFT plans")
                .process_with_scratch(spectrum, &mut self.scratch);
            ensure!(
                spectrum
                    .iter()
                    .all(|bin| bin.re.is_finite() && bin.im.is_finite()),
                "denoise FFT overflow"
            );
            for (power, bin) in self.power.iter_mut().zip(spectrum.iter()) {
                *power += bin.norm_sqr() / self.channels as f32;
                ensure!(power.is_finite(), "denoise spectral power overflow");
            }
        }
        self.estimate_gains()?;
        for ch in 0..self.channels {
            let spectrum = &mut self.spectra[ch * self.size..(ch + 1) * self.size];
            for (bin, value) in spectrum.iter_mut().enumerate() {
                *value *= self.gain[bin.min(self.size - bin)];
                ensure!(
                    value.re.is_finite() && value.im.is_finite(),
                    "denoise spectral gain overflow"
                );
            }
            self.inverse
                .as_ref()
                .expect("spectral denoise has FFT plans")
                .process_with_scratch(spectrum, &mut self.scratch);
            ensure!(
                spectrum
                    .iter()
                    .all(|bin| bin.re.is_finite() && bin.im.is_finite()),
                "denoise inverse FFT overflow"
            );
            for (i, bin) in spectrum.iter().enumerate() {
                self.overlap[i * self.channels + ch] += bin.re * self.window[i] / self.size as f32;
                ensure!(
                    self.overlap[i * self.channels + ch].is_finite(),
                    "denoise overlap-add overflow"
                );
            }
        }
        let weight_offset = if self.frame_start > 0 { self.hop } else { 0 };
        for i in 0..self.hop {
            let position = self.frame_start + i as i64;
            if position >= 0 && (position as u64) < self.received && self.emitted < self.received {
                self.emit(i, self.weights[weight_offset + i], output, None)?;
            }
        }
        let samples = self.hop * self.channels;
        self.input.copy_within(samples.., 0);
        self.filled -= self.hop;
        self.overlap.copy_within(samples.., 0);
        self.overlap[(self.size - self.hop) * self.channels..].fill(0.0);
        self.frame_start += self.hop as i64;
        self.analyzed += 1;
        Ok(())
    }

    fn estimate_gains(&mut self) -> Result<()> {
        let bins = self.power.len();
        // Frequency-smoothed power is used for adaptation and flux only. Gain
        // estimation keeps narrow strong harmonics from being diluted first.
        for k in 0..bins {
            let lo = k.saturating_sub(1);
            let hi = (k + 1).min(bins - 1);
            self.smoothed_power[k] = self.power[lo..=hi].iter().sum::<f32>() / (hi - lo + 1) as f32;
            ensure!(
                self.smoothed_power[k].is_finite(),
                "denoise power smoothing overflow"
            );
        }
        let first = self.analyzed == 0;
        if self.config.mode == DenoiseMode::Adaptive {
            let smoothing = self.adaptive_smoothing;
            let base = self.adaptive_base;
            let rotate_minimum = self.analyzed.is_multiple_of(self.minimum_period);
            for k in 0..bins {
                let p = self.smoothed_power[k].max(MIN_POWER);
                let mut background = 0.0;
                let mut neighbors = 0;
                let start = k.saturating_sub(8);
                let end = (k + 8).min(bins - 1);
                for (offset, &power) in self.smoothed_power[start..=end].iter().enumerate() {
                    let j = start + offset;
                    if k.abs_diff(j) > 2 {
                        background += power;
                        neighbors += 1;
                    }
                }
                let background = background / neighbors.max(1) as f32;
                ensure!(background.is_finite(), "denoise background power overflow");
                if first {
                    self.local_energy[k] = p;
                    self.minimum[k] = p;
                    self.temporary_minimum[k] = p;
                    // A first frame may already contain speech. Its harmonic
                    // peaks are not a valid captured noise profile; initialize
                    // them from flanking power instead of learning the signal.
                    self.noise[k] = self.power[k].min(background).max(MIN_POWER);
                } else {
                    self.local_energy[k] = smoothing * self.local_energy[k] + (1.0 - smoothing) * p;
                    ensure!(
                        self.local_energy[k].is_finite(),
                        "denoise local energy overflow"
                    );
                    self.minimum[k] = self.minimum[k].min(self.local_energy[k]);
                    self.temporary_minimum[k] = self.temporary_minimum[k].min(self.local_energy[k]);
                    if rotate_minimum {
                        self.minimum[k] = self.temporary_minimum[k];
                        self.temporary_minimum[k] = self.local_energy[k];
                    }
                    // MCRA's rolling minimum alone eventually calls any long
                    // held musical note "noise". Distinguish a spectral ridge
                    // from a broadband noise-level change using flanking bins,
                    // excluding the main lobe and its immediate neighbors.
                    let tonal_signal = f64::from(p) > 6.0 * f64::from(background.max(MIN_POWER))
                        && f64::from(p) > 4.0 * f64::from(self.noise[k].max(MIN_POWER));
                    let signal_present = tonal_signal
                        || f64::from(p) > 2.5 * f64::from(self.minimum[k].max(MIN_POWER))
                        || f64::from(self.local_energy[k])
                            > 2.5 * f64::from(self.minimum[k].max(MIN_POWER));
                    let present = if signal_present { 1.0 } else { 0.0 };
                    self.presence[k] = 0.8 * self.presence[k] + 0.2 * present;
                    // A probabilistic ramp would absorb a fraction of a strong
                    // onset before presence converges, polluting the frozen
                    // noise estimate. Confirmed signal never enters that
                    // estimate; broadband changes can adapt after the rolling
                    // minimum advances to the new persistent noise level.
                    if !signal_present {
                        let alpha = base + (1.0 - base) * self.presence[k];
                        self.noise[k] = alpha * self.noise[k] + (1.0 - alpha) * self.power[k];
                        ensure!(self.noise[k].is_finite(), "denoise noise estimate overflow");
                    }
                    // Presence estimation is uncertain around quiet phonemes.
                    // Do not let accumulated speech energy push the estimate
                    // above the measured noise-floor envelope. This intentionally
                    // favors content preservation over maximally deep gating.
                    self.noise[k] = self.noise[k].min(self.minimum[k]);
                }
            }
        }
        let floor = self.floor;
        for k in 0..bins {
            let mut target = if self.config.strength == 0.0 {
                // Unity spectral gain needs no signal/noise ratios.
                1.0
            } else {
                // Finite f32 powers can have ratios beyond f32's range. Keep
                // control arithmetic wide until it becomes a bounded gain.
                let power = f64::from(self.power[k].max(MIN_POWER));
                let noise = (f64::from(self.noise[k]) * f64::from(self.config.strength))
                    .max(f64::from(MIN_POWER));
                (match self.config.mode {
                    DenoiseMode::Off => 1.0,
                    DenoiseMode::Stationary => (1.0 - noise / power).max(0.0).sqrt(),
                    DenoiseMode::Profile => (1.0 - noise / power).max(0.0),
                    DenoiseMode::Adaptive => {
                        let posterior_signal = (power / noise - 1.0).max(0.0);
                        let decision_directed = 0.96 * f64::from(self.previous_clean[k]) / noise
                            + 0.04 * posterior_signal;
                        // Decision-directed SNR alone lags moving formants and
                        // pitch changes: the previous bin may contain no signal.
                        // Strong current evidence gets an instantaneous estimate;
                        // the 3x-noise uncertainty margin keeps ordinary stochastic
                        // excursions on the conservative decision-directed path.
                        let prior = decision_directed.max((posterior_signal - 3.0).max(0.0));
                        prior / (1.0 + prior)
                    }
                }) as f32
            };
            let prior_power = self.previous_power[k];
            let flux = if prior_power > MIN_POWER {
                // Negative flux is irrelevant; discard it before dividing by
                // a potentially silent bin so the ratio stays in 0..=1.
                (self.smoothed_power[k] - prior_power).max(0.0)
                    / self.smoothed_power[k].max(MIN_POWER)
            } else {
                0.0
            };
            target += (1.0 - target) * self.config.transient_protection * flux;
            self.target_gain[k] = target.max(floor);
            self.previous_power[k] = self.smoothed_power[k];
        }
        // One-sided triangular smoothing fills suppression holes without pulling
        // a strong signal bin toward adjacent noise-only gains. Radius zero is
        // the genuine unsmoothed path; no global blend/bypass is substituted.
        let radius = self.config.smoothing_bins;
        for k in 0..bins {
            let mut total = 0.0;
            let mut weights = 0.0;
            let start = k.saturating_sub(radius);
            let end = (k + radius).min(bins - 1);
            for (offset, &gain) in self.target_gain[start..=end].iter().enumerate() {
                let j = start + offset;
                let weight = (radius + 1 - k.abs_diff(j)) as f32;
                total += weight * gain;
                weights += weight;
            }
            let target = if self.config.mode == DenoiseMode::Adaptive {
                self.target_gain[k].max(total / weights)
            } else {
                total / weights
            };
            let alpha = if target < self.gain[k] {
                self.attack
            } else if self.config.mode == DenoiseMode::Adaptive {
                // A fixed slow recovery smears every new formant/pitch bin
                // even after the estimator identifies it as signal. The
                // transient control accelerates recovery in proportion to
                // new power absent from the preceding clean estimate.
                let new_signal = (self.power[k] - self.previous_clean[k]).max(0.0)
                    / self.power[k].max(MIN_POWER);
                self.release * (1.0 - self.config.transient_protection * new_signal)
            } else {
                self.release
            };
            self.gain[k] = alpha * self.gain[k] + (1.0 - alpha) * target;
            ensure!(self.gain[k].is_finite(), "denoise gain history overflow");
            if self.config.mode == DenoiseMode::Adaptive {
                self.previous_clean[k] = self.gain[k] * self.gain[k] * self.power[k];
                ensure!(
                    self.previous_clean[k].is_finite(),
                    "denoise gain history overflow"
                );
            }
        }
        Ok(())
    }

    /// Flush delayed repair and overlap-add output. Emits exactly the source
    /// frame count in total, with no padding frames or shifted timestamps.
    /// Repeated finish is an error; empty clips finish without emitting samples.
    pub fn finish(
        &mut self,
        output: &mut Vec<f32>,
        cancel: &mut impl FnMut() -> bool,
    ) -> Result<()> {
        ensure!(
            !self.finished && !self.poisoned,
            "denoise job must be reset before reuse"
        );
        self.check_cancel(cancel)?;
        self.poisoned = true;
        if !self.bypass {
            // Flush only real delayed repair frames; zero lookahead is context,
            // not source and is never included in the dry queue or counters.
            while self
                .impulse
                .as_ref()
                .is_some_and(|repair| repair.processed < self.received)
            {
                self.check_cancel(cancel)?;
                self.frame.fill(0.0);
                let repair = self
                    .impulse
                    .as_mut()
                    .expect("repair exists in loop condition");
                if repair.push(&self.frame, Some(self.received))? {
                    self.frame.copy_from_slice(&repair.frame);
                    self.push_prepared(output, cancel, None)?;
                }
            }
            while self.emitted < self.received {
                self.check_cancel(cancel)?;
                // This is STFT zero padding, not hum/impulse source input.
                self.input[self.filled * self.channels..(self.filled + 1) * self.channels]
                    .fill(0.0);
                self.filled += 1;
                if self.filled == self.size {
                    self.analyze(output, cancel)?;
                }
            }
        }
        self.finished = true;
        self.poisoned = false;
        Ok(())
    }

    /// Reset all histories after seek/source replacement; retains preparation and
    /// the explicit captured profile, never captures a replacement implicitly.
    pub fn reset(&mut self) {
        self.received = 0;
        self.emitted = 0;
        self.finished = false;
        self.poisoned = false;
        self.dry.clear();
        for notch in &mut self.hum {
            notch.state.fill([0.0; 2]);
        }
        if let Some(repair) = &mut self.impulse {
            repair.reset();
        }
        self.frame.fill(0.0);
        self.input.fill(0.0);
        self.filled = self.input.len() / self.channels / 2;
        self.frame_start = -(self.size as i64 / 2);
        self.overlap.fill(0.0);
        self.power.fill(0.0);
        self.smoothed_power.fill(0.0);
        if self.config.mode == DenoiseMode::Adaptive && !self.noise.is_empty() {
            let stationary_power =
                10.0_f32.powf(self.config.stationary_noise_dbfs / 10.0) * self.size as f32 / 2.0;
            self.noise.fill(stationary_power);
        }
        self.local_energy.fill(0.0);
        self.minimum.fill(0.0);
        self.temporary_minimum.fill(0.0);
        self.presence.fill(0.0);
        self.previous_power.fill(0.0);
        self.previous_clean.fill(0.0);
        self.gain.fill(1.0);
        self.target_gain.fill(1.0);
        self.analyzed = 0;
    }
}

#[cfg(test)]
mod tests;
