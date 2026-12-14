//! Display-clocked input for the procedural Spectral Waves renderer.
mod gpu;
use super::fractal_renderer::Drive;
use gpui::{Bounds, GpuProgramState, GpuSource, Pixels, Window, px};
use std::{cell::RefCell, sync::Arc};

const BANDS: usize = 96;
const ROWS: usize = 48;
const INTERVAL: f64 = 1.0 / 30.0;
type Spectrum = [f32; BANDS];
const INPUT_BYTES: usize = (7 * 4 + BANDS * ROWS) * size_of::<f32>();

pub(super) struct Scene {
    target: Spectrum,
    velocity: Spectrum,
    motion: Motion,
    current: Spectrum,
    history: [Spectrum; ROWS - 1],
    head: usize,
    elapsed: f64,
    time: f64,
    energy: f32,
    surface: RefCell<Option<Surface>>,
}

impl Scene {
    pub(super) fn new() -> Self {
        Self {
            target: [0.; BANDS],
            velocity: [0.; BANDS],
            motion: Motion::default(),
            current: [0.; BANDS],
            history: [[0.; BANDS]; ROWS - 1],
            head: 0,
            elapsed: 0.,
            time: 0.,
            energy: 0.,
            surface: RefCell::default(),
        }
    }
    pub(super) fn accept(&mut self, levels: &[f32], range: f32, sensitivity: f32, balance: f32) {
        self.motion.balance = balance;
        for (i, target) in self.target.iter_mut().enumerate() {
            let start = i * levels.len() / BANDS;
            let end = ((i + 1) * levels.len() / BANDS).max(start + 1);
            let peak = levels[start..end].iter().copied().fold(-range, f32::max);
            let value = ((peak + range) / range).clamp(0., 1.);
            *target = (value * value * sensitivity).min(1.);
        }
    }
    pub(super) fn advance(&mut self, dt: f32, drive: Drive) {
        if dt <= 0. {
            return;
        }
        self.time += f64::from(dt);
        self.energy = drive.energy;
        // Sample the spring at each history boundary, even on a late frame.
        let mut remaining = f64::from(dt);
        while remaining > 0. {
            let step = remaining.min(1. / 240.).min(INTERVAL - self.elapsed);
            let h = step as f32;
            for i in 0..BANDS {
                // Heavier bass, faster treble. Damping suppresses repeated rebounds.
                let rate = 26. + 44. * i as f32 / BANDS as f32;
                let v = &mut self.velocity[i];
                let x = &mut self.current[i];
                *v += h * rate * (rate * (self.target[i] - *x) - 1.62 * *v);
                *x += h * *v;
            }
            remaining -= step;
            self.elapsed += step;
            if self.elapsed + 1e-9 >= INTERVAL {
                self.elapsed = 0.;
                self.head = (self.head + ROWS - 2) % (ROWS - 1);
                self.history[self.head] = self.current;
            }
        }
        self.motion.advance(dt, &self.current, drive);
    }
    pub(super) fn lit(&self) -> bool {
        self.energy > 0.005
    }
    fn inputs(&self, key: Key) -> Box<[u8]> {
        let mut data = [[0.; 4]; 7];
        data[0] = [self.time as f32, self.energy, self.motion.pulse, key.bloom];
        for (slot, c) in data[1..4].iter_mut().zip(key.colors) {
            *slot = [
                ((c >> 16) & 255) as f32 / 255.,
                ((c >> 8) & 255) as f32 / 255.,
                (c & 255) as f32 / 255.,
                1.,
            ];
        }
        data[4] = [
            key.width as f32,
            key.height as f32,
            (self.elapsed / INTERVAL) as f32,
            self.motion.transition,
        ];
        data[5] = self.motion.bands;
        data[6] = [
            self.motion.phase,
            self.motion.travel,
            self.motion.sway,
            self.motion.surge,
        ];
        let mut bytes = Vec::with_capacity(INPUT_BYTES);
        bytes.extend_from_slice(bytemuck::cast_slice(&data));
        bytes.extend_from_slice(bytemuck::cast_slice(&self.current));
        let (tail, head) = self.history.split_at(self.head);
        bytes.extend_from_slice(bytemuck::cast_slice(head.as_flattened()));
        bytes.extend_from_slice(bytemuck::cast_slice(tail.as_flattened()));
        bytes.into_boxed_slice()
    }
    pub(super) fn paint(
        &self,
        bounds: Bounds<Pixels>,
        colors: [u32; 3],
        bloom: f32,
        window: &mut Window,
    ) {
        if !self.lit() {
            return;
        }
        let w = bounds.size.width / px(1.);
        let h = bounds.size.height / px(1.);
        let scale = window.scale_factor().min(1920. / w).min(1080. / h);
        let mut key = Key {
            time: self.time,
            width: ((w * scale).ceil() as u32).max(16).next_multiple_of(16),
            height: ((h * scale).ceil() as u32).max(16).next_multiple_of(16),
            colors,
            bloom,
        };
        let mut slot = self.surface.borrow_mut();
        // Placements of this scene share one bounded output, including during pause.
        if let Some(previous) = slot.as_ref() {
            key.width = key.width.max(previous.key.width);
            key.height = key.height.max(previous.key.height);
        }
        let state = if let Some(surface) = slot.as_ref()
            && surface.key == key
        {
            surface.state.clone()
        } else {
            let program = gpu::program(bloom > 0.);
            let state = slot
                .as_ref()
                .filter(|s| Arc::ptr_eq(s.state.program(), program))
                .map_or_else(
                    || GpuProgramState::new(program.clone()),
                    |s| s.state.clone(),
                );
            if let Err(error) = state.publish([key.width, key.height], self.inputs(key)) {
                eprintln!("Spectral Waves publication: {error}");
                return;
            }
            *slot = Some(Surface {
                state: state.clone(),
                key,
            });
            state
        };
        if let Err(error) = window.paint_gpu(bounds, GpuSource::Program(state)) {
            eprintln!("Spectral Waves paint: {error}");
        }
    }
}
#[derive(PartialEq, Clone, Copy)]
struct Key {
    time: f64,
    width: u32,
    height: u32,
    colors: [u32; 3],
    bloom: f32,
}
struct Surface {
    state: Arc<GpuProgramState>,
    key: Key,
}

