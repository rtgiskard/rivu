//! Parametric equalization for interleaved PCM, with no callback-time allocation.
//!
//! Coefficients follow Robert Bristow-Johnson's Audio EQ Cookbook:
//! <https://www.w3.org/TR/audio-eq-cookbook/>. Bandpass uses its constant-0-dB
//! peak variant. Shelves use the cookbook's monotonic shelf-slope parameter S.
//! Cascades are repeated identical second-order sections, **not** an implied
//! Butterworth alignment: pass-filter asymptotes are 12 dB/octave per stage;
//! bandpass has 6 dB/octave per stage on each side. Q applies to each section.
//! Every prepared section passes the strict second-order Schur stability test;
//! the reflection-coefficient criterion is described by Julius O. Smith III:
//! <https://ccrma.stanford.edu/~jos/filters/Computing_Reflection_Coefficients_Check.html>.
//!
//! Recursive coefficients never change while a bank is processing. A 10 ms
//! linear crossfade mixes complete, independently stable old/new banks. See
//! Wishnick, DAFx-14, sections 2 and 5, for why stable instantaneous poles alone
//! do not establish stability of coefficient-interpolated recursive filters:
//! <https://www.dafx14.uni-erlangen.de/papers/dafx14_aaron_wishnick_time_varying_filters_for_.pdf>.
//! Three bank slots bound memory and work: two process during a fade, and one
//! holds the latest pending update. Intermediate pending updates are coalesced.
//! Preparation/reconfiguration and destruction belong outside the device callback.
//! There is no limiter, clipping, automatic gain compensation, or source write.
use std::f64::consts::PI;

use super::config::*;
pub const TRANSITION_MS: u32 = 10;

