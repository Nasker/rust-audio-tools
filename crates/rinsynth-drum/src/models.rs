//! Synthesized drum voice models. One model per part; parameter ranges are
//! deliberately wide so a single model spans 808↔909 character rather than
//! carrying two sound sets.
//!
//! Every model exposes the same generic controls via `PartParams`:
//! - `tune`  — pitch / filter frequency (model-mapped)
//! - `decay` — envelope time (model-mapped)
//! - `tone`  — model-specific color (click/snap, noise blend, filter reso…)
//!
//! Mixer params (`level`, `pan`, `send`) are consumed by the engine, not here.

use rinsynth_dsp::{Filter, FilterMode, SVFilter};
use rinsynth_model::types::SampleRate;

use crate::dsp_util::{map_exp, sin_t, sq_t, vel_amp, ExpEnv, Noise};
use crate::PartParams;

pub trait DrumVoice {
    fn trigger(&mut self, vel: f32, p: &PartParams);
    fn next_sample(&mut self) -> f32;
    fn active(&self) -> bool;
    /// Choke-group cut: collapse the tail to a ~5 ms fade (avoids the
    /// click a hard stop would make).
    fn choke(&mut self);
}

/// TR-808 metallic section: six square-wave oscillators summed into a
/// filter. Shared by hats, cymbal, ride. Frequencies are non-harmonic on
/// purpose — the metal comes from the cluster, not the ratios.
const METAL_FREQS: [f32; 6] = [203.5, 295.0, 366.7, 425.0, 538.8, 800.0];

struct Metal {
    phases: [f32; 6],
    incs: [f32; 6],
}

impl Metal {
    fn new() -> Self {
        Self {
            phases: [0.0; 6],
            incs: [0.0; 6],
        }
    }

    fn set_freqs(&mut self, scale: f32, sr: f32) {
        for i in 0..6 {
            self.incs[i] = METAL_FREQS[i] * scale / sr;
        }
    }

    #[inline]
    fn next(&mut self) -> f32 {
        let mut s = 0.0;
        for i in 0..6 {
            self.phases[i] += self.incs[i];
            s += sq_t(self.phases[i]);
        }
        s * (1.0 / 6.0)
    }
}

// ---------------------------------------------------------------------------
// Kick — sine body + falling pitch + click transient + drive
// ---------------------------------------------------------------------------

pub struct Kick {
    sr: f32,
    phase: f32,
    f_end: f32,
    f_sweep: f32,
    sweep_env: ExpEnv,
    amp_env: ExpEnv,
    click_env: ExpEnv,
    click_gain: f32,
    drive: f32,
    noise: Noise,
}

impl Kick {
    pub fn new(sample_rate: SampleRate) -> Self {
        let mut sweep_env = ExpEnv::new();
        sweep_env.set_decay(14.0, sample_rate as f32);
        let mut click_env = ExpEnv::new();
        click_env.set_decay(2.0, sample_rate as f32);
        Self {
            sr: sample_rate as f32,
            phase: 0.0,
            f_end: 50.0,
            f_sweep: 150.0,
            sweep_env,
            amp_env: ExpEnv::new(),
            click_env,
            click_gain: 0.0,
            drive: 1.0,
            noise: Noise::new(0x1234_5678),
        }
    }
}

impl DrumVoice for Kick {
    fn trigger(&mut self, vel: f32, p: &PartParams) {
        // tune → body frequency 35..~110 Hz
        self.f_end = map_exp(p.tune, 35.0, 110.0);
        self.f_sweep = self.f_end * 4.0;
        // decay → 80 ms..4 s
        self.amp_env
            .set_decay(map_exp(p.decay, 80.0, 4000.0), self.sr);
        // tone → click level for the first half, drive for the second
        self.click_gain = (p.tone * 2.0).min(1.0) * 0.5;
        self.drive = 1.0 + ((p.tone - 0.4).max(0.0) / 0.6) * 2.5;
        self.amp_env.level = vel_amp(vel);
        self.sweep_env.level = 1.0;
        self.click_env.level = 1.0;
        self.phase = 0.0;
    }