#[derive(Default)]
struct Motion {
    previous: [f32; 4],
    bands: [f32; 4],
    pulse: f32,
    surge: f32,
    phase: f32,
    travel: f32,
    sway: f32,
    balance: f32,
    charge: f32,
    transition: f32,
    cooldown: f32,
    refractory: f32,
}
impl Motion {
    fn advance(&mut self, dt: f32, levels: &Spectrum, drive: Drive) {
        // Detect attacks before smoothing the bands that deform the whole field.
        let mut rise = 0.;
        for (i, group) in levels.as_chunks::<24>().0.iter().enumerate() {
            let level = (group.iter().map(|x| x * x).sum::<f32>() / 24.)
                .sqrt()
                .min(1.);
            rise += (level - self.previous[i]).max(0.) * [1., 0.55, 0.35, 0.][i];
            self.previous[i] = level;
            let rate = [5., 7., 10., 22.][i];
            self.bands[i] += (level - self.bands[i]) * (1. - (-dt * rate).exp());
        }
        let hit = drive.onset.max(rise * 0.135 / dt.max(0.001)).min(1.);
        self.pulse = hit.max(self.pulse * (-dt * 7.).exp());
        self.surge += (self.pulse - self.surge) * (1. - (-dt * 14.).exp());
        let [low, body, mid, air] = self.bands;
        self.phase += dt * (0.44 + 1.25 * body + 0.9 * mid + 0.65 * low + 0.55 * self.surge);
        self.sway += (self.balance - self.sway) * (1. - (-dt * 6.).exp());
        self.cooldown = (self.cooldown - dt).max(0.);
        self.refractory = (self.refractory - dt).max(0.);
        self.charge *= (-dt * 0.43).exp();
        if self.transition > 0. {
            self.transition += dt;
            if self.transition >= 11.6 {
                self.transition = 0.;
            }
        } else if self.cooldown == 0. && self.refractory == 0. && hit > 0.24 && drive.energy > 0.26
        {
            self.charge += hit.min(0.6);
            self.refractory = 0.26;
            if self.charge > 1.55 {
                self.transition = 6.;
                self.cooldown = 15.;
                self.charge = 0.;
            }
        }
        let rush = (1. - (self.transition - 10.4).abs()).max(0.);
        let speed = 0.04 + 0.08 * air + 0.17 * low + 0.22 * self.surge + 0.49 * rush;
        self.travel = (self.travel + dt * speed).fract();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sustained_sound_needs_repeated_attacks_to_trigger_a_vortex() {
        let mut m = Motion::default();
        let mut drive = Drive {
            energy: 0.8,
            ..Default::default()
        };
        for _ in 0..1200 {
            m.advance(0.02, &[0.5; BANDS], drive);
            assert_eq!(m.transition, 0.);
        }
        for i in 0..90 {
            drive.onset = if i % 20 == 0 { 0.9 } else { 0. };
            m.advance(0.02, &[0.5; BANDS], drive);
        }
        assert!(m.transition > 6.);
        for i in 0..360 {
            drive.onset = if i % 20 == 0 { 0.9 } else { 0. };
            m.advance(0.02, &[0.5; BANDS], drive);
        }
        assert_eq!(m.transition, 0.);
    }
    #[test]
    fn strong_attack_lights_immediately_and_accelerates_without_a_position_jump() {
        let mut motion = Motion::default();
        let dt = 1. / 120.;
        let mut drive = Drive {
            energy: 0.8,
            onset: 1.,
            ..Default::default()
        };
        motion.advance(dt, &[0.; BANDS], drive);
        assert_eq!(motion.pulse, 1.);
        let first = motion.travel;
        assert!(first > 0.04 * dt && first < 0.1 * dt);
        drive.onset = 0.;
        for _ in 0..8 {
            motion.advance(dt, &[0.; BANDS], drive);
        }
        let before = motion.travel;
        motion.advance(dt, &[0.; BANDS], drive);
        assert!(motion.travel - before > first * 2.);
        for _ in 0..120 {
            motion.advance(dt, &[0.; BANDS], drive);
        }
        let before = motion.travel;
        motion.advance(dt, &[0.; BANDS], drive);
        assert!(motion.travel - before < first);
    }

    #[test]
    fn delayed_frame_preserves_the_same_wave_fronts_as_regular_ticks() {
        let mut late = Scene::new();
        let mut regular = Scene::new();
        for scene in [&mut late, &mut regular] {
            scene.accept(&[0.; BANDS], 70., 1., 0.);
        }
        late.advance(0.1, Drive::default());
        for _ in 0..6 {
            regular.advance(1. / 60., Drive::default());
        }
        for row in 0..3 {
            let sample = |s: &Scene| s.history[(s.head + row) % s.history.len()];
            for (a, b) in sample(&late).into_iter().zip(sample(&regular)) {
                assert!((a - b).abs() < 0.001);
            }
        }
    }

    #[test]
    fn a_low_peak_propagates_through_delayed_spectra_then_expires() {
        let mut scene = Scene::new();
        let mut levels = [-100.; 120];
        levels[28] = -3.;
        scene.accept(&levels, 70., 1.5, 0.);
        let key = Key {
            time: 0.,
            width: 640,
            height: 480,
            colors: [0; 3],
            bloom: 1.,
        };
        scene.advance(0.05, Drive::default());
        let history = |s: &Scene| {
            s.inputs(key)[7 * 16..]
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(f32::from_ne_bytes)
                .collect::<Vec<_>>()
        };
        let first = history(&scene);
        assert!(first[..48].iter().any(|v| *v > 0.5));
        assert!(first[48..96].iter().all(|v| *v == 0.));
        scene.accept(&[-100.; 120], 70., 1.5, 0.);
        for _ in 0..20 {
            scene.advance(0.05, Drive::default());
        }
        let after = history(&scene);
        assert!(after[30 * 96..32 * 96].iter().any(|v| *v > 0.3));
        for _ in 0..60 {
            scene.advance(0.05, Drive::default());
        }
        assert!(history(&scene).iter().all(|v| *v < 0.001));
    }
}
