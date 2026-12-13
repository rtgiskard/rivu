use super::*;

impl SpectrumAnalyzer {
    pub(super) fn snapshot_frequency(&mut self) -> bool {
        let demand = self.visualizer.demand;
        if !demand.spatial_spectrum && !demand.spectrogram {
            return false;
        }
        // Release our handle before looking for a free slot. If readers hold
        // them all, keep spatial, band energy and the base spectrum current.
        self.visualizer.spectrogram = SpectrumSnapshot::default();
        let mut spectrum = self.spectrogram_snapshots.as_mut().and_then(|slots| {
            let index = slots
                .iter_mut()
                .position(|slot| Arc::get_mut(slot).is_some())?;
            Some(&mut slots[index])
        });
        let mut spatial = if demand.spatial_spectrum {
            self.visualizer.spatial = SpatialSnapshot::default();
            let slots = self
                .spatial_snapshots
                .as_mut()
                .expect("spatial demand prepares slots");
            let index = slots
                .iter_mut()
                .position(|slot| Arc::get_mut(slot).is_some());
            Some(if let Some(index) = index {
                &mut slots[index]
            } else {
                // Hand the retained storage over to its readers and publish fresh bins.
                slots.rotate_left(1);
                let slot = slots.last_mut().unwrap();
                *slot = Arc::new(Vec::with_capacity(self.frequency.len() / 2));
                slot
            })
        } else {
            None
        };
        let n = self.frequency.len();
        let normalization_squared = self.normalization * self.normalization;
        let spatial_bin = |bin: usize, endpoint_gain: f32| {
            let packed = self.frequency[bin];
            let partner = self.frequency[n - bin].conj();
            let left = (packed + partner) * 0.5;
            let right = (packed - partner) * Complex32::new(0.0, -0.5);
            let left_power = left.norm_sqr();
            let right_power = right.norm_sqr();
            let total = left_power + right_power;
            let power = total * 0.5 * endpoint_gain;
            let spatial = SpatialBin {
                frequency_hz: bin as f32 * self.sample_rate as f32 / n as f32,
                pan: if total > 0.0 {
                    ((right_power - left_power) / total).clamp(-1.0, 1.0)
                } else {
                    0.0
                },
                power: calibrated_spatial_power(power, normalization_squared),
            };
            (spatial, total)
        };
        let endpoint = |bin| if bin == n / 2 { 0.25 } else { 1.0 };
        let mut spectrum_level = |bin: usize, pair_power: f32, endpoint_gain: f32| {
            if demand.band_energy {
                self.bin_powers[bin - 1] = pair_power;
            }
            let power = pair_power * 0.25 * endpoint_gain;
            (power.sqrt() * self.normalization).max(1e-7).log10() * 20.0
        };
        let packed_power =
            |bin: usize| self.frequency[bin].norm_sqr() + self.frequency[n - bin].norm_sqr();
        match (spatial.as_deref_mut(), spectrum.as_deref_mut()) {
            (Some(spatial), Some(spectrum)) => {
                let bins = Arc::get_mut(spatial).unwrap();
                bins.clear();
                for (bin, level) in (1..=n / 2).zip(Arc::get_mut(spectrum).unwrap()) {
                    let gain = endpoint(bin);
                    let (spatial, total) = spatial_bin(bin, gain);
                    bins.push(spatial);
                    // Packed conjugate-pair power is twice the sum of the two
                    // channel powers, including the repeated Nyquist partner.
                    let pair_power = total * 2.0;
                    let pair_power = if pair_power.is_finite() {
                        pair_power
                    } else {
                        packed_power(bin)
                    };
                    *level = spectrum_level(bin, pair_power, gain);
                }
            }
            (Some(spatial), None) => {
                let bins = Arc::get_mut(spatial).unwrap();
                bins.clear();
                bins.extend((1..=n / 2).map(|bin| spatial_bin(bin, endpoint(bin)).0));
            }
            (None, Some(spectrum)) => {
                for (bin, level) in (1..=n / 2).zip(Arc::get_mut(spectrum).unwrap()) {
                    *level = spectrum_level(bin, packed_power(bin), endpoint(bin));
                }
            }
            (None, None) => {}
        }
        if let Some(slot) = spatial {
            self.visualizer.spatial = SpatialSnapshot::from_shared(Arc::clone(slot));
        }
        if let Some(slot) = spectrum {
            self.visualizer.spectrogram = SpectrumSnapshot::from_shared(Arc::clone(slot));
            return true;
        }
        false
    }

    pub(super) fn snapshot_pcm(&mut self) {
        // Release the worker's handle before seeking a uniquely owned slot.
        self.visualizer.pcm = PcmSnapshot::default();
        let Some(slots) = &mut self.pcm_snapshots else {
            return;
        };
        for slot in slots {
            if let Some(samples) = Arc::get_mut(slot) {
                let n = self.rolling.len();
                let start = (self.head + n - samples.len()) % n;
                let first_len = samples.len().min(n - start);
                let second_len = samples.len() - first_len;
                let (first, second) = samples.split_at_mut(first_len);
                first.copy_from_slice(&self.rolling[start..start + first_len]);
                second.copy_from_slice(&self.rolling[..second_len]);
                self.visualizer.pcm = PcmSnapshot::from_shared(Arc::clone(slot));
                return;
            }
        }
        // All slots held by slow consumers: omit PCM for this publication,
        // never allocate, wait, or pair old PCM with new metrics.
    }

    pub(super) fn publish(
        &mut self,
        frame: &mut AnalysisFrame,
        rms: [f32; 2],
        sample_time: Duration,
    ) {
        if self.visualizer.demand.pcm {
            self.snapshot_pcm();
        }
        // clone_from reuses storage for steady-state publications.
        frame.spectrum_requested = self.spectrum;
        if self.spectrum {
            if self.metadata_dirty {
                frame.frequencies_hz.clone_from(&self.frequencies);
                self.metadata_dirty = false;
            }
            frame.spectrum_db.clone_from(&self.levels);
        } else {
            frame.frequencies_hz = Vec::new();
            frame.spectrum_db = Vec::new();
            self.metadata_dirty = true;
        }
        frame.visualizer.clone_from(&self.visualizer);
        frame.sample_rate = self.sample_rate;
        frame.generation = self.generation;
        frame.settings = Some(self.settings);
        frame.rms_left = rms[0];
        frame.rms_right = rms[1];
        frame.sample_time = sample_time;
        frame.sequence = frame.sequence.wrapping_add(1);
    }
}

pub(super) fn calibrated_spatial_power(power: f32, normalization_squared: f32) -> f32 {
    let normalized = power * normalization_squared;
    if normalized == f32::INFINITY {
        // A finite PCM sample can still overflow FFT power. Do not turn a
        // previously missing bin into a saturated bright cell.
        normalized
    } else if normalized.is_nan() {
        // Preserve the old amplitude floor for undefined FFT power.
        1e-14
    } else {
        normalized.clamp(1e-14, 1.0)
    }
}