    fn next_sample(&mut self) -> f32 {
        if !self.active() {
            return 0.0;
        }
        let f = self.f_end + self.f_sweep * self.sweep_env.next();
        self.phase += f / self.sr;
        let body = sin_t(self.phase) * self.amp_env.next();
        let click = self.noise.next() * self.click_env.next() * self.click_gain;
        rinsynth_dsp::embedded::soft_clip((body + click) * self.drive)
    }

    fn active(&self) -> bool {
        self.amp_env.level > 1e-4
    }

    fn choke(&mut self) {
        self.amp_env.set_decay(5.0, self.sr);
    }
}

// ---------------------------------------------------------------------------
// Snare — resonant tone + bandpassed noise
// ---------------------------------------------------------------------------

pub struct Snare {
    sr: f32,
    phase: f32,
    freq: f32,
    tone_env: ExpEnv,
    noise_env: ExpEnv,
    noise_mix: f32,
    filt: SVFilter,
    noise: Noise,
}

impl Snare {
    pub fn new(sample_rate: SampleRate) -> Self {
        let mut filt = SVFilter::new(1800.0, 0.15, sample_rate);
        filt.set_mode(FilterMode::BandPass);
        Self {
            sr: sample_rate as f32,
            phase: 0.0,
            freq: 180.0,
            tone_env: ExpEnv::new(),
            noise_env: ExpEnv::new(),
            noise_mix: 0.6,
            filt,
            noise: Noise::new(0x5EED_1234),
        }
    }
}

impl DrumVoice for Snare {
    fn trigger(&mut self, vel: f32, p: &PartParams) {
        self.freq = map_exp(p.tune, 140.0, 300.0);
        let d = map_exp(p.decay, 60.0, 900.0);
        self.noise_env.set_decay(d, self.sr);
        self.tone_env.set_decay((d * 0.45).max(40.0), self.sr);
        // tone → noise filter brightness + noise share of the mix
        self.filt.set_cutoff(1000.0 + p.tone * 3200.0);
        self.noise_mix = 0.45 + 0.5 * p.tone;
        self.tone_env.level = (vel_amp(vel)) * (1.0 - 0.5 * p.tone);
        self.noise_env.level = vel_amp(vel);
        self.phase = 0.0;
        self.filt.reset();
    }

    fn next_sample(&mut self) -> f32 {
        if !self.active() {
            return 0.0;
        }
        self.phase += self.freq / self.sr;
        let body = sin_t(self.phase) * self.tone_env.next();
        let snap = self.filt.process(self.noise.next()) * self.noise_env.next();
        (body + snap * self.noise_mix) * 1.1
    }

    fn active(&self) -> bool {
        self.tone_env.level > 1e-4 || self.noise_env.level > 1e-4
    }

    fn choke(&mut self) {
        self.tone_env.set_decay(5.0, self.sr);
        self.noise_env.set_decay(5.0, self.sr);
    }
}

// ---------------------------------------------------------------------------
// Tom — sine burst with slight pitch fall + click
// ---------------------------------------------------------------------------

pub struct Tom {
    sr: f32,
    base: f32,
    phase: f32,
    f_end: f32,
    f_sweep: f32,
    sweep_env: ExpEnv,
    amp_env: ExpEnv,
    click_env: ExpEnv,
    click_gain: f32,
    noise: Noise,
}

impl Tom {
    /// `base` is the part's nominal body frequency (~80/125/185 Hz for
    /// low/mid/high); `tune` scales it.
    pub fn new(sample_rate: SampleRate, base: f32) -> Self {
        let mut sweep_env = ExpEnv::new();
        sweep_env.set_decay(30.0, sample_rate as f32);
        let mut click_env = ExpEnv::new();
        click_env.set_decay(3.0, sample_rate as f32);
        Self {
            sr: sample_rate as f32,
            base,
            phase: 0.0,
            f_end: base,
            f_sweep: 0.0,
            sweep_env,
            amp_env: ExpEnv::new(),
            click_env,
            click_gain: 0.0,
            noise: Noise::new(0x0BAD_C0DE),
        }
    }
}

