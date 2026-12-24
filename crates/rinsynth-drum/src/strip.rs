//! Per-part channel strip: multimode SVF → waveshaper, Electribe-style.
//!
//! Both stages bypass to a single branch when their mode is `Off`, so a
//! stock kit costs nothing. Params sync lazily — setters only run when a
//! value actually changed (the cutoff map and coefficient update both pay
//! a transcendent on Xtensa).

use std::f32::consts::PI;

use rinsynth_dsp::effects::Distortion;
use rinsynth_model::effects::DistortionType;
use rinsynth_model::types::{SampleRate, StereoSample};

use crate::PartParams;

/// Filter mode, wire value 0..4 (off/lowpass/highpass/bandpass/notch).
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum FMode {
    #[default]
    Off = 0,
    LowPass = 1,
    HighPass = 2,
    BandPass = 3,
    Notch = 4,
}

impl FMode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => FMode::LowPass,
            2 => FMode::HighPass,
            3 => FMode::BandPass,
            4 => FMode::Notch,
            _ => FMode::Off,
        }
    }
}

/// Distortion type, wire value 0..4 (off/tube/fuzz/crush/fold) — same
/// shapers the subtractive's FX chain exposes.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum DType {
    #[default]
    Off = 0,
    Tube = 1,
    Fuzz = 2,
    Crush = 3,
    Fold = 4,
}

impl DType {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => DType::Tube,
            2 => DType::Fuzz,
            3 => DType::Crush,
            4 => DType::Fold,
            _ => DType::Off,
        }
    }

    fn to_distortion(self) -> DistortionType {
        match self {
            DType::Fuzz => DistortionType::Fuzz,
            DType::Crush => DistortionType::Bitcrush,
            DType::Fold => DistortionType::Fold,
            _ => DistortionType::Tube,
        }
    }
}

#[derive(Clone, Copy)]
struct FilterCoefficients {
    a1: f32,
    a2: f32,
    a3: f32,
    k: f32,
    in_gain: f32,
}

impl FilterCoefficients {
    fn new(cutoff: f32, reso: f32, sample_rate: SampleRate) -> Self {
        let fs = sample_rate.max(1) as f32;
        let max_fc = fs * 0.42;
        let fc = (30.0 * (18500.0f32 / 30.0).powf(cutoff.clamp(0.0, 1.0)))
            .clamp(25.0_f32.min(max_fc), max_fc);
        let (sw, cw) = (PI * fc / fs).sin_cos();
        let g = (sw / cw.max(1e-4)).min(10.0);
        let r = reso.clamp(0.0, 1.0);
        let k = 1.414_213_5 - 1.334_213_5 * r;
        let a1 = 1.0 / (1.0 + g * (g + k));
        let a2 = g * a1;
        Self {
            a1,
            a2,
            a3: g * a2,
            k,
            in_gain: 1.0 / (1.0 + 0.65 * r * r),
        }
    }

    #[inline]
    fn slew(&mut self, target: &Self) {
        const SLEW: f32 = 0.02;
        self.a1 += SLEW * (target.a1 - self.a1);
        self.a2 += SLEW * (target.a2 - self.a2);
        self.a3 += SLEW * (target.a3 - self.a3);
        self.k += SLEW * (target.k - self.k);
        self.in_gain += SLEW * (target.in_gain - self.in_gain);
    }
}

/// Mono Zavalishin TPT state-variable filter.
struct StripFilter {
    coeffs: FilterCoefficients,
    target: FilterCoefficients,
    mode: FMode,
    ic1: f32,
    ic2: f32,
}

impl StripFilter {
    fn new(sample_rate: SampleRate) -> Self {
        let coeffs = FilterCoefficients::new(1.0, 0.0, sample_rate);
        Self {
            coeffs,
            target: coeffs,
            mode: FMode::Off,
            ic1: 0.0,
            ic2: 0.0,
        }
    }

