//! 10-band graphic equalizer built from RBJ peaking biquads.
//!
//! Gains live in atomics so the UI thread can change them while the audio
//! thread runs; the audio thread notices a new generation and recomputes its
//! coefficients between buffers, never allocating.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub const BANDS: [f32; 10] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];
pub const MAX_DB: f32 = 12.0;
const Q: f32 = 1.41; // about one octave per band

/// Shared, lock-free EQ settings.
pub struct EqParams {
    gains_db: [AtomicU32; 10],
    preamp_db: AtomicU32,
    enabled: AtomicBool,
    generation: AtomicU32,
}

impl EqParams {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            gains_db: Default::default(),
            preamp_db: AtomicU32::new(0f32.to_bits()),
            enabled: AtomicBool::new(false),
            generation: AtomicU32::new(1),
        })
    }

    pub fn set_gain(&self, band: usize, db: f32) {
        if let Some(g) = self.gains_db.get(band) {
            g.store(db.clamp(-MAX_DB, MAX_DB).to_bits(), Ordering::Relaxed);
            self.generation.fetch_add(1, Ordering::Release);
        }
    }

    pub fn gain(&self, band: usize) -> f32 {
        f32::from_bits(self.gains_db[band].load(Ordering::Relaxed))
    }

    pub fn set_preamp(&self, db: f32) {
        self.preamp_db
            .store(db.clamp(-MAX_DB, MAX_DB).to_bits(), Ordering::Relaxed);
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub fn preamp(&self) -> f32 {
        f32::from_bits(self.preamp_db.load(Ordering::Relaxed))
    }

    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn gains(&self) -> [f32; 10] {
        std::array::from_fn(|i| self.gain(i))
    }
}

#[derive(Clone, Copy, Default)]
struct Coefs {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl Coefs {
    fn peaking(freq: f32, q: f32, db: f32, rate: f32) -> Self {
        let a = 10f32.powf(db / 40.0);
        let w0 = 2.0 * std::f32::consts::PI * (freq / rate).min(0.49);
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        let a0 = 1.0 + alpha / a;
        Self {
            b0: (1.0 + alpha * a) / a0,
            b1: (-2.0 * cos) / a0,
            b2: (1.0 - alpha * a) / a0,
            a1: (-2.0 * cos) / a0,
            a2: (1.0 - alpha / a) / a0,
        }
    }
}

/// Transposed direct form II state, per channel.
#[derive(Clone, Copy, Default)]
struct State {
    z1: f32,
    z2: f32,
}

/// Per-stream processor that lives on the audio thread.
pub struct Equalizer {
    params: Arc<EqParams>,
    seen_generation: u32,
    rate: f32,
    channels: usize,
    coefs: [Coefs; 10],
    active: [bool; 10],
    state: Vec<[State; 10]>,
    preamp: f32,
    enabled: bool,
}

impl Equalizer {
    pub fn new(params: Arc<EqParams>, rate: u32, channels: usize) -> Self {
        let mut eq = Self {
            params,
            seen_generation: 0,
            rate: rate as f32,
            channels: channels.max(1),
            coefs: [Coefs::default(); 10],
            active: [false; 10],
            state: vec![[State::default(); 10]; channels.max(1)],
            preamp: 1.0,
            enabled: false,
        };
        eq.refresh();
        eq
    }

    fn refresh(&mut self) {
        let generation = self.params.generation.load(Ordering::Acquire);
        if generation == self.seen_generation {
            return;
        }
        self.seen_generation = generation;
        self.enabled = self.params.enabled();
        self.preamp = 10f32.powf(self.params.preamp() / 20.0);
        for (i, freq) in BANDS.iter().enumerate() {
            let db = self.params.gain(i);
            self.active[i] = db.abs() > 0.05;
            self.coefs[i] = Coefs::peaking(*freq, Q, db, self.rate);
        }
    }

    /// Processes interleaved samples in place.
    pub fn process(&mut self, buf: &mut [f32]) {
        self.refresh();
        if !self.enabled {
            return;
        }
        let ch = self.channels;
        for frame in buf.chunks_mut(ch) {
            for (c, sample) in frame.iter_mut().enumerate() {
                let mut x = *sample * self.preamp;
                let st = &mut self.state[c];
                for b in 0..10 {
                    if !self.active[b] {
                        continue;
                    }
                    let k = self.coefs[b];
                    let s = &mut st[b];
                    let y = k.b0 * x + s.z1;
                    s.z1 = k.b1 * x - k.a1 * y + s.z2;
                    s.z2 = k.b2 * x - k.a2 * y;
                    x = y;
                }
                // Soft clip only when boosting could push us over full scale.
                *sample = if x.abs() > 0.95 { x.tanh() } else { x };
            }
        }
    }

    pub fn reset(&mut self) {
        for st in &mut self.state {
            *st = [State::default(); 10];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(v: &[f32]) -> f32 {
        (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt()
    }

    fn tone(freq: f32, rate: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| 0.25 * (2.0 * std::f32::consts::PI * freq * i as f32 / rate).sin())
            .collect()
    }

    #[test]
    fn flat_eq_is_transparent() {
        let p = EqParams::new();
        p.set_enabled(true);
        let mut eq = Equalizer::new(p, 48_000, 1);
        let src = tone(1000.0, 48_000.0, 4800);
        let mut buf = src.clone();
        eq.process(&mut buf);
        assert_eq!(src, buf);
    }

    #[test]
    fn boost_raises_band_level() {
        let p = EqParams::new();
        p.set_enabled(true);
        p.set_gain(5, 6.0); // 1 kHz
        let mut eq = Equalizer::new(p, 48_000, 1);
        let mut buf = tone(1000.0, 48_000.0, 48_000);
        let before = rms(&buf[24_000..]);
        eq.process(&mut buf);
        let ratio_db = 20.0 * (rms(&buf[24_000..]) / before).log10();
        assert!((ratio_db - 6.0).abs() < 0.5, "got {ratio_db} dB");
    }
}
