use super::*;

pub(super) fn musical_frequencies(sample_rate: u32) -> Vec<f32> {
    let nyquist = sample_rate as f32 * 0.5;
    let mut frequencies = Vec::with_capacity(12 * 16);
    if nyquist <= 0.0 {
        return frequencies;
    }
    const FIRST_NOTE: i32 = -69;
    for note in FIRST_NOTE.. {
        let center = 440.0 * 2.0_f32.powf(note as f32 / 12.0);
        if center >= nyquist {
            break;
        }
        frequencies.push(center);
    }
    frequencies.push(nyquist);
    frequencies
}

impl SpectrumAnalyzer {
    pub(super) fn prepare_fft(&mut self) {
        if self.fft.is_some() {
            return;
        }
        let n = self.rolling.len();
        let settings = self.settings;
        let sample_rate = self.sample_rate;
        let fft = FftPlanner::<f32>::new().plan_fft_forward(n);
        let window: Vec<f32> = (0..n)
            .map(|i| {
                let phase = std::f32::consts::TAU * i as f32 / n as f32;
                match settings.window {
                    AnalysisWindow::Hann => 0.5 - 0.5 * phase.cos(),
                    AnalysisWindow::BlackmanHarris => {
                        0.35875 - 0.48829 * phase.cos() + 0.14128 * (2.0 * phase).cos()
                            - 0.01168 * (3.0 * phase).cos()
                    }
                    AnalysisWindow::None => 1.0,
                }
            })
            .collect();
        // Coherent gain keeps bin-centered sine amplitudes calibrated across windows.
        let normalization = 2.0 / window.iter().sum::<f32>();
        // Parseval / window energy, not coherent gain or max-pooled display bands.
        let power_normalization = 1.0 / (n as f32 * window.iter().map(|w| w * w).sum::<f32>());
        let edge_bin = |hz: f32| {
            (hz * n as f32 / sample_rate.max(1) as f32)
                .ceil()
                .clamp(1.0, (n / 2 + 1) as f32) as usize
        };
        let edges = [20.0, 250.0, 2500.0, 20_000.0].map(edge_bin);
        let drive_bins = std::array::from_fn(|i| (edges[i], edges[i + 1]));
        let frequencies = musical_frequencies(sample_rate);
        let half_band = 2.0_f32.powf(0.5 / 12.0);
        let bin_scale = n as f32 / sample_rate.max(1) as f32;
        let bands = frequencies
            .iter()
            .map(|center| {
                let first = (center / half_band * bin_scale).ceil().max(1.0) as usize;
                let last = (center * half_band * bin_scale).floor() as usize;
                if first <= last {
                    (first.min(n / 2), (last + 1).min(n / 2 + 1))
                } else {
                    // Sub-bin musical bands use the nearest resolved FFT bin.
                    let nearest = (center * bin_scale).round().clamp(1.0, (n / 2) as f32) as usize;
                    (nearest, nearest + 1)
                }
            })
            .collect();
        self.scratch = vec![Complex32::default(); fft.get_inplace_scratch_len()];
        self.frequency = vec![Complex32::default(); n];
        self.fft = Some(fft);
        self.window = window;
        self.normalization = normalization;
        self.power_normalization = power_normalization;
        self.drive_bins = drive_bins;
        self.levels = vec![-140.0; frequencies.len()];
        self.frequencies = frequencies;
        self.bands = bands;
    }