impl DrumVoice for Tom {
    fn trigger(&mut self, vel: f32, p: &PartParams) {
        self.f_end = self.base * map_exp(p.tune, 0.6, 1.7);
        self.f_sweep = self.f_end * 0.18;
        self.amp_env
            .set_decay(map_exp(p.decay, 120.0, 1400.0), self.sr);
        self.click_gain = p.tone * 0.3;
        self.amp_env.level = vel_amp(vel);
        self.sweep_env.level = 1.0;
        self.click_env.level = 1.0;
        self.phase = 0.0;
    }

    fn next_sample(&mut self) -> f32 {
        if !self.active() {
            return 0.0;
        }
        let f = self.f_end + self.f_sweep * self.sweep_env.next();
        self.phase += f / self.sr;
        let body = sin_t(self.phase) * self.amp_env.next();
        let click = self.noise.next() * self.click_env.next() * self.click_gain;
        body + click
    }

    fn active(&self) -> bool {
        self.amp_env.level > 1e-4
    }

    fn choke(&mut self) {
        self.amp_env.set_decay(5.0, self.sr);
    }
}

// ---------------------------------------------------------------------------
// Hats — metallic cluster → highpass → env. Closed and open share the model;
// the engine picks decay/filter ranges and chokes between them.
// ---------------------------------------------------------------------------

pub struct Hat {
    sr: f32,
    metal: Metal,
    filt: SVFilter,
    env: ExpEnv,
    noise_mix: f32,
    open: bool,
    noise: Noise,
}

impl Hat {
    pub fn new(sample_rate: SampleRate, open: bool) -> Self {
        let mut filt = SVFilter::new(8000.0, 0.0, sample_rate);
        filt.set_mode(FilterMode::HighPass);
        Self {
            sr: sample_rate as f32,
            metal: Metal::new(),
            filt,
            env: ExpEnv::new(),
            noise_mix: 0.0,
            open,
            noise: Noise::new(if open { 0x0C0A_5555 } else { 0xCA7_5555 }),
        }
    }
}

impl DrumVoice for Hat {
    fn trigger(&mut self, vel: f32, p: &PartParams) {
        self.metal.set_freqs(1.0, self.sr);
        // tune → highpass cutoff 5k..13k (drives the metal character)
        self.filt.set_cutoff(5000.0 + p.tune * 8000.0);
        let (lo, hi) = if self.open { (120.0, 900.0) } else { (25.0, 140.0) };
        self.env.set_decay(map_exp(p.decay, lo, hi), self.sr);
        // tone → noise blend (a nod at the 909's sampled hats)
        self.noise_mix = p.tone * 0.35;
        self.env.level = vel_amp(vel);
        self.filt.reset();
    }

    fn next_sample(&mut self) -> f32 {
        if !self.active() {
            return 0.0;
        }
        let m = self.filt.process(self.metal.next());
        let n = self.noise.next() * self.noise_mix;
        (m * (1.0 - self.noise_mix * 0.5) + n * 0.4) * self.env.next()
    }

    fn active(&self) -> bool {
        self.env.level > 1e-4
    }

    fn choke(&mut self) {
        self.env.set_decay(5.0, self.sr);
    }
}

// ---------------------------------------------------------------------------
// Cymbal — metallic cluster → highpass, long decay
// ---------------------------------------------------------------------------

pub struct Cymbal {
    sr: f32,
    metal: Metal,
    filt: SVFilter,
    env: ExpEnv,
    noise: Noise,
}

impl Cymbal {
    pub fn new(sample_rate: SampleRate) -> Self {
        let mut filt = SVFilter::new(5000.0, 0.1, sample_rate);
        filt.set_mode(FilterMode::HighPass);
        Self {
            sr: sample_rate as f32,
            metal: Metal::new(),
            filt,
            env: ExpEnv::new(),
            noise: Noise::new(0xC1AB_A1),
        }
    }
}

