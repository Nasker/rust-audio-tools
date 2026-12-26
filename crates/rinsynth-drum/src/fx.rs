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

/// Electribe-style FX routing: each part's send feeds one slot's input and
/// the slots can run in parallel to master or chained upstream→downstream.
/// `Serial` is the legacy single-bus behavior (all sends → 1 → 2 → 3).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum FxChain {
    /// 1→2→3 serial (default — same sound as before routing existed).
    Serial = 0,
    /// Each slot straight to master (ESX "rP").
    Parallel = 1,
    /// Slot 1's wet output feeds slot 2's input; slot 3 parallel.
    Chain12 = 2,
    /// Slot 2's wet output feeds slot 3's input; slot 1 parallel.
    Chain23 = 3,
}

impl FxChain {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => FxChain::Parallel,
            2 => FxChain::Chain12,
            3 => FxChain::Chain23,
            _ => FxChain::Serial,
        }
    }

    /// `links[s]` — slot s's wet output is summed into slot s+1's input.
    fn links(&self) -> [bool; 2] {
        match self {
            FxChain::Serial => [true, true],
            FxChain::Parallel => [false, false],
            FxChain::Chain12 => [true, false],
            FxChain::Chain23 => [false, true],
        }
    }

    /// Which slot buses reach the master bus (a chained-upstream bus was
    /// already consumed into its downstream neighbor).
    pub fn terminals(&self) -> [bool; 3] {
        match self {
            FxChain::Serial => [false, false, true],
            FxChain::Parallel => [true, true, true],
            FxChain::Chain12 => [false, true, true],
            FxChain::Chain23 => [true, false, true],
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
                _ => c.set_depth_slewed(10.0 * v),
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
    /// Per-slot tempo sync — only meaningful for `FxKind::Delay`: while
    /// on, its time knob selects a beat division instead of a free sweep.
    sync: [bool; 3],
    /// Tempo the synced delay divisions resolve against (UI BPM or the
    /// tracked external MIDI clock).
    bpm: f32,
    tail_active: [bool; 3],
    silent_blocks: [u16; 3],
}

/// Beat-division table for a tempo-synced delay's p0 (normalized 0..1):
/// 1/16, dotted 1/16, 1/8, dotted 1/8, 1/4, dotted 1/4, 1/2, dotted 1/2, 1 bar.
const SYNC_BEATS: [f32; 9] = [0.25, 0.375, 0.5, 0.75, 1.0, 1.5, 2.0, 3.0, 4.0];

fn beats_for(v: f32) -> f32 {
    SYNC_BEATS[(v.clamp(0.0, 1.0) * (SYNC_BEATS.len() - 1) as f32 + 0.5) as usize]
}

impl SendFx {
    pub fn new(sample_rate: SampleRate) -> Self {
        Self {
            sr: sample_rate,
            slots: [FxSlot::Off, FxSlot::Off, FxSlot::Off],
            params: [[0.5; 2]; 3],
            sync: [false; 3],
            bpm: 120.0,
            tail_active: [false; 3],
            silent_blocks: [0; 3],
        }
    }

    /// Rebuild a slot with a new effect kind. Params reset to usable
    /// defaults (slot starts at the "subtractive-like" taste settings).
    pub fn set_kind(&mut self, slot: usize, kind: FxKind) {
        if slot >= 3 {
            return;
        }
        self.slots[slot] = match kind {
            FxKind::Off => FxSlot::Off,
            FxKind::Delay => {
                let mut d = Delay::new(self.sr);
                d.set_ping_pong(true);
                d.set_delay_time(0.28);
                d.set_feedback(0.35);
                d.set_mix(1.0);
                d.set_param_slew(true);
                FxSlot::Delay(d)
            }
            FxKind::Reverb => {
                let mut r = Reverb::new(self.sr);
                r.set_room_size(0.6);
                r.set_damping(0.5);
                r.set_mix(1.0);
                FxSlot::Reverb(r)
            }
            FxKind::Distortion | FxKind::Fuzz | FxKind::Crush | FxKind::Fold => {
                let mut t = Distortion::new();
                t.set_type(match kind {
                    FxKind::Fuzz => DistortionType::Fuzz,
                    FxKind::Crush => DistortionType::Bitcrush,
                    FxKind::Fold => DistortionType::Fold,
                    _ => DistortionType::Tube,
                });
                t.set_drive(2.5);
                t.set_mix(1.0);
                FxSlot::Dist(t)
            }
            FxKind::Chorus => {
                let mut c = Chorus::new(self.sr);
                c.set_rate(0.8);
                c.set_depth(4.0);
                c.set_mix(1.0);
                c.set_param_slew(true);
                FxSlot::Chorus(c)
            }
        };
        if self.slots.iter().all(|s| matches!(s, FxSlot::Off)) {
            self.tail_active = [false; 3];
            self.silent_blocks = [0; 3];
        }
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
        // A sync flag surviving a kind change applies to the fresh slot.
        if self.sync[slot] {
            if let FxSlot::Delay(d) = &mut self.slots[slot] {
                d.set_bpm(self.bpm);
                d.set_tempo_sync(true, beats_for(self.params[slot][0]));
            }
        }
    }

    /// Tempo synced FX resolve against — UI BPM or tracked MIDI clock.
    pub fn set_bpm(&mut self, bpm: f32) {
        if !bpm.is_finite() {
            return;
        }
        self.bpm = bpm.clamp(20.0, 300.0);
        for slot in &mut self.slots {
            if let FxSlot::Delay(d) = slot {
                d.set_bpm(self.bpm);
            }
        }
    }

    /// Per-slot tempo sync. For `Delay` slots the time knob (p0) selects a
    /// beat division; turning it off restores the free 20 ms–1 s mapping.
    pub fn set_sync(&mut self, slot: usize, on: bool) {
        if slot >= 3 {
            return;
        }
        self.sync[slot] = on;
        if let FxSlot::Delay(d) = &mut self.slots[slot] {
            d.set_bpm(self.bpm);
            d.set_tempo_sync(on, beats_for(self.params[slot][0]));
            if !on {
                d.set_delay_time_slewed(0.02 + self.params[slot][0] * 0.98);
            }
        }
    }

    pub fn sync(&self, slot: usize) -> bool {
        self.sync.get(slot).copied().unwrap_or(false)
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
        if slot >= 3 || !v.is_finite() {
            return;
        }
        if let Some(p) = self.params.get_mut(slot).and_then(|p| p.get_mut(which as usize)) {
            *p = v;
        }
        // A tempo-synced delay maps its time knob to a beat division.
        let synced = which == 0 && self.sync[slot];
        match &mut self.slots[slot] {
            FxSlot::Delay(d) if synced => d.set_tempo_sync(true, beats_for(v)),
            s => s.set_param(which, v),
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

    /// Run the three per-slot send buses through their slots under the
    /// routing `chain`. Each part's send lands on the bus its `fxdst`
    /// selected; a chained slot's wet output is summed into the next
    /// slot's input before that slot runs. Buses left unprocessed carry
    /// silence (a skipped slot never leaks dry send downstream or to the
    /// master).
    #[cfg_attr(target_os = "espidf", link_section = ".iram1.text")]
    pub fn process_buses(&mut self, buses: &mut [&mut [StereoSample]; 3], chain: FxChain) {
        if buses[0].is_empty() {
            return;
        }
        let links = chain.links();
        for s in 0..3 {
            // Upstream wet was already summed into this bus by the
            // previous hop, so chained tails keep downstream slots alive.
            let input_active =
                buses[s].iter().any(|x| x.left.abs().max(x.right.abs()) > 1e-6);
            if input_active {
                self.tail_active[s] = true;
                self.silent_blocks[s] = 0;
            }
            if self.tail_active[s] {
                match &mut self.slots[s] {
                    FxSlot::Delay(d) => d.process_block(buses[s]),
                    FxSlot::Chorus(c) => c.process_block(buses[s]),
                    FxSlot::Reverb(r) => r.process_block(buses[s]),
                    FxSlot::Dist(d) => {
                        for x in buses[s].iter_mut() {
                            *x = d.process_stereo(*x);
                        }
                    }
                    // Off passes the bus through untouched — mid-chain dry
                    // send still reaches the downstream slot (and master).
                    FxSlot::Off => {}
                }
                if !input_active {
                    if buses[s].iter().any(|x| x.left.abs().max(x.right.abs()) >= 1e-5) {
                        self.silent_blocks[s] = 0;
                    } else {
                        self.silent_blocks[s] = self.silent_blocks[s].saturating_add(1);
                        if self.silent_blocks[s] >= 700 {
                            self.tail_active[s] = false;
                            self.silent_blocks[s] = 0;
                        }
                    }
                }
            } else {
                buses[s].fill(StereoSample::ZERO);
            }
            if s < 2 && links[s] {
                let (up, down) = buses.split_at_mut(s + 1);
                for (d, u) in down[0].iter_mut().zip(up[s].iter()) {
                    d.left += u.left;
                    d.right += u.right;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_injects_upstream_wet_into_next_bus() {
        // Injection plumbing, no FX involved: all-Off serial passes the
        // send down every link so the hit lands on all three buses.
        let mut fx = SendFx::new(44100);
        let mut b0 = [StereoSample::ZERO; 128];
        let mut b1 = [StereoSample::ZERO; 128];
        let mut b2 = [StereoSample::ZERO; 128];
        b0[0] = StereoSample::new(0.5, 0.5);
        fx.process_buses(&mut [&mut b0, &mut b1, &mut b2], FxChain::Serial);
        assert_eq!(b1[0].left, 0.5, "slot0→slot1 injection missing");
        assert_eq!(b2[0].left, 0.5, "slot1→slot2 injection missing");

        // Same hop with a real FX: the hit chained into a slot-1 delay
        // must surface as a repeat on the terminal bus. A burst, not a
        // lone sample — the slewing tap's 2× read stride can step over
        // a single-sample hit mid-glide.
        let mut fx = SendFx::new(44100);
        fx.set_kind(1, FxKind::Delay);
        fx.set_param(1, 0, 0.0); // shortest tap
        fx.set_param(1, 1, 0.0); // no feedback — one repeat
        let mut b0 = [StereoSample::ZERO; 128];
        let mut b1 = [StereoSample::ZERO; 128];
        let mut b2 = [StereoSample::ZERO; 128];
        for s in &mut b0[..96] {
            *s = StereoSample::new(0.5, 0.5);
        }
        let mut echoed = false;
        for _ in 0..64 {
            fx.process_buses(&mut [&mut b0, &mut b1, &mut b2], FxChain::Serial);
            if b2.iter().any(|s| s.left.abs().max(s.right.abs()) > 0.01) {
                echoed = true;
            }
            b0.fill(StereoSample::ZERO);
            b1.fill(StereoSample::ZERO);
            b2.fill(StereoSample::ZERO);
        }
        assert!(echoed, "chained send never reached the delay's output");
    }
}
