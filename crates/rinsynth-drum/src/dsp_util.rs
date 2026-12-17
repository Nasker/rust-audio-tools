//! Small self-contained DSP helpers for the drum voices. The shared crate's
//! `sine_lut`/`xorshift32` are crate-private; these local equivalents keep the
//! drum voice hot loops free of cross-crate plumbing.

use std::f32::consts::TAU;
use std::sync::OnceLock;

const LUT_N: usize = 2048;

fn lut() -> &'static [f32; LUT_N] {
    static LUT: OnceLock<[f32; LUT_N]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = [0.0f32; LUT_N];
        for (i, s) in t.iter_mut().enumerate() {
            *s = (i as f32 / LUT_N as f32 * TAU).sin();
        }
        t
    })
}

/// Sine lookup, `turns` wraps mod 1. Linear-interpolated.
#[inline(always)]
pub fn sin_t(turns: f32) -> f32 {
    let t = lut();
    let x = turns - turns.floor();
    let f = x * LUT_N as f32;
    let i = f as usize;
    let a = t[i];
    let b = t[(i + 1) & (LUT_N - 1)];
    a + (b - a) * (f - i as f32)
}

/// Naive square, `turns` wraps mod 1. Aliasing is intentional here — the
/// metallic cluster voices (hats/cymbals/cowbell) lean on non-harmonic
/// content for their character, same as the 808's unfiltered squares.
#[inline(always)]
pub fn sq_t(turns: f32) -> f32 {
    if turns - turns.floor() < 0.5 {
        1.0
    } else {
        -1.0
    }
}

/// White noise, one xorshift32 step per sample.
pub struct Noise {
    state: u32,
}

impl Noise {
    pub fn new(seed: u32) -> Self {
        Self {
            state: seed | 1,
        }
    }

    #[inline(always)]
    pub fn next(&mut self) -> f32 {
        let mut s = self.state;
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        self.state = s;
        s as f32 / 2147483648.0
    }
}

/// One-shot exponential decay envelope: `level *= coef` per sample. Cheap —
/// no stages, the whole drum world is attack-less decays.
pub struct ExpEnv {
    pub level: f32,
    coef: f32,
}

impl ExpEnv {
    pub fn new() -> Self {
        Self {
            level: 0.0,
            coef: 0.999,
        }
    }

    /// Decay time to ~-80 dB, in milliseconds.
    pub fn set_decay(&mut self, ms: f32, sample_rate: f32) {
        let n = (ms * 0.001 * sample_rate).max(1.0);
        self.coef = (-9.2103 / n).exp();
    }

    #[inline(always)]
    pub fn next(&mut self) -> f32 {
        self.level *= self.coef;
        self.level
    }
}

/// Map a normalized 0..1 param to a musical range exponentially
/// (feels linear-ish in time/frequency domains).
#[inline]
pub fn map_exp(v: f32, lo: f32, hi: f32) -> f32 {
    lo * (hi / lo).powf(v.clamp(0.0, 1.0))
}

/// Velocity → amplitude taper. Quadratic: ~-6 dB at 70%, ~-12 dB at half
/// velocity, ~-25 dB on ghost hits — enough range to actually feel, unlike
/// the old `0.55 + 0.45·v` linear floor (≈5 dB total).
#[inline]
pub fn vel_amp(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    v * v
}