    fn reset(&mut self, mode: FMode) {
        self.mode = mode;
        self.coeffs = self.target;
        self.ic1 = 0.0;
        self.ic2 = 0.0;
    }

    #[inline]
    #[cfg_attr(target_os = "espidf", link_section = ".iram1.text")]
    fn process(&mut self, x: f32) -> f32 {
        self.coeffs.slew(&self.target);
        let c = &self.coeffs;
        let xin = x * c.in_gain;
        let v3 = (xin + 1e-19) - self.ic2;
        let v1 = c.a1 * self.ic1 + c.a2 * v3;
        let v2 = self.ic2 + c.a2 * self.ic1 + c.a3 * v3;
        let mut ic1 = 2.0 * v1 - self.ic1;
        let abs_ic1 = ic1.abs();
        if abs_ic1 > 0.85 {
            let u = ((abs_ic1 - 0.85) * (1.0 / 0.85)).min(1.0);
            let sat = 0.85 + 0.85 * u * (1.0 - 0.333_333_34 * u * u);
            ic1 = ic1.signum() * sat;
        }
        self.ic1 = ic1;
        self.ic2 = 2.0 * v2 - self.ic2;
        match self.mode {
            FMode::Off => x,
            FMode::LowPass => v2,
            FMode::BandPass => v1,
            FMode::HighPass => xin - c.k * v1 - v2,
            FMode::Notch => xin - c.k * v1,
        }
    }
}

pub struct ChannelStrip {
    sr: SampleRate,
    filter: StripFilter,
    dist: Distortion,
    /// Last synced strip params — setters only rerun on change.
    syncd: (u8, u32, u32, u8, u32, u32),
}

impl ChannelStrip {
    pub fn new(sample_rate: SampleRate) -> Self {
        Self {
            sr: sample_rate,
            filter: StripFilter::new(sample_rate),
            dist: Distortion::new(),
            syncd: (u8::MAX, 1.0_f32.to_bits(), 0, u8::MAX, 0, 0),
        }
    }

    /// Push param changes into the two stages; ~free when nothing moved.
    /// A mode change resets the integrators and snaps to the target coefficients.
    pub fn sync(&mut self, p: &PartParams) {
        let key = (
            p.fmode,
            p.fcut.to_bits(),
            p.fres.to_bits(),
            p.dtype,
            p.drv.to_bits(),
            p.dmix.to_bits(),
        );
        if key == self.syncd {
            return;
        }
        if key.1 != self.syncd.1 || key.2 != self.syncd.2 {
            self.filter.target = FilterCoefficients::new(p.fcut, p.fres, self.sr);
        }
        if key.0 != self.syncd.0 {
            self.filter.reset(FMode::from_u8(p.fmode));
        }
        if key.3 != self.syncd.3 && p.dtype > 0 {
            self.dist.set_type(DType::from_u8(p.dtype).to_distortion());
        }
        if key.4 != self.syncd.4 {
            self.dist.set_drive(p.drv);
        }
        if key.5 != self.syncd.5 {
            self.dist.set_mix(p.dmix);
        }
        self.syncd = key;
    }

    pub(crate) fn invalidate_filter_mode(&mut self) {
        self.syncd.0 = u8::MAX;
    }

    /// True when either stage would alter the signal — lets the render
    /// loop skip sync/process entirely for stock parts.
    #[inline]
    pub fn active(&self, p: &PartParams) -> bool {
        p.fmode > 0 || p.dtype > 0
    }

    /// Strip path: SVF (when enabled) → waveshaper (when enabled). The
    /// param flags gate each stage — a stock part costs two branches.
    #[inline]
    #[cfg_attr(target_os = "espidf", link_section = ".iram1.text")]
    pub fn process(&mut self, v: f32, p: &PartParams) -> f32 {
        let v = if p.fmode > 0 { self.filter.process(v) } else { v };
        if p.dtype > 0 {
            self.dist.process_stereo(StereoSample::new(v, v)).left
        } else {
            v
        }
    }
}
