//! Per-part channel strip: multimode SVF → waveshaper, Electribe-style.
//!
//! Both stages bypass to a single branch when their mode is `Off`, so a
//! stock kit costs nothing. Params sync lazily — setters only run when a
//! value actually changed (the cutoff map and coefficient update both pay
//! a transcendent on Xtensa).

use rinsynth_dsp::effects::Distortion;
use rinsynth_dsp::filter::{Filter, FilterMode, SVFilter};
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

    fn to_filter(self) -> FilterMode {
        match self {
            FMode::LowPass => FilterMode::LowPass,
            FMode::HighPass => FilterMode::HighPass,
            FMode::BandPass => FilterMode::BandPass,
            _ => FilterMode::Notch,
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

/// Cutoff map: 0..1 → 60 Hz..16 kHz exponential.
fn cutoff_hz(v: f32) -> f32 {
    60.0 * (16000.0f32 / 60.0).powf(v.clamp(0.0, 1.0))
}

pub struct ChannelStrip {
    sr: SampleRate,
    filter: SVFilter,
    dist: Distortion,
    /// Last synced strip params — setters only rerun on change.
    syncd: (u8, u32, u32, u8, u32, u32),
}

impl ChannelStrip {
    pub fn new(sample_rate: SampleRate) -> Self {
        Self {
            sr: sample_rate,
            filter: SVFilter::new(cutoff_hz(1.0), 0.0, sample_rate),
            dist: Distortion::new(),
            syncd: (u8::MAX, 0, 0, u8::MAX, 0, 0),
        }
    }

    /// Push param changes into the two stages; ~free when nothing moved.
    /// A mode change rebuilds the filter so stale state can't pop.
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
        if key.0 != self.syncd.0 {
            self.filter = SVFilter::new(cutoff_hz(p.fcut), p.fres, self.sr);
            if p.fmode > 0 {
                self.filter.set_mode(FMode::from_u8(p.fmode).to_filter());
            }
        }
        if key.1 != self.syncd.1 || key.2 != self.syncd.2 {
            self.filter.set_cutoff(cutoff_hz(p.fcut));
            self.filter.set_resonance(p.fres);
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

    /// True when either stage would alter the signal — lets the render
    /// loop skip sync/process entirely for stock parts.
    #[inline]
    pub fn active(&self, p: &PartParams) -> bool {
        p.fmode > 0 || p.dtype > 0
    }

    /// Strip path: SVF (when enabled) → waveshaper (when enabled). The
    /// param flags gate each stage — a stock part costs two branches.
    #[inline]
    pub fn process(&mut self, v: f32, p: &PartParams) -> f32 {
        let v = if p.fmode > 0 { self.filter.process(v) } else { v };
        if p.dtype > 0 {
            self.dist.process_stereo(StereoSample::new(v, v)).left
        } else {
            v
        }
    }
}