impl EqualizerConfig {
    /// Plot this config without constructing PCM histories or a runtime. Output
    /// is settled dB including bypass, solo, channel targeting, and both gains.
    /// Only bounded coefficient storage is prepared; call outside render/audio
    /// hot paths and cache until config or stream format changes. True zeros
    /// produce negative infinity. Errors leave the output buffer unchanged.
    pub fn sample_response_db(
        &self,
        sample_rate: u32,
        channels: usize,
        channel: usize,
        frequencies_hz: &[f64],
        decibels: &mut [f64],
    ) -> Result<(), EqualizerError> {
        if frequencies_hz.len() != decibels.len() {
            return Err(EqualizerError::ResponseLengthMismatch);
        }
        let bank = Bank::prepare_response(self, sample_rate, channels)?;
        if channel >= channels {
            return Err(EqualizerError::InvalidChannel { channel, channels });
        }
        for &frequency in frequencies_hz {
            if !frequency.is_finite() || !(0.0..=f64::from(sample_rate) * 0.5).contains(&frequency)
            {
                return Err(EqualizerError::InvalidResponseFrequency);
            }
        }
        for (&frequency, decibel) in frequencies_hz.iter().zip(decibels) {
            *decibel = 20.0
                * bank
                    .magnitude(2.0 * PI * frequency / f64::from(sample_rate), channel)
                    .log10();
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
struct Coefficients {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

impl Coefficients {
    fn prepare(band: &EqBand, sample_rate: u32, index: usize) -> Result<Self, EqualizerError> {
        let omega = 2.0 * PI * band.frequency_hz / f64::from(sample_rate);
        let (sin, cos) = omega.sin_cos();
        let a = 10.0_f64.powf(band.gain_db / 40.0);
        let alpha = if matches!(band.kind, FilterKind::LowShelf | FilterKind::HighShelf) {
            sin * 0.5 * ((a + a.recip()) * (band.shelf_slope.recip() - 1.0) + 2.0).sqrt()
        } else {
            sin / (2.0 * band.q)
        };
        let shelf = 2.0 * a.sqrt() * alpha;
        let (b0, b1, b2, a0, a1, a2) = match band.kind {
            FilterKind::Peak => (
                1.0 + alpha * a,
                -2.0 * cos,
                1.0 - alpha * a,
                1.0 + alpha / a,
                -2.0 * cos,
                1.0 - alpha / a,
            ),
            FilterKind::LowPass => (
                (1.0 - cos) * 0.5,
                1.0 - cos,
                (1.0 - cos) * 0.5,
                1.0 + alpha,
                -2.0 * cos,
                1.0 - alpha,
            ),
            FilterKind::HighPass => (
                (1.0 + cos) * 0.5,
                -(1.0 + cos),
                (1.0 + cos) * 0.5,
                1.0 + alpha,
                -2.0 * cos,
                1.0 - alpha,
            ),
            FilterKind::BandPass => (alpha, 0.0, -alpha, 1.0 + alpha, -2.0 * cos, 1.0 - alpha),
            FilterKind::Notch => (1.0, -2.0 * cos, 1.0, 1.0 + alpha, -2.0 * cos, 1.0 - alpha),
            FilterKind::LowShelf => (
                a * ((a + 1.0) - (a - 1.0) * cos + shelf),
                2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
                a * ((a + 1.0) - (a - 1.0) * cos - shelf),
                (a + 1.0) + (a - 1.0) * cos + shelf,
                -2.0 * ((a - 1.0) + (a + 1.0) * cos),
                (a + 1.0) + (a - 1.0) * cos - shelf,
            ),
            FilterKind::HighShelf => (
                a * ((a + 1.0) + (a - 1.0) * cos + shelf),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
                a * ((a + 1.0) + (a - 1.0) * cos - shelf),
                (a + 1.0) - (a - 1.0) * cos + shelf,
                2.0 * ((a - 1.0) - (a + 1.0) * cos),
                (a + 1.0) - (a - 1.0) * cos - shelf,
            ),
        };
        let result = Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        };
        // Strict second-order Schur/Jury conditions for 1 + a1 z^-1 + a2 z^-2.
        // Reject numerical degeneracy instead of hiding it with state clamping.
        if ![result.b0, result.b1, result.b2, result.a1, result.a2]
            .iter()
            .all(|v| v.is_finite())
            || result.a2.abs() >= 1.0
            || 1.0 + result.a1 + result.a2 <= 0.0
            || 1.0 - result.a1 + result.a2 <= 0.0
        {
            return Err(EqualizerError::UnstableCoefficients { band: index });
        }
        Ok(result)
    }

    fn magnitude(self, omega: f64) -> f64 {
        let (s1, c1) = omega.sin_cos();
        let (s2, c2) = (2.0 * omega).sin_cos();
        let nr = self.b0 + self.b1 * c1 + self.b2 * c2;
        let ni = -self.b1 * s1 - self.b2 * s2;
        let dr = 1.0 + self.a1 * c1 + self.a2 * c2;
        let di = -self.a1 * s1 - self.a2 * s2;
        nr.hypot(ni) / dr.hypot(di)
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
struct State {
    z1: f64,
    z2: f64,
}

#[cfg(test)]
impl State {
    fn process(&mut self, input: f64, c: Coefficients) -> f64 {
        let output = c.b0 * input + self.z1;
        self.z1 = c.b1 * input - c.a1 * output + self.z2;
        self.z2 = c.b2 * input - c.a2 * output;
        output
    }
}

struct Section {
    coefficients: Coefficients,
    channel_mask: u64,
}

struct Bank {
    enabled: bool,
    preamp: f64,
    output_gain: f64,
    sections: Vec<Section>,
    // Per section: contiguous channel z1 plane, then channel z2 plane.
    // A single allocation retains the original two-f64-per-channel footprint,
    // while independent channel lanes can vectorize without state shuffles.
    states: Vec<f64>,
}

impl Bank {
    fn empty() -> Self {
        Self {
            enabled: false,
            preamp: 1.0,
            output_gain: 1.0,
            sections: Vec::new(),
            states: Vec::new(),
        }
    }

    fn prepare(
        config: &EqualizerConfig,
        sample_rate: u32,
        channels: usize,
    ) -> Result<Self, EqualizerError> {
        let mut bank = Self::prepare_response(config, sample_rate, channels)?;
        bank.states.resize(bank.sections.len() * channels * 2, 0.0);
        Ok(bank)
    }

    fn prepare_response(
        config: &EqualizerConfig,
        sample_rate: u32,
        channels: usize,
    ) -> Result<Self, EqualizerError> {
        config.validate_for_stream(sample_rate, channels)?;
        let mut bank = Self::empty();
        bank.enabled = config.enabled;
        bank.preamp = 10.0_f64.powf(config.preamp_db / 20.0);
        bank.output_gain = 10.0_f64.powf(config.output_gain_db / 20.0);
        for (index, band) in config.effective_bands() {
            let coefficients = Coefficients::prepare(band, sample_rate, index)?;
            let mask = match &band.channels {
                ChannelTarget::All => u64::MAX,
                ChannelTarget::Selected(selected) => {
                    selected.iter().fold(0, |mask, &ch| mask | (1_u64 << ch))
                }
            };
            for _ in 0..band.stages {
                bank.sections.push(Section {
                    coefficients,
                    channel_mask: mask,
                });
            }
        }
        Ok(bank)
    }

    #[inline]
    fn process_sample(&mut self, input: f64, channel: usize, channels: usize) -> f64 {
        if !self.enabled {
            return input;
        }
        let mut output = input * self.preamp;
        for (section, states) in self
            .sections
            .iter()
            .zip(self.states.chunks_exact_mut(channels * 2))
        {
            if section.channel_mask & (1_u64 << channel) != 0 {
                let input = output;
                let c = section.coefficients;
                output = c.b0 * input + states[channel];
                states[channel] = c.b1 * input - c.a1 * output + states[channels + channel];
                states[channels + channel] = c.b2 * input - c.a2 * output;
            }
        }
        output * self.output_gain
    }

    #[inline]
    fn process_frame(&mut self, frame: &mut [f64]) {
        if !self.enabled {
            return;
        }
        let channels = frame.len();
        for sample in &mut *frame {
            *sample *= self.preamp;
        }
        let all_channels = u64::MAX >> (MAX_CHANNELS - channels);
        for (section, states) in self
            .sections
            .iter()
            .zip(self.states.chunks_exact_mut(channels * 2))
        {
            let (z1, z2) = states.split_at_mut(channels);
            let c = section.coefficients;
            if section.channel_mask & all_channels == all_channels {
                // Branchless independent f64 lanes; deliberately retain the
                // original multiply/add order, without fast-math or f32 state.
                for ((sample, z1), z2) in frame.iter_mut().zip(z1).zip(z2) {
                    let input = *sample;
                    let output = c.b0 * input + *z1;
                    *z1 = c.b1 * input - c.a1 * output + *z2;
                    *z2 = c.b2 * input - c.a2 * output;
                    *sample = output;
                }
            } else {
                let mut selected = section.channel_mask & all_channels;
                while selected != 0 {
                    let channel = selected.trailing_zeros() as usize;
                    selected &= selected - 1;
                    let input = frame[channel];
                    let output = c.b0 * input + z1[channel];
                    z1[channel] = c.b1 * input - c.a1 * output + z2[channel];
                    z2[channel] = c.b2 * input - c.a2 * output;
                    frame[channel] = output;
                }
            }
        }
        for sample in frame {
            *sample *= self.output_gain;
        }
    }

    fn magnitude(&self, omega: f64, channel: usize) -> f64 {
        if !self.enabled {
            return 1.0;
        }
        let mut magnitude = self.preamp * self.output_gain;
        for section in &self.sections {
            if section.channel_mask & (1_u64 << channel) != 0 {
                magnitude *= section.coefficients.magnitude(omega);
            }
        }
        magnitude
    }
}

/// Prepared, fixed-format equalizer. Maximum processing cost is two banks of
/// MAX_BANDS * MAX_STAGES sections per sample; maximum state storage is three
/// such banks times MAX_CHANNELS for active filtering. New disabled instances
/// allocate no PCM histories; bypass accepts any nonzero channel count/rate.
/// The format never changes; construct a new instance for a format change.
pub struct Equalizer {
    config: EqualizerConfig,
    sample_rate: u32,
    channels: usize,
    banks: [Bank; 3],
    active: usize,
    retiring: Option<usize>,
    pending: Option<usize>,
    fade_position: usize,
    fade_frames: usize,
    failed_sample: Option<usize>,
}

impl Equalizer {
    pub fn new(
        config: &EqualizerConfig,
        sample_rate: u32,
        channels: usize,
    ) -> Result<Self, EqualizerError> {
        let bank = Bank::prepare(config, sample_rate, channels)?;
        Ok(Self {
            config: config.clone(),
            sample_rate,
            channels,
            banks: [bank, Bank::empty(), Bank::empty()],
            active: 0,
            retiring: None,
            pending: None,
            fade_position: 0,
            fade_frames: (sample_rate as usize * TRANSITION_MS as usize / 1_000).max(2),
            failed_sample: None,
        })
    }

    pub fn config(&self) -> &EqualizerConfig {
        &self.config
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Prepare a complete bank outside the callback. Errors leave the current
    /// configuration and all histories unchanged. During a transition, retain
    /// only the latest pending bank; never interrupt a fade or interpolate poles.
    /// Without further updates, the target is reached within at most two fades.
    pub fn reconfigure(&mut self, config: &EqualizerConfig) -> Result<(), EqualizerError> {
        if *config == self.config {
            return Ok(());
        }
        let bank = Bank::prepare(config, self.sample_rate, self.channels)?;
        let slot = (0..3)
            .find(|&slot| slot != self.active && Some(slot) != self.retiring)
            .expect("three bank slots");
        self.banks[slot] = bank;
        self.config = config.clone();
        if self.is_bypassed() && !config.enabled {
            self.active = slot;
            return Ok(());
        }
        if self.retiring.is_some() {
            self.pending = Some(slot);
        } else {
            self.retiring = Some(self.active);
            self.active = slot;
            self.fade_position = 0;
        }
        Ok(())
    }

    /// Clear all histories, cancel transitions, and immediately select the most
    /// recently requested config. Use at seek/discontinuity before feeding new
    /// audio; audio from before reset can never leak into the new timeline.
    pub fn reset(&mut self) {
        self.failed_sample = None;
        if let Some(pending) = self.pending.take() {
            self.active = pending;
        }
        self.retiring = None;
        self.fade_position = 0;
        for bank in &mut self.banks {
            bank.states.fill(0.0);
        }
    }

    pub fn is_transitioning(&self) -> bool {
        self.retiring.is_some()
    }

    /// True only when bypass can safely borrow original PCM without processing
    /// or advancing a transition. A disable request fades before this is true.
    pub fn is_bypassed(&self) -> bool {
        self.retiring.is_none() && !self.banks[self.active].enabled
    }

    /// Process whole interleaved frames in place, without allocating, freeing,
    /// locking, or changing coefficients. Settled disabled bypass preserves
    /// every sample bit (including signed zero and non-finite payloads).
    /// Invalid lengths and non-finite active inputs fail before mutation.
    /// Output overflow is reported, never limited or replaced with silence;
    /// the processed prefix may have advanced. Reset is required after overflow.
    pub fn process(&mut self, samples: &mut [f32]) -> Result<(), EqualizerError> {
        if !samples.len().is_multiple_of(self.channels) {
            return Err(EqualizerError::IncompleteFrame {
                samples: samples.len(),
                channels: self.channels,
            });
        }
        if let Some(sample) = self.failed_sample {
            return Err(EqualizerError::NonFiniteOutput { sample });
        }
        if self.retiring.is_none() && !self.banks[self.active].enabled {
            return Ok(());
        }
        if let Some(sample) = samples.iter().position(|sample| !sample.is_finite()) {
            return Err(EqualizerError::NonFiniteInput { sample });
        }
        // Stereo/mono have too few independent lanes to repay frame staging.
        // Retain channel-major scheduling for those common configurations.
        if self.channels <= 2 {
            return self.process_scalar_channels(samples);
        }
        // Only active filtering reaches here; it validates at most 64 channels.
        // Scratch is fixed-size stack storage, reused across every frame/bank.
        let mut target_frame = [0.0; MAX_CHANNELS];
        let mut previous_frame = [0.0; MAX_CHANNELS];
        for (frame_index, frame) in samples.chunks_exact_mut(self.channels).enumerate() {
            let target_frame = &mut target_frame[..self.channels];
            for (target, &sample) in target_frame.iter_mut().zip(&*frame) {
                *target = f64::from(sample);
            }
            if let Some(old) = self.retiring {
                previous_frame[..self.channels].copy_from_slice(target_frame);
                self.banks[old].process_frame(&mut previous_frame[..self.channels]);
            }
            self.banks[self.active].process_frame(target_frame);
            let weight = if self.retiring.is_some() {
                self.fade_position as f64 / (self.fade_frames - 1) as f64
            } else {
                0.0
            };
            for (channel, sample) in frame.iter_mut().enumerate() {
                let target = target_frame[channel];
                let output = if self.retiring.is_some() {
                    let previous = previous_frame[channel];
                    if previous == target {
                        target
                    } else {
                        previous * (1.0 - weight) + target * weight
                    }
                } else {
                    target
                };
                let output = output as f32;
                if !output.is_finite() {
                    self.failed_sample = Some(frame_index * self.channels + channel);
                    return Err(EqualizerError::NonFiniteOutput {
                        sample: frame_index * self.channels + channel,
                    });
                }
                *sample = output;
            }
            self.advance_frame();
        }
        Ok(())
    }

    fn process_scalar_channels(&mut self, samples: &mut [f32]) -> Result<(), EqualizerError> {
        for (frame_index, frame) in samples.chunks_exact_mut(self.channels).enumerate() {
            let weight = if self.retiring.is_some() {
                self.fade_position as f64 / (self.fade_frames - 1) as f64
            } else {
                0.0
            };
            for (channel, sample) in frame.iter_mut().enumerate() {
                let input = f64::from(*sample);
                let target = self.banks[self.active].process_sample(input, channel, self.channels);
                let output = if let Some(old) = self.retiring {
                    let previous = self.banks[old].process_sample(input, channel, self.channels);
                    if previous == target {
                        target
                    } else {
                        previous * (1.0 - weight) + target * weight
                    }
                } else {
                    target
                };
                let output = output as f32;
                if !output.is_finite() {
                    self.failed_sample = Some(frame_index * self.channels + channel);
                    return Err(EqualizerError::NonFiniteOutput {
                        sample: frame_index * self.channels + channel,
                    });
                }
                *sample = output;
            }
            self.advance_frame();
        }
        Ok(())
    }

    #[inline]
    fn advance_frame(&mut self) {
        if self.retiring.is_some() {
            self.fade_position += 1;
            if self.fade_position == self.fade_frames {
                self.retiring = None;
                self.fade_position = 0;
                if let Some(next) = self.pending.take() {
                    self.retiring = Some(self.active);
                    self.active = next;
                }
            }
        }
    }

    /// Magnitude of the latest requested **settled** configuration, including
    /// solo, targeting, preamp, and output gain; not an instantaneous fade plot.
    /// DC and Nyquist are valid response queries. True zeros return zero.
    pub fn response_magnitude(
        &self,
        frequency_hz: f64,
        channel: usize,
    ) -> Result<f64, EqualizerError> {
        self.validate_response_query(frequency_hz, channel)?;
        let bank = self.pending.unwrap_or(self.active);
        Ok(self.banks[bank].magnitude(
            2.0 * PI * frequency_hz / f64::from(self.sample_rate),
            channel,
        ))
    }

    /// True response zeros are represented as negative infinity, not hidden by
    /// a display floor. A GUI may apply its own explicit plotting floor.
    pub fn response_db(&self, frequency_hz: f64, channel: usize) -> Result<f64, EqualizerError> {
        Ok(20.0 * self.response_magnitude(frequency_hz, channel)?.log10())
    }

    /// Sample a GUI-owned frequency grid into a caller-owned linear-magnitude
    /// buffer. Input validation is atomic and neither buffer is allocated here.
    pub fn sample_response(
        &self,
        frequencies_hz: &[f64],
        channel: usize,
        magnitudes: &mut [f64],
    ) -> Result<(), EqualizerError> {
        if frequencies_hz.len() != magnitudes.len() {
            return Err(EqualizerError::ResponseLengthMismatch);
        }
        self.validate_response_query(0.0, channel)?;
        for &frequency in frequencies_hz {
            self.validate_response_query(frequency, channel)?;
        }
        let bank = &self.banks[self.pending.unwrap_or(self.active)];
        for (&frequency, magnitude) in frequencies_hz.iter().zip(magnitudes) {
            *magnitude =
                bank.magnitude(2.0 * PI * frequency / f64::from(self.sample_rate), channel);
        }
        Ok(())
    }

    fn validate_response_query(
        &self,
        frequency_hz: f64,
        channel: usize,
    ) -> Result<(), EqualizerError> {
        if channel >= self.channels {
            return Err(EqualizerError::InvalidChannel {
                channel,
                channels: self.channels,
            });
        }
        if !frequency_hz.is_finite()
            || !(0.0..=f64::from(self.sample_rate) * 0.5).contains(&frequency_hz)
        {
            return Err(EqualizerError::InvalidResponseFrequency);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