    pub(super) fn transform(&mut self) -> [f32; 2] {
        let n = self.rolling.len();
        let mut energies = [0.0_f64; 2];
        let density_demand = self.visualizer.demand.stereo_density;
        let needs_fft = self.spectrum
            || self.visualizer.demand.spatial_spectrum
            || self.visualizer.demand.band_energy
            || self.visualizer.demand.spectrogram;
        if needs_fft {
            self.prepare_fft();
        }
        let mut cross = 0.0_f64;
        for (i, samples) in self.rolling[self.head..]
            .iter()
            .chain(&self.rolling[..self.head])
            .enumerate()
        {
            let left = f64::from(samples[0]);
            let right = f64::from(samples[1]);
            energies[0] += left * left;
            energies[1] += right * right;
            if density_demand {
                cross += left * right;
            }
            if needs_fft {
                // Pack both real channels; the merged power below preserves
                // opposite-phase stereo without reconstructing either spectrum.
                self.frequency[i] =
                    Complex32::new(samples[0] * self.window[i], samples[1] * self.window[i]);
            }
        }
        if density_demand {
            let [left, right] = energies;
            let total = left + right;
            self.visualizer.correlation = (left > 0.0 && right > 0.0)
                .then(|| (cross / (left * right).sqrt()).clamp(-1.0, 1.0) as f32);
            self.visualizer.balance =
                (total > 0.0).then(|| ((right - left) / total).clamp(-1.0, 1.0) as f32);
            self.visualizer.side_ratio = (total > 0.0)
                .then(|| ((total - 2.0 * cross) / (2.0 * total)).clamp(0.0, 1.0) as f32);
            // Relinquish our previous handle before looking for a reusable slot.
            self.visualizer.density = DensitySnapshot::default();
            if let Some(density) = &mut self.density {
                self.visualizer.density = density.snapshot();
            }
        }
        let rms = energies.map(|power| (power / n as f64).sqrt() as f32);
        if !needs_fft {
            return rms;
        }
        self.fft
            .as_ref()
            .expect("frequency demand prepares the FFT")
            .process_with_scratch(&mut self.frequency, &mut self.scratch);
        let has_spectrogram = self.snapshot_frequency();
        let cached_bins = if !has_spectrogram && self.spectrum && self.visualizer.demand.band_energy
        {
            // The three drive bands are contiguous. Do not scan unused bins
            // when band energy is the only additional power consumer.
            let bins = self.drive_bins[0].0..self.drive_bins[2].1;
            for bin in bins.clone() {
                self.bin_powers[bin - 1] =
                    self.frequency[bin].norm_sqr() + self.frequency[n - bin].norm_sqr();
            }
            bins
        } else {
            0..0
        };
        if self.visualizer.demand.band_energy {
            for (target, &(first, last)) in
                self.visualizer.band_rms.iter_mut().zip(&self.drive_bins)
            {
                let mut power = 0.0;
                for bin in first..last {
                    let endpoint = if bin == n / 2 { 0.5 } else { 1.0 };
                    let pair_power = if has_spectrogram || self.spectrum {
                        self.bin_powers[bin - 1]
                    } else {
                        self.frequency[bin].norm_sqr() + self.frequency[n - bin].norm_sqr()
                    };
                    power += pair_power * 0.5 * endpoint;
                }
                *target = (power * self.power_normalization).sqrt();
            }
        }
        if self.spectrum {
            if has_spectrogram {
                // Calibration is monotonic, so the loudest calibrated bin is the band level.
                let bins = &self.visualizer.spectrogram;
                for (level, &(first, last)) in self.levels.iter_mut().zip(&self.bands) {
                    *level = bins[first - 1..last - 1]
                        .iter()
                        .copied()
                        .fold(f32::NEG_INFINITY, f32::max);
                }
                return rms;
            }
            for (level, &(first, last)) in self.levels.iter_mut().zip(&self.bands) {
                let mut power = 0.0_f32;
                for bin in first..last {
                    let pair_power = if cached_bins.contains(&bin) {
                        self.bin_powers[bin - 1]
                    } else {
                        self.frequency[bin].norm_sqr() + self.frequency[n - bin].norm_sqr()
                    };
                    // Nyquist has no negative-frequency partner to double.
                    let endpoint_gain = if bin == n / 2 { 0.25 } else { 1.0 };
                    power = power.max(pair_power * 0.25 * endpoint_gain);
                }
                *level = (power.sqrt() * self.normalization).max(1e-7).log10() * 20.0;
            }
        }
        rms
    }
}
