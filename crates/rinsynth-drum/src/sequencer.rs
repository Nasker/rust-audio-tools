//! Internal step sequencer. The clock lives here, sample-accurate: the
//! engine asks for the distance to the next step boundary, renders up to
//! it, fires the step's voices, and repeats — triggers land on their exact
//! sample, not the block edge.
//!
//! Two clock sources: internal BPM (free) or external MIDI clock at
//! 24 PPQN (six pulses per 16th step). Swing pushes odd steps late.

use crate::PART_COUNT;

pub const STEPS: usize = 16;
pub const PATTERN_COUNT: usize = 8;

/// One pattern: a velocity per part per step. 0 = rest.
#[derive(Clone)]
pub struct Pattern {
    pub steps: [[u8; STEPS]; PART_COUNT],
}

impl Pattern {
    pub fn empty() -> Self {
        Self {
            steps: [[0; STEPS]; PART_COUNT],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Transport {
    Stop,
    Start,
    Continue,
}

/// A step's worth of triggers — up to one hit per part.
pub struct StepFires {
    pub hits: [(usize, u8); PART_COUNT],
    pub count: usize,
    pub step: usize,
}

pub struct Sequencer {
    pub patterns: [Pattern; PATTERN_COUNT],
    pub pattern_idx: usize,
    mute_mask: u16,
    bpm: f32,
    /// 0..0.75 — fraction of a step by which odd steps are delayed.
    swing: f32,
    playing: bool,
    step: usize,
    sample_rate: f32,
    /// Internal clock: fractional samples until the next step boundary.
    next_in: f32,
    /// External clock: 24 PPQN pulse counter.
    ext_sync: bool,
    pulses_left: u8,
    /// A step boundary owed to the render loop (set by Start/Continue).
    pending_fire: bool,
}

impl Sequencer {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            patterns: std::array::from_fn(|_| Pattern::empty()),
            pattern_idx: 0,
            mute_mask: 0,
            bpm: 120.0,
            swing: 0.0,
            playing: false,
            step: 0,
            sample_rate: sample_rate as f32,
            next_in: 0.0,
            ext_sync: false,
            pulses_left: 0,
            pending_fire: false,
        }
    }

    pub fn bpm(&self) -> f32 {
        self.bpm
    }

    pub fn set_bpm(&mut self, bpm: f32) {
        if !bpm.is_finite() {
            return;
        }
        self.bpm = bpm.clamp(30.0, 300.0);
    }

    pub fn swing(&self) -> f32 {
        self.swing
    }

    pub fn set_swing(&mut self, s: f32) {
        if !s.is_finite() {
            return;
        }
        self.swing = s.clamp(0.0, 0.75);
    }

    pub fn playing(&self) -> bool {
        self.playing
    }

    /// True while step timing follows incoming MIDI clock pulses (24 PPQN)
    /// rather than the internal BPM clock.
    pub fn ext_sync(&self) -> bool {
        self.ext_sync
    }

    /// The clock source vanished without a Stop byte (cable pulled, master
    /// clock muted): fall back to the internal clock at the last tracked
    /// BPM instead of freezing mid-gap. Rearms on the next pulse.
    pub fn external_clock_lost(&mut self) {
        self.ext_sync = false;
        self.pending_fire = false;
        if self.playing {
            self.next_in = self.next_in.min(0.0);
        }
    }

    pub fn step(&self) -> usize {
        self.step
    }

    pub fn is_muted(&self, part: usize) -> bool {
        part < PART_COUNT && self.mute_mask & (1 << part) != 0
    }

    pub fn set_muted(&mut self, part: usize, muted: bool) {
        if part < PART_COUNT {
            let bit = 1 << part;
            if muted {
                self.mute_mask |= bit;
            } else {
                self.mute_mask &= !bit;
            }
        }
    }

    pub fn mute_mask(&self) -> u16 {
        self.mute_mask
    }

    pub fn set_mute_mask(&mut self, mask: u16) {
        self.mute_mask = mask & ((1 << PART_COUNT) - 1);
    }

    /// External MIDI clock (24 PPQN). Each pulse counts down toward the
    /// next step boundary; when it hits zero the boundary fires on the
    /// next `advance` call (sample 0 of the current block segment).
    pub fn midi_clock(&mut self) {
        self.ext_sync = true;
        if !self.playing {
            return;
        }
        self.pulses_left = self.pulses_left.saturating_sub(1);
    }

    pub fn transport(&mut self, t: Transport) {
        match t {
            Transport::Stop => {
                self.playing = false;
                self.step = 0;
                self.pending_fire = false;
            }
            Transport::Start => {
                self.playing = true;
                self.step = 0;
                self.next_in = 0.0;
                self.ext_sync = false;
                self.pending_fire = true;
                self.pulses_left = 0;
            }
            Transport::Continue => {
                self.playing = true;
                // Under external sync the *next* pulse resumes the pattern
                // — firing here would double-hit step 0 out of phase.
                self.pending_fire = !self.ext_sync;
            }
        }
    }

    pub fn set_step(&mut self, part: usize, step: usize, vel: u8) {
        if part < PART_COUNT && step < STEPS {
            self.patterns[self.pattern_idx].steps[part][step] = vel;
        }
    }

    pub fn step_vel(&self, part: usize, step: usize) -> u8 {
        self.patterns[self.pattern_idx].steps[part][step]
    }

    pub fn clear_pattern(&mut self) {
        self.patterns[self.pattern_idx] = Pattern::empty();
    }

    /// Pulses in the gap *after* `step`: even steps take 6+s (odd step
    /// lands late), odd steps take 6-s — each pair still sums to 12.
    fn gap_pulses(&self, step: usize) -> u8 {
        let s = (self.swing * 6.0).round() as i8;
        if step % 2 == 0 {
            (6 + s) as u8
        } else {
            (6 - s) as u8
        }
    }

    /// Samples until the next step boundary (internal clock only). Returns
    /// `None` when the sequencer can't fire within `within` samples.
    pub fn next_event_in(&self, within: usize) -> Option<usize> {
        if !self.playing {
            return None;
        }
        if self.ext_sync {
            // External timing arrives via midi_clock(); fire on the next
            // block boundary once the pulses ran out (or at transport).
            return (self.pending_fire || self.pulses_left == 0).then_some(0);
        }
        let at = self.next_in.ceil() as usize;
        (at < within).then_some(at)
    }

    /// Call when the engine has rendered `n` samples; returns the pending
    /// step fires once the boundary is reached.
    pub fn advance(&mut self, n: usize) -> Option<StepFires> {
        if !self.playing {
            return None;
        }
        if !self.ext_sync {
            self.next_in -= n as f32;
            if self.next_in > 0.0 {
                return None;
            }
            // Schedule the following step; gap after `self.step` decides it.
            let step_samps = self.sample_rate * 60.0 / (self.bpm * 4.0);
            let len = if self.step % 2 == 0 {
                step_samps * (1.0 + self.swing)
            } else {
                step_samps * (1.0 - self.swing)
            };
            self.next_in += len;
        } else {
            if !self.pending_fire && self.pulses_left > 0 {
                return None;
            }
            self.pulses_left = self.gap_pulses(self.step);
        }
        self.pending_fire = false;

        let cur = self.step;
        self.step = (self.step + 1) % STEPS;
        let pat = &self.patterns[self.pattern_idx];
        let mut hits = [(0usize, 0u8); PART_COUNT];
        let mut count = 0;
        for (i, row) in pat.steps.iter().enumerate() {
            if self.is_muted(i) {
                continue;
            }
            let v = row[cur];
            if v > 0 {
                hits[count] = (i, v);
                count += 1;
            }
        }
        Some(StepFires {
            hits,
            count,
            step: cur,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequencer_mute_preserves_steps_and_unmuting_resumes_hits() {
        let mut seq = Sequencer::new(44100);
        assert_eq!(seq.mute_mask(), 0);
        seq.set_step(0, 0, 90);
        seq.set_step(1, 0, 127);
        seq.set_muted(1, true);
        seq.transport(Transport::Start);
        let fires = seq.advance(0).unwrap();
        assert_eq!(&fires.hits[..fires.count], &[(0, 90)]);
        assert_eq!(seq.step_vel(1, 0), 127);

        seq.set_muted(1, false);
        seq.transport(Transport::Start);
        let fires = seq.advance(0).unwrap();
        assert_eq!(&fires.hits[..fires.count], &[(0, 90), (1, 127)]);
    }

    #[test]
    fn mute_mask_ignores_bits_outside_the_part_count() {
        let mut seq = Sequencer::new(44100);
        seq.set_mute_mask(u16::MAX);
        assert_eq!(seq.mute_mask(), (1 << PART_COUNT) - 1);
        seq.set_muted(PART_COUNT, false);
        assert!(seq.is_muted(PART_COUNT - 1));
        assert!(!seq.is_muted(PART_COUNT));
        assert_eq!(seq.mute_mask(), (1 << PART_COUNT) - 1);
    }
}
