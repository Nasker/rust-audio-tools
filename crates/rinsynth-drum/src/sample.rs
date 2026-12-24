//! Per-part sample playback voice. The slot lives in whatever memory the
//! firmware hands it (PSRAM on the target); playback is linear-interpolated
//! with rate (pitch), one-shot amp decay, and an optional bit-depth reducer
//! for 909-style grit.
//!
//! This is a percussion-shot player, not a sampler: `MAX_SAMPLES` caps the
//! buffer.

use rinsynth_model::types::SampleRate;

use crate::dsp_util::{map_exp, vel_amp, ExpEnv};
use crate::PartParams;

/// Longest accepted sample, in frames (~1.5 s @ 44.1 kHz).
pub const MAX_SAMPLES: usize = 66_000;

pub struct SampleVoice {
    pub data: Vec<i16>,
    pos: f32,
    step: f32,
    env: ExpEnv,
    vel: f32,
    /// 2..16 — quantization depth on playback; 16 = off.
    crush_bits: u8,
    active: bool,
    sr: f32,
}

impl SampleVoice {
    pub fn new(sample_rate: SampleRate) -> Self {
        Self {
            data: Vec::new(),
            pos: 0.0,
            step: 1.0,
            env: ExpEnv::new(),
            vel: 0.0,
            crush_bits: 16,
            active: false,
            sr: sample_rate as f32,
        }
    }

    /// Replace the slot's content. Over-length input is truncated.
    pub fn set_sample(&mut self, data: &[f32]) {
        self.data.clear();
        self.data.extend(
            data.iter()
                .take(MAX_SAMPLES)
                .map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i16),
        );
        self.active = false;
    }

    pub fn set_sample_i16(&mut self, mut data: Vec<i16>) -> Vec<i16> {
        data.truncate(MAX_SAMPLES);
        self.active = false;
        std::mem::replace(&mut self.data, data)
    }

    pub fn has_sample(&self) -> bool {
        !self.data.is_empty()
    }

    pub fn trigger(&mut self, vel: f32, p: &PartParams, sr: f32) {
        if self.data.is_empty() {
            return;
        }
        self.step = map_exp(p.tune, 0.5, 2.0);
        self.env
            .set_decay(map_exp(p.decay, 40.0, 4000.0), sr);
        // tone → bit depth: 0 = pristine 16-bit, 1 = 4-bit crunch
        self.crush_bits = (16.0 - p.tone * 12.0).round().clamp(4.0, 16.0) as u8;
        self.env.level = vel_amp(vel);
        self.vel = 1.0;
        self.pos = 0.0;
        self.active = true;
    }

    #[inline]
    #[cfg_attr(target_os = "espidf", link_section = ".iram1.text")]
    pub fn next_sample(&mut self) -> f32 {
        if !self.active {
            return 0.0;
        }
        let i = self.pos as usize;
        if i + 1 >= self.data.len() {
            self.active = false;
            return 0.0;
        }
        let frac = self.pos - i as f32;
        let s0 = self.data[i] as f32;
        let s1 = self.data[i + 1] as f32;
        let mut s = (s0 + (s1 - s0) * frac) * (1.0 / 32768.0);
        self.pos += self.step;
        if self.crush_bits < 16 {
            let g = (1u32 << (self.crush_bits - 1)) as f32;
            s = (s * g).round() / g;
        }
        s * self.env.next() * self.vel
    }

    pub fn active(&self) -> bool {
        self.active
    }

    /// Choke-group cut: collapse the tail to a ~5 ms fade.
    pub fn choke(&mut self) {
        if self.active {
            self.env.set_decay(5.0, self.sr);
        }
    }
}
