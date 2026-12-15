//! Electribe-style send-FX loop: the parts' send bus feeds up to three
//! serial effect slots, each selectable. Wet-only — dry never reaches the
//! bus, so all effects run at 100% mix and the result is summed back into
//! the master.

use rinsynth_dsp::{Chorus, Delay, Distortion, Reverb};
use rinsynth_dsp::effects::DistortionType;
use rinsynth_model::types::{SampleRate, StereoSample};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum FxKind {
    Off,
    Delay,
    Reverb,
    /// Tube — the general "dist" slot.
    Distortion,
    Fuzz,
    Crush,
    Fold,
    Chorus,
}

impl FxKind {
    pub fn name(&self) -> &'static str {
        match self {
            FxKind::Off => "off",
            FxKind::Delay => "delay",
            FxKind::Reverb => "reverb",
            FxKind::Distortion => "dist",
            FxKind::Fuzz => "fuzz",
            FxKind::Crush => "crush",
            FxKind::Fold => "fold",
            FxKind::Chorus => "chorus",
        }
    }

    pub fn from_name(s: &str) -> Self {
        match s {
            "delay" => FxKind::Delay,
            "reverb" | "verb" => FxKind::Reverb,
            "dist" | "distortion" | "tube" => FxKind::Distortion,
            "fuzz" => FxKind::Fuzz,
            "crush" | "bitcrush" => FxKind::Crush,
            "fold" => FxKind::Fold,
            "chorus" => FxKind::Chorus,
            _ => FxKind::Off,
        }
    }
}

enum FxSlot {
    Off,
    Delay(Delay),
    Reverb(Reverb),
    Dist(Distortion),
    Chorus(Chorus),
}

impl FxSlot {
    #[inline]
    fn process(&mut self, s: StereoSample) -> StereoSample {
        match self {
            FxSlot::Delay(d) => d.process_stereo(s),
            FxSlot::Reverb(r) => r.process_stereo(s),
            FxSlot::Dist(d) => d.process_stereo(s),
            FxSlot::Chorus(c) => c.process_stereo(s),
            FxSlot::Off => s,
        }
    }

    /// Slot params p0/p1, normalized 0..1, kind-specific:
    /// - delay: p0 = time 20 ms..1 s, p1 = feedback; ping-pong on, mix 1.0
    /// - reverb: p0 = room size, p1 = damping; mix 1.0
    /// - dist:   p0 = drive 1..10, p1 = mix
    /// - chorus: p0 = rate, p1 = depth; mix 1.0
    fn set_param(&mut self, which: u8, v: f32) {
        match self {
            FxSlot::Delay(d) => match which {
                    0 => d.set_delay_time_slewed(0.02 + v * 0.98),
                    _ => d.set_feedback_slewed(v),
                },
            FxSlot::Reverb(r) => match which {
                    0 => r.set_room_size(v),
                    _ => r.set_damping(v),
                },
            FxSlot::Dist(d) => match which {
                    0 => d.set_drive(1.0 + v * 9.0),
                    _ => d.set_mix(v),
                },
            FxSlot::Chorus(c) => match which {
                    0 => c.set_rate_slewed(0.05 + v * 4.95),
                    _ => c.set_depth_slewed(v),
                },
            FxSlot::Off => {}
        }
    }
}

pub struct SendFx {
    sr: SampleRate,
    slots: [FxSlot; 3],
    /// Last normalized p0/p1 written per slot — the effects themselves
    /// don't expose their tunings, so the UI mirror and kit blob read
    /// this shadow instead.
    params: [[f32; 2]; 3],
}

impl SendFx {
    pub fn new(sample_rate: SampleRate) -> Self {
        Self {
            sr: sample_rate,
            slots: [FxSlot::Off, FxSlot::Off, FxSlot::Off],
            params: [[0.5; 2]; 3],
        }
    }

    /// Rebuild a slot with a new effect kind. Params reset to usable
    /// defaults (slot starts at the "subtractive-like" taste settings).
    pub fn set_kind(&mut self, slot: usize, kind: FxKind) {
        if slot >= 3 {
            return;
        }
        let mut d = Delay::new(self.sr);
        d.set_param_slew(true);
        d.set_ping_pong(true);
        d.set_mods(0.28, 0.35, 1.0);
        let mut r = Reverb::new(self.sr);
        r.set_room_size(0.6);
        r.set_damping(0.5);
        r.set_mix(1.0);
        let mut t = Distortion::new();
        t.set_type(DistortionType::Tube);
        t.set_drive(2.5);
        t.set_mix(1.0);
        let mut c = Chorus::new(self.sr);
        c.set_param_slew(true);
        c.set_mods(0.8, 0.4, 1.0);
        t.set_type(match kind {
            FxKind::Fuzz => DistortionType::Fuzz,
            FxKind::Crush => DistortionType::Bitcrush,
            FxKind::Fold => DistortionType::Fold,
            _ => DistortionType::Tube,
        });
        self.slots[slot] = match kind {
            FxKind::Off => FxSlot::Off,
            FxKind::Delay => FxSlot::Delay(d),
            FxKind::Reverb => FxSlot::Reverb(r),
            FxKind::Distortion | FxKind::Fuzz | FxKind::Crush | FxKind::Fold => {
                FxSlot::Dist(t)
            }
            FxKind::Chorus => FxSlot::Chorus(c),
        };
        // Shadow = the normalized p0/p1 that reproduces the defaults set above.
        self.params[slot] = match kind {
            FxKind::Delay => [(0.28 - 0.02) / 0.98, 0.35],
            FxKind::Reverb => [0.6, 0.5],
            FxKind::Distortion | FxKind::Fuzz | FxKind::Crush | FxKind::Fold => {
                [(2.5 - 1.0) / 9.0, 1.0]
            }
            FxKind::Chorus => [(0.8 - 0.05) / 4.95, 0.4],
            FxKind::Off => [0.5; 2],
        };
    }

    pub fn kind(&self, slot: usize) -> FxKind {
        match self.slots.get(slot) {
            Some(FxSlot::Delay(_)) => FxKind::Delay,
            Some(FxSlot::Reverb(_)) => FxKind::Reverb,
            Some(FxSlot::Dist(d)) => match d.dtype() {
                DistortionType::Fuzz => FxKind::Fuzz,
                DistortionType::Bitcrush => FxKind::Crush,
                DistortionType::Fold => FxKind::Fold,
                DistortionType::Tube => FxKind::Distortion,
            },
            Some(FxSlot::Chorus(_)) => FxKind::Chorus,
            _ => FxKind::Off,
        }
    }

    pub fn set_param(&mut self, slot: usize, which: u8, v: f32) {
        if let Some(s) = self.slots.get_mut(slot) {
            s.set_param(which, v);
            if let Some(p) = self.params.get_mut(slot).and_then(|p| p.get_mut(which as usize)) {
                *p = v;
            }
        }
    }

    /// Last normalized p0/p1 written to a slot (or its kind defaults).
    pub fn param(&self, slot: usize, which: u8) -> f32 {
        self.params
            .get(slot)
            .and_then(|p| p.get(which as usize))
            .copied()
            .unwrap_or(0.0)
    }

    /// Run the send bus through the (up to) three serial slots.
    pub fn process_block(&mut self, buf: &mut [StereoSample]) {
        for s in buf.iter_mut() {
            for slot in self.slots.iter_mut() {
                *s = slot.process(*s);
            }
        }
    }
}