impl DrumVoice for Cymbal {
    fn trigger(&mut self, vel: f32, p: &PartParams) {
        self.metal.set_freqs(1.0 + p.tone * 0.6, self.sr);
        self.filt.set_cutoff(3000.0 + p.tune * 6000.0);
        self.env
            .set_decay(map_exp(p.decay, 400.0, 4500.0), self.sr);
        self.env.level = vel_amp(vel);
        self.filt.reset();
    }

    fn next_sample(&mut self) -> f32 {
        if !self.active() {
            return 0.0;
        }
        let m = self.filt.process(self.metal.next());
        let sizzle = self.noise.next() * 0.12;
        (m * 0.9 + sizzle) * self.env.next()
    }

    fn active(&self) -> bool {
        self.env.level > 1e-4
    }

    fn choke(&mut self) {
        self.env.set_decay(5.0, self.sr);
    }
}

// ---------------------------------------------------------------------------
// Ride — metallic cluster → bandpass ping, mid decay
// ---------------------------------------------------------------------------

pub struct Ride {
    sr: f32,
    metal: Metal,
    filt: SVFilter,
    env: ExpEnv,
}

impl Ride {
    pub fn new(sample_rate: SampleRate) -> Self {
        let mut filt = SVFilter::new(4500.0, 0.5, sample_rate);
        filt.set_mode(FilterMode::BandPass);
        Self {
            sr: sample_rate as f32,
            metal: Metal::new(),
            filt,
            env: ExpEnv::new(),
        }
    }
}

impl DrumVoice for Ride {
    fn trigger(&mut self, vel: f32, p: &PartParams) {
        self.metal.set_freqs(0.9 + p.tune * 0.4, self.sr);
        self.filt.set_cutoff(3000.0 + p.tone * 5000.0);
        self.env
            .set_decay(map_exp(p.decay, 250.0, 2500.0), self.sr);
        self.env.level = vel_amp(vel);
        self.filt.reset();
    }

    fn next_sample(&mut self) -> f32 {
        if !self.active() {
            return 0.0;
        }
        self.filt.process(self.metal.next()) * 1.6 * self.env.next()
    }

    fn active(&self) -> bool {
        self.env.level > 1e-4
    }

    fn choke(&mut self) {
        self.env.set_decay(5.0, self.sr);
    }
}

// ---------------------------------------------------------------------------
// Clap — bandpassed noise with the multi-strike "flam" envelope
// ---------------------------------------------------------------------------

pub struct Clap {
    sr: f32,
    filt: SVFilter,
    env: ExpEnv,
    vel: f32,
    /// Samples elapsed since trigger; drives the early flam pulses.
    t: u32,
    flam_period: u32,
    noise: Noise,
}

impl Clap {
    pub fn new(sample_rate: SampleRate) -> Self {
        let mut filt = SVFilter::new(1200.0, 0.4, sample_rate);
        filt.set_mode(FilterMode::BandPass);
        let flam_period = (0.011 * sample_rate as f32) as u32;
        Self {
            sr: sample_rate as f32,
            filt,
            env: ExpEnv::new(),
            vel: 0.0,
            t: flam_period * 4,
            flam_period,
            noise: Noise::new(0xC1A9_5EED),
        }
    }
}

impl DrumVoice for Clap {
    fn trigger(&mut self, vel: f32, p: &PartParams) {
        self.filt.set_cutoff(900.0 + p.tone * 1400.0);
        self.env
            .set_decay(map_exp(p.decay, 100.0, 1800.0), self.sr);
        self.vel = vel_amp(vel);
        self.env.level = 0.0;
        self.t = 0;
        self.filt.reset();
    }

    fn next_sample(&mut self) -> f32 {
        if !self.active() {
            return 0.0;
        }
        // Flam: for the first 4 pulse periods the envelope re-peaks at each
        // period boundary and decays hard between them; after that it flows
        // into the main decay.
        let flam_end = self.flam_period * 4;
        if self.t < flam_end {
            if self.t % self.flam_period == 0 {
                self.env.level = self.vel;
            } else {
                // hard in-pulse decay to ~35%
                self.env.level *= (-1.05 / self.flam_period as f32 * 6.0).exp();
            }
        } else {
            self.env.next();
        }
        self.t += 1;
        self.filt.process(self.noise.next()) * 1.8 * self.env.level
    }

    fn active(&self) -> bool {
        self.t < self.flam_period * 4 || self.env.level > 1e-4
    }

    fn choke(&mut self) {
        self.t = self.flam_period * 4;
        self.env.set_decay(5.0, self.sr);
    }
}

// ---------------------------------------------------------------------------
// Rimshot — two resonant pings + click, very short
// ---------------------------------------------------------------------------

pub struct Rim {
    sr: f32,
    ph1: f32,
    ph2: f32,
    f1: f32,
    f2: f32,
    env: ExpEnv,
    click_env: ExpEnv,
    noise: Noise,
}

impl Rim {
    pub fn new(sample_rate: SampleRate) -> Self {
        let mut click_env = ExpEnv::new();
        click_env.set_decay(3.0, sample_rate as f32);
        Self {
            sr: sample_rate as f32,
            ph1: 0.0,
            ph2: 0.0,
            f1: 500.0,
            f2: 1667.0,
            env: ExpEnv::new(),
            click_env,
            noise: Noise::new(0x1121_5EED),
        }
    }
}

impl DrumVoice for Rim {
    fn trigger(&mut self, vel: f32, p: &PartParams) {
        let scale = 0.7 + p.tune * 0.9;
        self.f1 = 500.0 * scale;
        self.f2 = 1667.0 * scale;
        self.env
            .set_decay(map_exp(p.decay, 12.0, 90.0), self.sr);
        self.env.level = vel_amp(vel);
        self.click_env.level = p.tone * 0.7;
        self.ph1 = 0.0;
        self.ph2 = 0.0;
    }

    fn next_sample(&mut self) -> f32 {
        if !self.active() {
            return 0.0;
        }
        self.ph1 += self.f1 / self.sr;
        self.ph2 += self.f2 / self.sr;
        let pings = (sin_t(self.ph1) * 0.6 + sin_t(self.ph2) * 0.4) * self.env.next();
        let click = self.noise.next() * self.click_env.next();
        pings + click
    }

    fn active(&self) -> bool {
        self.env.level > 1e-4
    }

    fn choke(&mut self) {
        self.env.set_decay(5.0, self.sr);
    }
}

// ---------------------------------------------------------------------------
// Cowbell — two detuned squares → bandpass
// ---------------------------------------------------------------------------

pub struct Bell {
    sr: f32,
    ph1: f32,
    ph2: f32,
    f1: f32,
    f2: f32,
    filt: SVFilter,
    env: ExpEnv,
}

impl Bell {
    pub fn new(sample_rate: SampleRate) -> Self {
        let mut filt = SVFilter::new(2400.0, 0.5, sample_rate);
        filt.set_mode(FilterMode::BandPass);
        Self {
            sr: sample_rate as f32,
            ph1: 0.0,
            ph2: 0.0,
            f1: 540.0,
            f2: 800.0,
            filt,
            env: ExpEnv::new(),
        }
    }
}

impl DrumVoice for Bell {
    fn trigger(&mut self, vel: f32, p: &PartParams) {
        let scale = 0.6 + p.tune * 0.8;
        self.f1 = 540.0 * scale;
        self.f2 = 800.0 * scale;
        self.filt.set_cutoff(1500.0 + p.tone * 3000.0);
        self.env
            .set_decay(map_exp(p.decay, 50.0, 600.0), self.sr);
        self.env.level = vel_amp(vel);
        self.ph1 = 0.0;
        self.ph2 = 0.0;
        self.filt.reset();
    }

    fn next_sample(&mut self) -> f32 {
        if !self.active() {
            return 0.0;
        }
        self.ph1 += self.f1 / self.sr;
        self.ph2 += self.f2 / self.sr;
        let s = (sq_t(self.ph1) + sq_t(self.ph2)) * 0.5;
        self.filt.process(s) * 1.7 * self.env.next()
    }

    fn active(&self) -> bool {
        self.env.level > 1e-4
    }

    fn choke(&mut self) {
        self.env.set_decay(5.0, self.sr);
    }
}
