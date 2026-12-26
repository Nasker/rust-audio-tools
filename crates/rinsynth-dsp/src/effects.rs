//! Audio effects: Delay, Reverb, Chorus


use std::f32::consts::TAU;

use rinsynth_model::types::{Sample, SampleRate, StereoSample};

use crate::oscillator::sine_lut;

// Schema type lives in the portable model crate; re-exported so
// `crate::effects::DistortionType` keeps resolving.
pub use rinsynth_model::effects::DistortionType;

/// Trait for audio effects (mono)
pub trait Effect: Send {
    /// Process a single sample
    fn process(&mut self, input: Sample) -> Sample;

    /// Set the sample rate (call when sample rate changes)
    fn set_sample_rate(&mut self, sample_rate: SampleRate);

    /// Reset internal state (clear buffers)
    fn reset(&mut self);
}

/// Trait for stereo audio effects
pub trait StereoEffect: Send {
    /// Process a stereo sample
    fn process_stereo(&mut self, input: StereoSample) -> StereoSample;

    /// Set the sample rate
    fn set_sample_rate(&mut self, sample_rate: SampleRate);

    /// Reset internal state
    fn reset(&mut self);
}

// ============================================================================
// DELAY
// ============================================================================

/// Simple power-of-two delay line buffer for branchless bitmask indexing.
/// Storage is scaled i16 (Stage 3, FIXEDPOINT_PLAN.md): halves the PSRAM
/// footprint and dirty-line writeback traffic of the big ping-pong lines
/// vs f32. Scale 1/8 gives ±8.0 headroom — ping-pong feedback sums can
/// exceed unity on hot transients but stay ≪8 in music; worst case is a
/// saturated repeat, never a clipped dry path. ~12-bit effective precision
/// (−72 dB floor) sits under the decaying echo noise floor.
const DL_SCALE: f32 = 4096.0;
const DL_UNSCALE: f32 = 1.0 / DL_SCALE;

/// Anti-zipper slewing (opt-in via `set_param_slew` + the `*_slewed`
/// setters on `Delay`/`Chorus`):
///
/// * Delay read offset: max drift of ±1 sample per output sample — a
///   50 ms delay-time change glides for ~50 ms (tape-deck style), and
///   fractional offsets are read with interpolation so the moving tap
///   never clicks.
/// * Coefficient params (feedback/mix/chorus rate/depth/mix): full
///   0..1-range travel in ~`FX_PARAM_SLEW_SECS` seconds.
const DELAY_TIME_SLEW: f32 = 1.0;
const FX_PARAM_SLEW_SECS: f32 = 0.030;

struct DelayLine {
    buffer: Vec<i16>,
    mask: usize,
    write_pos: usize,
}

impl DelayLine {
    fn new(max_delay_seconds: f32, sample_rate: SampleRate) -> Self {
        let min_size = (max_delay_seconds * sample_rate as f32) as usize + 2;
        let size = min_size.next_power_of_two();
        Self {
            buffer: vec![0; size],
            mask: size - 1,
            write_pos: 0,
        }
    }

    #[inline(always)]
    fn write(&mut self, sample: Sample) {
        self.buffer[self.write_pos] =
            (sample * DL_SCALE).clamp(-32768.0, 32767.0) as i16;
        self.write_pos = (self.write_pos + 1) & self.mask;
    }

    #[inline(always)]
    fn read(&self, delay_samples: usize) -> Sample {
        self.buffer[self.write_pos.wrapping_sub(delay_samples) & self.mask] as f32 * DL_UNSCALE
    }

    #[inline(always)]
    fn read_interpolated(&self, delay_samples: f32) -> Sample {
        let delay_int = delay_samples as usize;
        let frac = delay_samples - delay_int as f32;
        let i0 = self.write_pos.wrapping_sub(delay_int) & self.mask;
        let i1 = i0.wrapping_sub(1) & self.mask;
        let s1 = self.buffer[i0] as f32;
        let s2 = self.buffer[i1] as f32;
        (s1 + frac * (s2 - s1)) * DL_UNSCALE
    }

    #[inline(always)]
    fn read_fixed<const INTERPOLATE: bool>(&self, delay_int: usize, frac: f32) -> Sample {
        let i0 = self.write_pos.wrapping_sub(delay_int) & self.mask;
        // SAFETY: the mask bounds both indices to the power-of-two buffer.
        let s1 = unsafe { *self.buffer.get_unchecked(i0) } as f32;
        if INTERPOLATE {
            let i1 = i0.wrapping_sub(1) & self.mask;
            let s2 = unsafe { *self.buffer.get_unchecked(i1) } as f32;
            (s1 + frac * (s2 - s1)) * DL_UNSCALE
        } else {
            s1 * DL_UNSCALE
        }
    }

    fn clear(&mut self) {
        self.buffer.fill(0);
        self.write_pos = 0;
    }
}

/// Stereo ping-pong delay effect
pub struct Delay {
    delay_line_l: DelayLine,
    delay_line_r: DelayLine,
    delay_time: f32, // Delay time in seconds (0.0 - 2.0)
    feedback: f32,   // Feedback amount (0.0 - 0.95)
    mix: f32,        // Dry/wet mix (0.0 = dry, 1.0 = wet)
    ping_pong: bool, // Enable ping-pong mode
    // Tempo sync: when on, delay_time = beats * 60/bpm
    tempo_sync: bool,
    sync_beats: f32,
    bpm: f32,
    sample_rate: SampleRate,
    // Modulation offsets from the routing matrix (added on top of the
    // base values each sample; not user-facing state)
    time_mod: f32,
    feedback_mod: f32,
    mix_mod: f32,
    // Anti-zipper state (see DELAY_TIME_SLEW/FX_PARAM_SLEW_SECS). With
    // `param_slew` off these are unused and the process paths take the
    // original instant-apply branch — bit-identical to before. With it
    // on, `*_slewed` setters move only the targets and the applied
    // values creep toward them per sample.
    param_slew: bool,
    delay_samples_eff: f32,
    feedback_eff: f32,
    mix_eff: f32,
    /// Per-sample coefficient slew step: fraction of full range per
    /// sample for a ~FX_PARAM_SLEW_SECS-second ramp.
    slew_step: f32,
}

impl Delay {
    pub fn new(sample_rate: SampleRate) -> Self {
        Self {
            delay_line_l: DelayLine::new(2.0, sample_rate),
            delay_line_r: DelayLine::new(2.0, sample_rate),
            delay_time: 0.3,
            feedback: 0.4,
            mix: 0.3,
            ping_pong: true, // Ping-pong on by default for stereo goodness
            tempo_sync: false,
            sync_beats: 1.0,
            bpm: 120.0,
            sample_rate,
            time_mod: 0.0,
            feedback_mod: 0.0,
            mix_mod: 0.0,
            param_slew: false,
            delay_samples_eff: (0.3 * sample_rate as f32).max(1.0),
            feedback_eff: 0.4,
            mix_eff: 0.3,
            slew_step: 1.0 / (FX_PARAM_SLEW_SECS * sample_rate as f32),
        }
    }

    /// Opt in/out of anti-zipper parameter slewing. When enabled the
    /// `set_*_slewed` variants move the applied values smoothly toward
    /// the new target and the delay tap is read with interpolation;
    /// the plain setters still snap. When disabled (default) behavior
    /// is identical to the original instant-apply effect and the
    /// `*_slewed` setters degrade to the plain ones.
    pub fn set_param_slew(&mut self, enabled: bool) {
        self.param_slew = enabled;
        // Snap the applied values so enabling mid-stream never jumps.
        self.delay_samples_eff =
            (self.delay_time * self.sample_rate as f32).max(1.0);
        self.feedback_eff = self.feedback;
        self.mix_eff = self.mix;
    }

    /// Set modulation offsets applied on top of the base parameters.
    /// `time` is additive seconds; `feedback`/`mix` are additive 0..1.
    pub fn set_mods(&mut self, time: f32, feedback: f32, mix: f32) {
        self.time_mod = time;
        self.feedback_mod = feedback;
        self.mix_mod = mix;
    }

    pub fn set_delay_time(&mut self, time: f32) {
        self.delay_time = time.clamp(0.001, 2.0);
        // Keep the applied value in sync for a later set_param_slew(true).
        self.delay_samples_eff =
            (self.delay_time * self.sample_rate as f32).max(1.0);
    }

    /// Anti-zipper variant of `set_delay_time`: with `param_slew` on, the
    /// read offset glides toward the new target (≤ ±`DELAY_TIME_SLEW`
    /// samples per output sample) instead of jumping. Without
    /// `param_slew` this is identical to `set_delay_time`.
    pub fn set_delay_time_slewed(&mut self, time: f32) {
        if self.param_slew {
            self.delay_time = time.clamp(0.001, 2.0);
        } else {
            self.set_delay_time(time);
        }
    }

    pub fn set_feedback(&mut self, feedback: f32) {
        self.feedback = feedback.clamp(0.0, 0.95);
        self.feedback_eff = self.feedback;
    }

    /// Anti-zipper variant of `set_feedback`: with `param_slew` on, the
    /// applied coefficient slews toward the target over ~30 ms.
    /// Without `param_slew` this is identical to `set_feedback`.
    pub fn set_feedback_slewed(&mut self, feedback: f32) {
        if self.param_slew {
            self.feedback = feedback.clamp(0.0, 0.95);
        } else {
            self.set_feedback(feedback);
        }
    }

    pub fn set_mix(&mut self, mix: f32) {
        self.mix = mix.clamp(0.0, 1.0);
        self.mix_eff = self.mix;
    }

    /// Anti-zipper variant of `set_mix` (see `set_feedback_slewed`).
    pub fn set_mix_slewed(&mut self, mix: f32) {
        if self.param_slew {
            self.mix = mix.clamp(0.0, 1.0);
        } else {
            self.set_mix(mix);
        }
    }

    pub fn set_ping_pong(&mut self, enabled: bool) {
        self.ping_pong = enabled;
    }

    /// Set the tempo in BPM (for tempo-synced delay times).
    pub fn set_bpm(&mut self, bpm: f32) {
        self.bpm = bpm.clamp(20.0, 300.0);
        self.update_synced_time();
    }

    /// Enable/disable tempo sync and set the delay length in beats.
    pub fn set_tempo_sync(&mut self, enabled: bool, beats: f32) {
        self.tempo_sync = enabled;
        self.sync_beats = beats.clamp(0.05, 16.0);
        self.update_synced_time();
    }

    fn update_synced_time(&mut self) {
        if self.tempo_sync {
            self.delay_time = (self.sync_beats * 60.0 / self.bpm).clamp(0.001, 2.0);
        }
    }

    pub fn tempo_sync(&self) -> bool {
        self.tempo_sync
    }
    pub fn sync_beats(&self) -> f32 {
        self.sync_beats
    }

    pub fn delay_time(&self) -> f32 {
        self.delay_time
    }
    pub fn feedback(&self) -> f32 {
        self.feedback
    }
    pub fn mix(&self) -> f32 {
        self.mix
    }
    pub fn ping_pong(&self) -> bool {
        self.ping_pong
    }

    /// Per-sample resolved parameters: (read offset in samples,
    /// feedback, mix). Without `param_slew` this is the original
    /// expression (`delay_samples` may be fractional — callers truncate).
    /// With it, the base params creep toward their targets and the
    /// matrix mods are added post-slew so they stay instantaneous.
    #[inline(always)]
    fn applied(&mut self) -> (f32, f32, f32) {
        if !self.param_slew {
            let eff_time = (self.delay_time + self.time_mod).clamp(0.001, 2.0);
            return (
                (eff_time * self.sample_rate as f32).max(1.0),
                (self.feedback + self.feedback_mod).clamp(0.0, 0.95),
                (self.mix + self.mix_mod).clamp(0.0, 1.0),
            );
        }
        let target_ds =
            (self.delay_time.clamp(0.001, 2.0) * self.sample_rate as f32).max(1.0);
        self.delay_samples_eff +=
            (target_ds - self.delay_samples_eff).clamp(-DELAY_TIME_SLEW, DELAY_TIME_SLEW);
        let fstep = self.slew_step * 0.95; // feedback range is 0..0.95
        self.feedback_eff +=
            (self.feedback - self.feedback_eff).clamp(-fstep, fstep);
        self.mix_eff += (self.mix - self.mix_eff).clamp(-self.slew_step, self.slew_step);
        let ds = (self.delay_samples_eff + self.time_mod * self.sample_rate as f32)
            .clamp(1.0, 2.0 * self.sample_rate as f32);
        let fb = (self.feedback_eff + self.feedback_mod).clamp(0.0, 0.95);
        let mx = (self.mix_eff + self.mix_mod).clamp(0.0, 1.0);
        (ds, fb, mx)
    }

    /// Process stereo with ping-pong
    #[link_section = ".iram1.text"]
    pub fn process_stereo(&mut self, input: StereoSample) -> StereoSample {
        let (ds, eff_feedback, eff_mix) = self.applied();
        let (delayed_l, delayed_r) = if self.param_slew {
            (
                self.delay_line_l.read_interpolated(ds),
                self.delay_line_r.read_interpolated(ds),
            )
        } else {
            (
                self.delay_line_l.read(ds as usize),
                self.delay_line_r.read(ds as usize),
            )
        };

        if self.ping_pong {
            // Ping-pong: L feeds into R, R feeds into L
            self.delay_line_l
                .write(input.left + delayed_r * eff_feedback);
            self.delay_line_r
                .write(input.right + delayed_l * eff_feedback);
        } else {
            // Standard stereo delay
            self.delay_line_l
                .write(input.left + delayed_l * eff_feedback);
            self.delay_line_r
                .write(input.right + delayed_r * eff_feedback);
        }

        StereoSample::new(
            input.left * (1.0 - eff_mix) + delayed_l * eff_mix,
            input.right * (1.0 - eff_mix) + delayed_r * eff_mix,
        )
    }

    /// Block equivalent of `process_stereo` on each sample in order.
    /// Params/mods can't change mid-call, so every loop-invariant is
    /// hoisted; the per-sample math and its order are identical, making
    /// the output bit-identical. Two loops so the ping-pong branch
    /// leaves the inner loop.
    ///
    /// Moving slew targets resolve per sample; settled taps resolve once
    /// per block and only interpolate if their offset is fractional.
    #[link_section = ".iram1.text"]
    pub fn process_block(&mut self, buf: &mut [StereoSample]) {
        if buf.is_empty() {
            return;
        }
        let settled = !self.param_slew || {
            let target_ds = (self.delay_time * self.sample_rate as f32).max(1.0);
            self.delay_samples_eff == target_ds
                && self.feedback_eff == self.feedback
                && self.mix_eff == self.mix
        };
        if !settled {
            for s in buf.iter_mut() {
                let (ds, eff_feedback, eff_mix) = self.applied();
                let delayed_l = self.delay_line_l.read_interpolated(ds);
                let delayed_r = self.delay_line_r.read_interpolated(ds);
                if self.ping_pong {
                    self.delay_line_l.write(s.left + delayed_r * eff_feedback);
                    self.delay_line_r.write(s.right + delayed_l * eff_feedback);
                } else {
                    self.delay_line_l.write(s.left + delayed_l * eff_feedback);
                    self.delay_line_r.write(s.right + delayed_r * eff_feedback);
                }
                *s = StereoSample::new(
                    s.left * (1.0 - eff_mix) + delayed_l * eff_mix,
                    s.right * (1.0 - eff_mix) + delayed_r * eff_mix,
                );
            }
            return;
        }
        let (ds, eff_feedback, eff_mix) = self.applied();
        let delay_int = ds as usize;
        let frac = ds - delay_int as f32;
        match (self.param_slew && frac != 0.0, self.ping_pong) {
            (false, false) => {
                self.process_fixed_tap::<false, false>(buf, delay_int, frac, eff_feedback, eff_mix)
            }
            (false, true) => {
                self.process_fixed_tap::<false, true>(buf, delay_int, frac, eff_feedback, eff_mix)
            }
            (true, false) => {
                self.process_fixed_tap::<true, false>(buf, delay_int, frac, eff_feedback, eff_mix)
            }
            (true, true) => {
                self.process_fixed_tap::<true, true>(buf, delay_int, frac, eff_feedback, eff_mix)
            }
        }
    }

    #[inline(always)]
    fn process_fixed_tap<const INTERPOLATE: bool, const PING_PONG: bool>(
        &mut self,
        buf: &mut [StereoSample],
        delay_int: usize,
        frac: f32,
        eff_feedback: f32,
        eff_mix: f32,
    ) {
        let dry = 1.0 - eff_mix;
        let dl = &mut self.delay_line_l;
        let dr = &mut self.delay_line_r;
        for s in buf.iter_mut() {
            let delayed_l = dl.read_fixed::<INTERPOLATE>(delay_int, frac);
            let delayed_r = dr.read_fixed::<INTERPOLATE>(delay_int, frac);
            let (fb_l, fb_r) = if PING_PONG {
                (delayed_r, delayed_l)
            } else {
                (delayed_l, delayed_r)
            };
            // SAFETY: write_pos starts at zero and is always masked.
            unsafe {
                *dl.buffer.get_unchecked_mut(dl.write_pos) =
                    ((s.left + fb_l * eff_feedback) * DL_SCALE).clamp(-32768.0, 32767.0) as i16;
                *dr.buffer.get_unchecked_mut(dr.write_pos) =
                    ((s.right + fb_r * eff_feedback) * DL_SCALE).clamp(-32768.0, 32767.0) as i16;
            }
            dl.write_pos = (dl.write_pos + 1) & dl.mask;
            dr.write_pos = (dr.write_pos + 1) & dr.mask;
            *s = StereoSample::new(
                s.left * dry + delayed_l * eff_mix,
                s.right * dry + delayed_r * eff_mix,
            );
        }
    }
}

impl Effect for Delay {
    fn process(&mut self, input: Sample) -> Sample {
        let stereo = self.process_stereo(StereoSample::from_mono(input));
        (stereo.left + stereo.right) * 0.5
    }

    fn set_sample_rate(&mut self, sample_rate: SampleRate) {
        self.sample_rate = sample_rate;
        self.delay_line_l = DelayLine::new(2.0, sample_rate);
        self.delay_line_r = DelayLine::new(2.0, sample_rate);
        self.delay_samples_eff =
            (self.delay_time * sample_rate as f32).max(1.0);
        self.slew_step = 1.0 / (FX_PARAM_SLEW_SECS * sample_rate as f32);
    }

    fn reset(&mut self) {
        self.delay_line_l.clear();
        self.delay_line_r.clear();
    }
}

// ============================================================================
// REVERB (Schroeder-style with allpass + comb filters)
// ============================================================================

/// Simple comb filter for reverb
struct CombFilter {
    buffer: Vec<Sample>,
    write_pos: usize,
    feedback: f32,
    damp: f32,
    damp_state: Sample,
}

impl CombFilter {
    fn new(delay_samples: usize, feedback: f32, damp: f32) -> Self {
        Self {
            buffer: vec![0.0; delay_samples],
            write_pos: 0,
            feedback,
            damp,
            damp_state: 0.0,
        }
    }

    #[inline(always)]
    fn process(&mut self, input: Sample) -> Sample {
        let output = self.buffer[self.write_pos];

        // Low-pass filter on feedback (damping)
        self.damp_state = output * (1.0 - self.damp) + self.damp_state * self.damp;

        self.buffer[self.write_pos] = input + self.damp_state * self.feedback;
        self.write_pos += 1;
        if self.write_pos >= self.buffer.len() {
            self.write_pos = 0;
        }

        output
    }

    fn clear(&mut self) {
        self.buffer.fill(0.0);
        self.damp_state = 0.0;
    }
}

/// Allpass filter for reverb diffusion
struct AllpassFilter {
    buffer: Vec<Sample>,
    write_pos: usize,
    feedback: f32,
}

impl AllpassFilter {
    fn new(delay_samples: usize, feedback: f32) -> Self {
        Self {
            buffer: vec![0.0; delay_samples],
            write_pos: 0,
            feedback,
        }
    }

    #[inline(always)]
    fn process(&mut self, input: Sample) -> Sample {
        let delayed = self.buffer[self.write_pos];
        let output = -input + delayed;

        self.buffer[self.write_pos] = input + delayed * self.feedback;
        self.write_pos += 1;
        if self.write_pos >= self.buffer.len() {
            self.write_pos = 0;
        }

        output
    }

    fn clear(&mut self) {
        self.buffer.fill(0.0);
    }
}

/// Stereo Schroeder reverb with different L/R comb filter delays
pub struct Reverb {
    combs_l: Vec<CombFilter>,
    combs_r: Vec<CombFilter>,
    allpasses_l: Vec<AllpassFilter>,
    allpasses_r: Vec<AllpassFilter>,
    room_size: f32, // 0.0 - 1.0
    damping: f32,   // 0.0 - 1.0
    mix: f32,       // Dry/wet mix
    sample_rate: SampleRate,
    mix_mod: f32, // Matrix modulation offset on mix
    half_step: bool,
    wet_l: Sample,
    wet_r: Sample,
}

impl Reverb {
    pub fn new(sample_rate: SampleRate) -> Self {
        let mut reverb = Self {
            combs_l: Vec::new(),
            combs_r: Vec::new(),
            allpasses_l: Vec::new(),
            allpasses_r: Vec::new(),
            room_size: 0.5,
            damping: 0.5,
            mix: 0.3,
            sample_rate,
            mix_mod: 0.0,
            half_step: false,
            wet_l: 0.0,
            wet_r: 0.0,
        };
        reverb.rebuild_filters();
        reverb
    }

    fn rebuild_filters(&mut self) {
        // Comb/allpass tanks run at half rate (22.05 kHz at 44.1 kHz): halving
        // buffer lengths preserves exact delay times and RT60 decay while
        // keeping the total working set (~24 KB) inside ESP32-S3's 32 KB D-cache.
        let scale = (self.sample_rate as f32 / 44100.0) * 0.5;
        let comb_delays_l = [1116, 1188, 1277, 1356];
        let comb_delays_r = [1139, 1211, 1300, 1379]; // Slightly different for stereo
        let allpass_delays_l = [556, 441];
        let allpass_delays_r = [579, 464]; // Slightly different for stereo

        let feedback = 0.84 + self.room_size * 0.12; // 0.84 - 0.96

        self.combs_l = comb_delays_l
            .iter()
            .map(|&d| CombFilter::new(((d as f32 * scale) as usize).max(1), feedback, self.damping))
            .collect();
        self.combs_r = comb_delays_r
            .iter()
            .map(|&d| CombFilter::new(((d as f32 * scale) as usize).max(1), feedback, self.damping))
            .collect();

        self.allpasses_l = allpass_delays_l
            .iter()
            .map(|&d| AllpassFilter::new(((d as f32 * scale) as usize).max(1), 0.5))
            .collect();
        self.allpasses_r = allpass_delays_r
            .iter()
            .map(|&d| AllpassFilter::new(((d as f32 * scale) as usize).max(1), 0.5))
            .collect();
    }

    pub fn set_room_size(&mut self, size: f32) {
        self.room_size = size.clamp(0.0, 1.0);
        // Update comb filter feedback
        let feedback = 0.84 + self.room_size * 0.12;
        for comb in &mut self.combs_l {
            comb.feedback = feedback;
        }
        for comb in &mut self.combs_r {
            comb.feedback = feedback;
        }
    }

    pub fn set_damping(&mut self, damping: f32) {
        self.damping = damping.clamp(0.0, 1.0);
        for comb in &mut self.combs_l {
            comb.damp = self.damping;
        }
        for comb in &mut self.combs_r {
            comb.damp = self.damping;
        }
    }

    pub fn set_mix(&mut self, mix: f32) {
        self.mix = mix.clamp(0.0, 1.0);
    }

    /// Set the matrix modulation offset on the dry/wet mix.
    pub fn set_mix_mod(&mut self, offset: f32) {
        self.mix_mod = offset;
    }

    pub fn room_size(&self) -> f32 {
        self.room_size
    }
    pub fn damping(&self) -> f32 {
        self.damping
    }
    pub fn mix(&self) -> f32 {
        self.mix
    }

    /// Process stereo reverb
    #[link_section = ".iram1.text"]
    pub fn process_stereo(&mut self, input: StereoSample) -> StereoSample {
        self.half_step = !self.half_step;
        if self.half_step {
            // Sum of parallel comb filters (separate L/R)
            let mut comb_sum_l: Sample = 0.0;
            let mut comb_sum_r: Sample = 0.0;
            for comb in &mut self.combs_l {
                comb_sum_l += comb.process(input.left);
            }
            for comb in &mut self.combs_r {
                comb_sum_r += comb.process(input.right);
            }
            comb_sum_l *= 0.25;
            comb_sum_r *= 0.25;

            // Series allpass filters for diffusion
            let mut output_l = comb_sum_l;
            let mut output_r = comb_sum_r;
            for allpass in &mut self.allpasses_l {
                output_l = allpass.process(output_l);
            }
            for allpass in &mut self.allpasses_r {
                output_r = allpass.process(output_r);
            }
            self.wet_l = output_l;
            self.wet_r = output_r;
        }

        // Mix dry and wet
        let eff_mix = (self.mix + self.mix_mod).clamp(0.0, 1.0);
        StereoSample::new(
            input.left * (1.0 - eff_mix) + self.wet_l * eff_mix,
            input.right * (1.0 - eff_mix) + self.wet_r * eff_mix,
        )
    }

    /// Process each half-rate tank filter across a whole chunk before
    /// moving to the next, keeping the active delay line in cache.
    #[link_section = ".iram1.text"]
    pub fn process_block(&mut self, buf: &mut [StereoSample]) {
        const CHUNK: usize = 128;
        const HALF: usize = CHUNK / 2;
        let mut in_l = [0.0; HALF];
        let mut in_r = [0.0; HALF];
        let mut acc_l = [0.0; HALF];
        let mut acc_r = [0.0; HALF];
        let eff_mix = (self.mix + self.mix_mod).clamp(0.0, 1.0);
        let dry = 1.0 - eff_mix;

        for chunk in buf.chunks_mut(CHUNK) {
            // If the tank updated on the previous sample, this first
            // sample reuses its wet value rather than feeding the tank.
            let mut n_half = 0;
            for s in chunk.iter().skip(usize::from(self.half_step)).step_by(2) {
                in_l[n_half] = s.left;
                in_r[n_half] = s.right;
                n_half += 1;
            }
            let acc_l = &mut acc_l[..n_half];
            let acc_r = &mut acc_r[..n_half];
            acc_l.fill(0.0);
            acc_r.fill(0.0);
            for comb in &mut self.combs_l {
                for (acc, &input) in acc_l.iter_mut().zip(&in_l) {
                    *acc += comb.process(input);
                }
            }
            for comb in &mut self.combs_r {
                for (acc, &input) in acc_r.iter_mut().zip(&in_r) {
                    *acc += comb.process(input);
                }
            }
            for (l, r) in acc_l.iter_mut().zip(acc_r.iter_mut()) {
                *l *= 0.25;
                *r *= 0.25;
            }
            for ap in &mut self.allpasses_l {
                for acc in acc_l.iter_mut() {
                    *acc = ap.process(*acc);
                }
            }
            for ap in &mut self.allpasses_r {
                for acc in acc_r.iter_mut() {
                    *acc = ap.process(*acc);
                }
            }

            let mut k = 0;
            for s in chunk.iter_mut() {
                self.half_step = !self.half_step;
                if self.half_step {
                    self.wet_l = acc_l[k];
                    self.wet_r = acc_r[k];
                    k += 1;
                }
                *s = StereoSample::new(
                    s.left * dry + self.wet_l * eff_mix,
                    s.right * dry + self.wet_r * eff_mix,
                );
            }
        }
    }
}

impl Effect for Reverb {
    fn process(&mut self, input: Sample) -> Sample {
        let stereo = self.process_stereo(StereoSample::from_mono(input));
        (stereo.left + stereo.right) * 0.5
    }

    fn set_sample_rate(&mut self, sample_rate: SampleRate) {
        self.sample_rate = sample_rate;
        self.rebuild_filters();
    }

    fn reset(&mut self) {
        for comb in &mut self.combs_l {
            comb.clear();
        }
        for comb in &mut self.combs_r {
            comb.clear();
        }
        for allpass in &mut self.allpasses_l {
            allpass.clear();
        }
        for allpass in &mut self.allpasses_r {
            allpass.clear();
        }
    }
}

// ============================================================================
// CHORUS
// ============================================================================

/// Stereo chorus effect with LFO phase offset between L/R
pub struct Chorus {
    delay_line_l: DelayLine,
    delay_line_r: DelayLine,
    lfo_phase: f32,
    rate: f32,          // LFO rate in Hz (0.1 - 5.0)
    depth: f32,         // Modulation depth in ms (0.0 - 10.0)
    mix: f32,           // Dry/wet mix
    stereo_spread: f32, // LFO phase offset for stereo (0.0 - 0.5)
    sample_rate: SampleRate,
    // Matrix modulation offsets: rate_mod is an octave exponent
    // (rate * 4^v), depth_mod is scaled to ±5 ms, mix_mod is additive.
    rate_mod: f32,
    depth_mod: f32,
    mix_mod: f32,
    // Anti-zipper state (see FX_PARAM_SLEW_SECS): with `param_slew` off
    // these shadow the targets and behavior is unchanged; with it on,
    // `set_*_slewed` moves only the target and the applied value creeps.
    param_slew: bool,
    rate_eff: f32,
    depth_eff: f32,
    mix_eff: f32,
    slew_step: f32,
}

impl Chorus {
    pub fn new(sample_rate: SampleRate) -> Self {
        Self {
            delay_line_l: DelayLine::new(0.05, sample_rate), // 50ms max
            delay_line_r: DelayLine::new(0.05, sample_rate),
            lfo_phase: 0.0,
            rate: 1.5,
            depth: 3.0,
            mix: 0.5,
            stereo_spread: 0.25, // 90 degrees phase offset
            sample_rate,
            rate_mod: 0.0,
            depth_mod: 0.0,
            mix_mod: 0.0,
            param_slew: false,
            rate_eff: 1.5,
            depth_eff: 3.0,
            mix_eff: 0.5,
            slew_step: 1.0 / (FX_PARAM_SLEW_SECS * sample_rate as f32),
        }
    }

    /// Opt in/out of anti-zipper parameter slewing (same contract as
    /// `Delay::set_param_slew`): when on, `set_*_slewed` creeps the
    /// applied coefficients over ~30 ms; when off (default) they snap.
    pub fn set_param_slew(&mut self, enabled: bool) {
        self.param_slew = enabled;
        self.rate_eff = self.rate;
        self.depth_eff = self.depth;
        self.mix_eff = self.mix;
    }

    /// Set modulation offsets: `rate` is exponential (±2 octaves at ±1.0),
    /// `depth` maps ±1.0 to ±5 ms, `mix` is additive 0..1.
    pub fn set_mods(&mut self, rate: f32, depth: f32, mix: f32) {
        self.rate_mod = rate;
        self.depth_mod = depth;
        self.mix_mod = mix;
    }

    pub fn set_rate(&mut self, rate: f32) {
        self.rate = rate.clamp(0.1, 5.0);
        self.rate_eff = self.rate;
    }

    /// Anti-zipper variant of `set_rate`: with `param_slew` on, the
    /// applied LFO rate creeps toward the target over ~30 ms (full
    /// 0.1..5 Hz range). Without it, identical to `set_rate`.
    pub fn set_rate_slewed(&mut self, rate: f32) {
        if self.param_slew {
            self.rate = rate.clamp(0.1, 5.0);
        } else {
            self.set_rate(rate);
        }
    }

    pub fn set_depth(&mut self, depth: f32) {
        self.depth = depth.clamp(0.0, 10.0);
        self.depth_eff = self.depth;
    }

    /// Anti-zipper variant of `set_depth` (see `set_rate_slewed`).
    pub fn set_depth_slewed(&mut self, depth: f32) {
        if self.param_slew {
            self.depth = depth.clamp(0.0, 10.0);
        } else {
            self.set_depth(depth);
        }
    }

    pub fn set_mix(&mut self, mix: f32) {
        self.mix = mix.clamp(0.0, 1.0);
        self.mix_eff = self.mix;
    }

    /// Anti-zipper variant of `set_mix` (see `set_rate_slewed`).
    pub fn set_mix_slewed(&mut self, mix: f32) {
        if self.param_slew {
            self.mix = mix.clamp(0.0, 1.0);
        } else {
            self.set_mix(mix);
        }
    }

    pub fn rate(&self) -> f32 {
        self.rate
    }
    pub fn depth(&self) -> f32 {
        self.depth
    }
    pub fn mix(&self) -> f32 {
        self.mix
    }

    /// Per-sample resolved (rate, depth, mix): under `param_slew` the
    /// applied values creep toward the targets; matrix mods are added
    /// post-slew so they stay instantaneous. Identical to the raw
    /// fields when slewing is off.
    #[inline(always)]
    fn applied(&mut self) -> (f32, f32, f32) {
        if !self.param_slew {
            return (self.rate, self.depth, self.mix);
        }
        let step = self.slew_step;
        self.rate_eff += (self.rate - self.rate_eff).clamp(-4.9 * step, 4.9 * step);
        self.depth_eff += (self.depth - self.depth_eff).clamp(-10.0 * step, 10.0 * step);
        self.mix_eff += (self.mix - self.mix_eff).clamp(-step, step);
        (self.rate_eff, self.depth_eff, self.mix_eff)
    }

    /// Process stereo chorus
    #[link_section = ".iram1.text"]
    pub fn process_stereo(&mut self, input: StereoSample) -> StereoSample {
        // Fast parabolic sine on normalized phase [0, 1): 4 muls, no LUT/OnceLock
        #[inline(always)]
        fn fast_sin01(p: f32) -> f32 {
            let x = p - 0.5;
            4.0 * x * (1.0 - 2.0 * x.abs())
        }
        let lfo_l = fast_sin01(self.lfo_phase);
        let mut pr = self.lfo_phase + self.stereo_spread;
        if pr >= 1.0 {
            pr -= 1.0;
        }
        let lfo_r = fast_sin01(pr);

        let (rate, depth, mix) = self.applied();
        let eff_rate = if self.rate_mod == 0.0 {
            rate
        } else {
            (rate * 4.0f32.powf(self.rate_mod)).clamp(0.05, 20.0)
        };
        self.lfo_phase += eff_rate / self.sample_rate as f32;
        if self.lfo_phase >= 1.0 {
            self.lfo_phase -= 1.0;
        }

        // Modulated delay times
        let eff_depth = (depth + self.depth_mod * 5.0).clamp(0.0, 15.0);
        let eff_mix = (mix + self.mix_mod).clamp(0.0, 1.0);
        let center_delay_ms = 7.0;
        let delay_ms_l = center_delay_ms + lfo_l * eff_depth * 0.5;
        let delay_ms_r = center_delay_ms + lfo_r * eff_depth * 0.5;
        let delay_samples_l = delay_ms_l * 0.001 * self.sample_rate as f32;
        let delay_samples_r = delay_ms_r * 0.001 * self.sample_rate as f32;

        // Write to delay lines
        self.delay_line_l.write(input.left);
        self.delay_line_r.write(input.right);

        // Read with interpolation
        let delayed_l = self.delay_line_l.read_interpolated(delay_samples_l);
        let delayed_r = self.delay_line_r.read_interpolated(delay_samples_r);

        // Mix dry and wet
        StereoSample::new(
            input.left * (1.0 - eff_mix) + delayed_l * eff_mix,
            input.right * (1.0 - eff_mix) + delayed_r * eff_mix,
        )
    }

    /// Block equivalent of `process_stereo` on each sample in order with
    /// the params/mods frozen at call time. Everything loop-invariant is
    /// hoisted (eff_rate + the powf when rate_mod ≠ 0, lfo step, eff
    /// clamps, and the ms→samples constants folded into `center`/`half`,
    /// so delay_samples = center + lfo*half). The folded constants shift
    /// last-ulp results vs process_stereo — equivalence is ~1e-5, not
    /// bit-exact.
    #[link_section = ".iram1.text"]
    pub fn process_block(&mut self, buf: &mut [StereoSample]) {
        #[inline(always)]
        fn fast_sin01(p: f32) -> f32 {
            let x = p - 0.5;
            4.0 * x * (1.0 - 2.0 * x.abs())
        }
        let slew = self.param_slew
            && (self.rate_eff != self.rate || self.depth_eff != self.depth || self.mix_eff != self.mix);
        let (rate, depth, mix) = self.applied();
        let eff_rate = if self.rate_mod == 0.0 {
            rate
        } else {
            (rate * 4.0f32.powf(self.rate_mod)).clamp(0.05, 20.0)
        };
        let mut lfo_step = eff_rate / self.sample_rate as f32;
        let ms = 0.001 * self.sample_rate as f32;
        let center = 7.0 * ms;
        let slew_step = self.slew_step;
        let rate_mod = self.rate_mod;
        let depth_mod = self.depth_mod;
        let mix_mod = self.mix_mod;
        let mut dry = 0.0;
        let mut eff_mix = 0.0;
        let mut half = 0.0;
        if !slew {
            let eff_depth = (depth + depth_mod * 5.0).clamp(0.0, 15.0);
            eff_mix = (mix + mix_mod).clamp(0.0, 1.0);
            dry = 1.0 - eff_mix;
            half = eff_depth * 0.5 * ms;
        }
        let dl = &mut self.delay_line_l;
        let dr = &mut self.delay_line_r;
        for s in buf.iter_mut() {
            if slew {
                // Creep the applied params per sample (field-level so the
                // delay-line borrows above stay live); settled values
                // match the hoisted path.
                self.rate_eff +=
                    (self.rate - self.rate_eff).clamp(-4.9 * slew_step, 4.9 * slew_step);
                self.depth_eff += (self.depth - self.depth_eff)
                    .clamp(-10.0 * slew_step, 10.0 * slew_step);
                self.mix_eff +=
                    (self.mix - self.mix_eff).clamp(-slew_step, slew_step);
                let er = if rate_mod == 0.0 {
                    self.rate_eff
                } else {
                    (self.rate_eff * 4.0f32.powf(rate_mod)).clamp(0.05, 20.0)
                };
                lfo_step = er / self.sample_rate as f32;
                let ed = (self.depth_eff + depth_mod * 5.0).clamp(0.0, 15.0);
                eff_mix = (self.mix_eff + mix_mod).clamp(0.0, 1.0);
                dry = 1.0 - eff_mix;
                half = ed * 0.5 * ms;
            }
            let lfo_l = fast_sin01(self.lfo_phase);
            let mut pr = self.lfo_phase + self.stereo_spread;
            if pr >= 1.0 {
                pr -= 1.0;
            }
            let lfo_r = fast_sin01(pr);
            self.lfo_phase += lfo_step;
            if self.lfo_phase >= 1.0 {
                self.lfo_phase -= 1.0;
            }
            let delay_samples_l = center + lfo_l * half;
            let delay_samples_r = center + lfo_r * half;

            // Write first, then read — read_interpolated uses the already
            // advanced write_pos, same as process_stereo.
            // SAFETY: write_pos is always masked to < buffer.len().
            unsafe {
                *dl.buffer.get_unchecked_mut(dl.write_pos) =
                    (s.left * DL_SCALE).clamp(-32768.0, 32767.0) as i16;
                *dr.buffer.get_unchecked_mut(dr.write_pos) =
                    (s.right * DL_SCALE).clamp(-32768.0, 32767.0) as i16;
            }
            dl.write_pos = (dl.write_pos + 1) & dl.mask;
            dr.write_pos = (dr.write_pos + 1) & dr.mask;

            let d0_l = delay_samples_l as usize;
            let fr_l = delay_samples_l - d0_l as f32;
            let i0_l = dl.write_pos.wrapping_sub(d0_l) & dl.mask;
            let i1_l = i0_l.wrapping_sub(1) & dl.mask;
            let d0_r = delay_samples_r as usize;
            let fr_r = delay_samples_r - d0_r as f32;
            let i0_r = dr.write_pos.wrapping_sub(d0_r) & dr.mask;
            let i1_r = i0_r.wrapping_sub(1) & dr.mask;
            // SAFETY: all indices are masked to < buffer.len().
            let (s1_l, s2_l, s1_r, s2_r) = unsafe {
                (
                    *dl.buffer.get_unchecked(i0_l) as f32,
                    *dl.buffer.get_unchecked(i1_l) as f32,
                    *dr.buffer.get_unchecked(i0_r) as f32,
                    *dr.buffer.get_unchecked(i1_r) as f32,
                )
            };
            let delayed_l = (s1_l + fr_l * (s2_l - s1_l)) * DL_UNSCALE;
            let delayed_r = (s1_r + fr_r * (s2_r - s1_r)) * DL_UNSCALE;

            *s = StereoSample::new(
                s.left * dry + delayed_l * eff_mix,
                s.right * dry + delayed_r * eff_mix,
            );
        }
    }
}

impl Effect for Chorus {
    fn process(&mut self, input: Sample) -> Sample {
        let stereo = self.process_stereo(StereoSample::from_mono(input));
        (stereo.left + stereo.right) * 0.5
    }

    fn set_sample_rate(&mut self, sample_rate: SampleRate) {
        self.sample_rate = sample_rate;
        self.delay_line_l = DelayLine::new(0.05, sample_rate);
        self.delay_line_r = DelayLine::new(0.05, sample_rate);
        self.slew_step = 1.0 / (FX_PARAM_SLEW_SECS * sample_rate as f32);
    }

    fn reset(&mut self) {
        self.delay_line_l.clear();
        self.delay_line_r.clear();
        self.lfo_phase = 0.0;
    }
}

// ============================================================================
// DISTORTION
// ============================================================================

/// Waveshaping distortion with selectable topology.
/// `drive` is 0..1 mapped to type-specific intensity; `mix` is dry/wet.
/// Output is level-compensated so cranking drive doesn't blow the mix out.
pub struct Distortion {
    drive: f32,
    mix: f32,
    dtype: DistortionType,
    // Precomputed level compensation (sqrt denominators are soft-float on
    // Xtensa — cache them in set_drive instead of computing per sample).
    tube_comp: f32,
    fuzz_comp: f32,
    // Bitcrush: samples held so far and held value, per channel [L, R].
    bc_count: [u32; 2],
    bc_held: [Sample; 2],
}

impl Distortion {
    pub fn new() -> Self {
        Self {
            drive: 0.0,
            mix: 0.5,
            dtype: DistortionType::Tube,
            tube_comp: 1.0,
            fuzz_comp: 1.25,
            bc_count: [0; 2],
            bc_held: [0.0; 2],
        }
    }

    #[inline]
    fn shape(&mut self, x: f32, ch: usize) -> f32 {
        if self.drive <= 0.0 {
            return x;
        }
        match self.dtype {
            DistortionType::Tube => {
                let gain = 1.0 + 29.0 * self.drive;
                // tanh clip via Pade [3/3] (<=0.02 error for |x|<3; saturates
                // past it) — libm tanh is soft-float and costly on Xtensa.
                let y = x * gain;
                let y2 = y * y;
                let t = if y.abs() > 3.0 {
                    y.signum()
                } else {
                    y * (27.0 + y2) / (27.0 + 9.0 * y2)
                };
                t * self.tube_comp
            }
            DistortionType::Fuzz => {
                let gain = 1.0 + 49.0 * self.drive;
                // Bias for asymmetry, then hard clip; keep level roughly even.
                let y = x * gain + 0.3 * self.drive;
                y.clamp(-0.8, 0.8) * self.fuzz_comp
            }
            DistortionType::Bitcrush => {
                // Drive → hold length 1..48 samples and bit depth 12..3 bits.
                let hold_len = 1 + (self.drive * 47.0) as u32;
                let bits = (12.0 - self.drive * 9.0).clamp(3.0, 12.0);
                if self.bc_count[ch] >= hold_len {
                    let levels = 2.0f32.powi(bits as i32);
                    self.bc_held[ch] = (x * levels).round() / levels;
                    self.bc_count[ch] = 0;
                }
                self.bc_count[ch] += 1;
                self.bc_held[ch]
            }
            DistortionType::Fold => {
                let gain = 1.0 + 29.0 * self.drive;
                // Sine fold: bounded, no DC offset, turns saws into clusters.
                // sine_lut only wraps ±1 turn, so wrap the (large) argument
                // first — avoids libm sinf range reduction on Xtensa.
                const INV_TAU: f32 = 1.0 / (2.0 * core::f32::consts::PI);
                const TAU: f32 = 2.0 * core::f32::consts::PI;
                let p = x * gain * 0.5;
                let wrapped = p - (p * INV_TAU).floor() * TAU;
                crate::oscillator::sine_lut(wrapped) * 0.9
            }
        }
    }

    pub fn process_stereo(&mut self, input: StereoSample) -> StereoSample {
        let l = self.shape(input.left, 0);
        let r = self.shape(input.right, 1);
        StereoSample::new(
            input.left * (1.0 - self.mix) + l * self.mix,
            input.right * (1.0 - self.mix) + r * self.mix,
        )
    }

    /// Block equivalent of `process_stereo` (bit-exact — per-sample loop).
    #[link_section = ".iram1.text"]
    pub fn process_block(&mut self, buf: &mut [StereoSample]) {
        for s in buf.iter_mut() {
            *s = self.process_stereo(*s);
        }
    }

    pub fn set_drive(&mut self, drive: f32) {
        self.drive = drive.clamp(0.0, 1.0);
        // Tube: 1/sqrt(1+29d); Fuzz: 1.25/sqrt(1+1.5d)
        self.tube_comp = 1.0 / (1.0 + 29.0 * self.drive).sqrt();
        self.fuzz_comp = 1.25 / (1.0 + 1.5 * self.drive).sqrt();
    }
    pub fn set_mix(&mut self, mix: f32) {
        self.mix = mix.clamp(0.0, 1.0);
    }
    pub fn set_type(&mut self, dtype: DistortionType) {
        if dtype != self.dtype {
            self.dtype = dtype;
            self.bc_count = [0; 2];
            self.bc_held = [0.0; 2];
        }
    }
    pub fn drive(&self) -> f32 {
        self.drive
    }
    pub fn mix(&self) -> f32 {
        self.mix
    }
    pub fn dtype(&self) -> DistortionType {
        self.dtype
    }
}

/// Stereo ring modulation with a shared sine carrier and an adjustable phase offset.
pub struct RingMod {
    phase: f32,
    frequency: f32,
    stereo: f32,
    mix: f32,
    sample_rate: SampleRate,
    freq_mod: f32,
    mix_mod: f32,
}

impl RingMod {
    pub fn new(sample_rate: SampleRate) -> Self {
        Self {
            phase: 0.0,
            frequency: 220.0,
            stereo: 0.5,
            mix: 0.5,
            sample_rate,
            freq_mod: 0.0,
            mix_mod: 0.0,
        }
    }

    pub fn set_frequency(&mut self, frequency: f32) {
        self.frequency = frequency.clamp(1.0, 3000.0);
    }

    pub fn frequency(&self) -> f32 {
        self.frequency
    }

    pub fn set_stereo(&mut self, stereo: f32) {
        self.stereo = stereo.clamp(0.0, 1.0);
    }

    pub fn stereo(&self) -> f32 {
        self.stereo
    }

    pub fn set_mix(&mut self, mix: f32) {
        self.mix = mix.clamp(0.0, 1.0);
    }

    pub fn mix(&self) -> f32 {
        self.mix
    }

    pub fn set_mods(&mut self, freq_mod: f32, mix_mod: f32) {
        self.freq_mod = freq_mod;
        self.mix_mod = mix_mod;
    }

    pub fn set_sample_rate(&mut self, sample_rate: SampleRate) {
        self.sample_rate = sample_rate;
    }

    pub fn reset(&mut self) {
        self.phase = 0.0;
    }

    #[link_section = ".iram1.text"]
    pub fn process_stereo(&mut self, input: StereoSample) -> StereoSample {
        let freq = if self.freq_mod == 0.0 {
            self.frequency
        } else {
            (self.frequency * 4.0_f32.powf(self.freq_mod)).clamp(0.5, 6000.0)
        };
        let mix = (self.mix + self.mix_mod).clamp(0.0, 1.0);
        let dry = 1.0 - mix;

        self.phase += freq / self.sample_rate.max(1) as f32;
        if self.phase >= 2.0 {
            self.phase -= self.phase.floor();
        } else if self.phase >= 1.0 {
            self.phase -= 1.0;
        }

        let c_l = sine_lut(self.phase * TAU);
        let c_r = if self.stereo <= 1e-4 {
            c_l
        } else {
            let mut p_r = self.phase + self.stereo * 0.5;
            if p_r >= 1.0 {
                p_r -= 1.0;
            }
            sine_lut(p_r * TAU)
        };
        StereoSample::new(input.left * (dry + mix * c_l), input.right * (dry + mix * c_r))
    }
}

impl StereoEffect for RingMod {
    fn process_stereo(&mut self, input: StereoSample) -> StereoSample {
        self.process_stereo(input)
    }

    fn set_sample_rate(&mut self, sample_rate: SampleRate) {
        self.set_sample_rate(sample_rate);
    }

    fn reset(&mut self) {
        self.reset();
    }
}

// ============================================================================
// EFFECTS CHAIN
// ============================================================================

/// Chain of effects processed in series
pub struct EffectsChain {
    pub distortion: Distortion,
    pub ring_mod: RingMod,
    pub delay: Delay,
    pub reverb: Reverb,
    pub chorus: Chorus,
    pub distortion_enabled: bool,
    pub ring_mod_enabled: bool,
    pub delay_enabled: bool,
    pub reverb_enabled: bool,
    pub chorus_enabled: bool,
}

impl EffectsChain {
    pub fn new(sample_rate: SampleRate) -> Self {
        Self {
            distortion: Distortion::new(),
            ring_mod: RingMod::new(sample_rate),
            delay: Delay::new(sample_rate),
            reverb: Reverb::new(sample_rate),
            chorus: Chorus::new(sample_rate),
            distortion_enabled: false,
            ring_mod_enabled: false,
            delay_enabled: false,
            reverb_enabled: false,
            chorus_enabled: false,
        }
    }

    /// Process mono (for backwards compatibility)
    pub fn process(&mut self, input: Sample) -> Sample {
        let stereo = self.process_stereo(StereoSample::from_mono(input));
        (stereo.left + stereo.right) * 0.5
    }

    /// Apply global FX modulation offsets resolved by the VoiceManager from
    /// the routing matrix. Call once per sample before `process_stereo`.
    pub fn set_fx_mods(&mut self, mods: &rinsynth_model::mod_matrix::FxMods) {
        self.delay
            .set_mods(mods.delay_time, mods.delay_feedback, mods.delay_mix);
        self.reverb.set_mix_mod(mods.reverb_mix);
        self.chorus
            .set_mods(mods.chorus_rate, mods.chorus_depth, mods.chorus_mix);
        self.ring_mod.set_mods(mods.ring_mod_freq, mods.ring_mod_mix);
    }

    /// Process stereo signal through effects chain
    #[link_section = ".iram1.text"]
    pub fn process_stereo(&mut self, input: StereoSample) -> StereoSample {
        if !self.distortion_enabled
            && !self.ring_mod_enabled
            && !self.chorus_enabled
            && !self.delay_enabled
            && !self.reverb_enabled
        {
            return input;
        }
        // Inject a tiny anti-denormal DC bias (-380 dBFS) when any effect is
        // active so feedback states in chorus/delay/reverb never decay into
        // subnormal software traps on Xtensa.
        let mut output = StereoSample::new(input.left + 1e-19, input.right - 1e-19);

        // Process in order: Distortion → RingMod → Chorus → Delay → Reverb
        if self.distortion_enabled {
            output = self.distortion.process_stereo(output);
        }
        if self.ring_mod_enabled {
            output = self.ring_mod.process_stereo(output);
        }
        if self.chorus_enabled {
            output = self.chorus.process_stereo(output);
        }
        if self.delay_enabled {
            output = self.delay.process_stereo(output);
        }
        if self.reverb_enabled {
            output = self.reverb.process_stereo(output);
        }

        output
    }

    pub fn set_sample_rate(&mut self, sample_rate: SampleRate) {
        self.ring_mod.set_sample_rate(sample_rate);
        self.delay.set_sample_rate(sample_rate);
        self.reverb.set_sample_rate(sample_rate);
        self.chorus.set_sample_rate(sample_rate);
    }

    pub fn reset(&mut self) {
        self.ring_mod.reset();
        self.delay.reset();
        self.reverb.reset();
        self.chorus.reset();
    }

    // ── Distortion wrappers ──────────────────────────────────────────────────

    pub fn set_distortion_enabled(&mut self, enabled: bool) {
        self.distortion_enabled = enabled;
    }

    pub fn set_distortion_drive(&mut self, drive: f32) {
        self.distortion.set_drive(drive);
    }

    pub fn set_distortion_mix(&mut self, mix: f32) {
        self.distortion.set_mix(mix);
    }

    pub fn set_distortion_type(&mut self, dtype: DistortionType) {
        self.distortion.set_type(dtype);
    }

    // ── Delay wrappers ───────────────────────────────────────────────────────

    pub fn set_delay_enabled(&mut self, enabled: bool) {
        self.delay_enabled = enabled;
    }

    pub fn set_delay_time(&mut self, time: f32) {
        self.delay.set_delay_time(time);
    }

    pub fn set_delay_feedback(&mut self, feedback: f32) {
        self.delay.set_feedback(feedback);
    }

    pub fn set_delay_mix(&mut self, mix: f32) {
        self.delay.set_mix(mix);
    }

    /// Set tempo for all tempo-synced effects.
    pub fn set_bpm(&mut self, bpm: f32) {
        self.delay.set_bpm(bpm);
    }

    /// Enable/disable tempo sync on the delay and set its beat length.
    pub fn set_delay_tempo_sync(&mut self, enabled: bool, beats: f32) {
        self.delay.set_tempo_sync(enabled, beats);
    }

    // ── Reverb wrappers ──────────────────────────────────────────────────────

    pub fn set_reverb_enabled(&mut self, enabled: bool) {
        self.reverb_enabled = enabled;
    }

    pub fn set_reverb_room_size(&mut self, size: f32) {
        self.reverb.set_room_size(size);
    }

    pub fn set_reverb_damping(&mut self, damping: f32) {
        self.reverb.set_damping(damping);
    }

    pub fn set_reverb_mix(&mut self, mix: f32) {
        self.reverb.set_mix(mix);
    }

    // ── Chorus wrappers ──────────────────────────────────────────────────────

    pub fn set_chorus_enabled(&mut self, enabled: bool) {
        self.chorus_enabled = enabled;
    }

    pub fn set_chorus_rate(&mut self, rate: f32) {
        self.chorus.set_rate(rate);
    }

    pub fn set_chorus_depth(&mut self, depth: f32) {
        self.chorus.set_depth(depth);
    }

    pub fn set_chorus_mix(&mut self, mix: f32) {
        self.chorus.set_mix(mix);
    }

    // ── Getters ──────────────────────────────────────────────────────────────

    pub fn distortion_enabled(&self) -> bool {
        self.distortion_enabled
    }
    pub fn distortion_drive(&self) -> f32 {
        self.distortion.drive()
    }
    pub fn distortion_mix(&self) -> f32 {
        self.distortion.mix()
    }
    pub fn distortion_type(&self) -> DistortionType {
        self.distortion.dtype()
    }

    pub fn delay_enabled(&self) -> bool {
        self.delay_enabled
    }
    pub fn delay_time(&self) -> f32 {
        self.delay.delay_time()
    }
    pub fn delay_feedback(&self) -> f32 {
        self.delay.feedback()
    }
    pub fn delay_mix(&self) -> f32 {
        self.delay.mix()
    }
    pub fn delay_tempo_sync(&self) -> bool {
        self.delay.tempo_sync()
    }
    pub fn delay_sync_beats(&self) -> f32 {
        self.delay.sync_beats()
    }

    pub fn reverb_enabled(&self) -> bool {
        self.reverb_enabled
    }
    pub fn reverb_room_size(&self) -> f32 {
        self.reverb.room_size()
    }
    pub fn reverb_damping(&self) -> f32 {
        self.reverb.damping()
    }
    pub fn reverb_mix(&self) -> f32 {
        self.reverb.mix()
    }

    pub fn chorus_enabled(&self) -> bool {
        self.chorus_enabled
    }
    pub fn chorus_rate(&self) -> f32 {
        self.chorus.rate()
    }
    pub fn chorus_depth(&self) -> f32 {
        self.chorus.depth()
    }
    pub fn chorus_mix(&self) -> f32 {
        self.chorus.mix()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_mod_dry_is_bit_transparent() {
        let mut ring = RingMod::new(44100);
        ring.set_mix(0.0);
        let input = StereoSample::new(-0.33, 0.76);
        for _ in 0..256 {
            let output = ring.process_stereo(input);
            assert_eq!(output.left.to_bits(), input.left.to_bits());
            assert_eq!(output.right.to_bits(), input.right.to_bits());
        }
    }

    #[test]
    fn ring_mod_dc_follows_the_sine_carrier() {
        let mut ring = RingMod::new(4096);
        ring.set_frequency(128.0);
        ring.set_stereo(0.0);
        ring.set_mix(1.0);
        for i in 1..=64 {
            let output = ring.process_stereo(StereoSample::from_mono(0.75));
            let expected = 0.75 * (i as f32 * TAU / 32.0).sin();
            assert!((output.left - expected).abs() < 1e-6);
            assert_eq!(output.left, output.right);
        }
    }

    #[test]
    fn ring_mod_stereo_offsets_are_quadrature_and_inverted() {
        for stereo in [0.5, 1.0] {
            let mut ring = RingMod::new(4096);
            ring.set_frequency(128.0);
            ring.set_stereo(stereo);
            ring.set_mix(1.0);
            for i in 1..=64 {
                let output = ring.process_stereo(StereoSample::from_mono(1.0));
                let phase = i as f64 / 32.0 + f64::from(stereo) * 0.5;
                let expected = (phase * std::f64::consts::TAU).sin() as f32;
                assert!((output.right - expected).abs() < 1e-6, "stereo={stereo} sample={i}");
                if stereo == 1.0 {
                    assert!((output.right + output.left).abs() < 1e-6);
                }
            }
        }
    }

    #[test]
    fn ring_mod_chain_bypass_modulation_and_reset() {
        let mut fx = EffectsChain::new(1600);
        fx.ring_mod.set_frequency(50.0);
        fx.set_fx_mods(&rinsynth_model::mod_matrix::FxMods {
            ring_mod_freq: 1.0,
            ring_mod_mix: 0.5,
            ..Default::default()
        });
        let input = StereoSample::from_mono(1.0);
        let bypassed = fx.process_stereo(input);
        assert_eq!(bypassed.left, input.left);
        assert_eq!(bypassed.right, input.right);

        fx.set_sample_rate(800);
        fx.ring_mod_enabled = true;
        let first = fx.process_stereo(input);
        assert!((first.left - 1.0).abs() < 1e-6);
        assert!(first.right.abs() < 1e-6);
        let second = fx.process_stereo(input);
        assert!(second.left.abs() < 1e-6);
        assert!((second.right + 1.0).abs() < 1e-6);
        fx.reset();
        let reset = fx.process_stereo(input);
        assert_eq!(reset.left, first.left);
        assert_eq!(reset.right, first.right);
    }

    /// Render a 440 Hz sine through the chain with only the distortion stage
    /// enabled at the given type.
    fn render(dtype: DistortionType) -> Vec<f32> {
        let mut fx = EffectsChain::new(44100);
        fx.set_distortion_enabled(true);
        fx.set_distortion_type(dtype);
        fx.set_distortion_drive(0.7);
        fx.set_distortion_mix(1.0);
        let mut out = Vec::with_capacity(2048);
        let mut phase = 0.0f32;
        for _ in 0..2048 {
            phase += 440.0 / 44100.0;
            let s = (phase * std::f32::consts::TAU).sin() * 0.6;
            out.push(fx.process_stereo(StereoSample::from_mono(s)).left);
        }
        out
    }

    /// Regression: each waveshaper topology must produce a distinct output.
    #[test]
    fn test_distortion_types_differ() {
        let outs: Vec<Vec<f32>> = DistortionType::ALL.iter().map(|t| render(*t)).collect();
        for i in 0..outs.len() {
            for j in (i + 1)..outs.len() {
                let diff: f32 = outs[i]
                    .iter()
                    .zip(outs[j].iter())
                    .map(|(a, b)| (a - b).abs())
                    .sum();
                assert!(
                    diff > 0.5,
                    "{:?} and {:?} produce identical output",
                    DistortionType::ALL[i],
                    DistortionType::ALL[j]
                );
            }
        }
    }

    /// Regression: every type round-trips through its integer index (used by
    /// the SynthParam, preset and host-parameter plumbing).
    #[test]
    fn test_distortion_type_index_roundtrip() {
        for t in DistortionType::ALL {
            assert_eq!(DistortionType::from_index(t.index()), t);
        }
        // Out-of-range indices fall back to Tube.
        assert_eq!(DistortionType::from_index(99), DistortionType::Tube);
    }

    /// Regression: the wet output must actually be shaped — full mix and
    /// drive must differ from the dry signal.
    #[test]
    fn test_distortion_shapes_signal() {
        let dry = render_to_mix(0.0);
        let wet = render_to_mix(1.0);
        let diff: f32 = dry.iter().zip(wet.iter()).map(|(a, b)| (a - b).abs()).sum();
        assert!(diff > 1.0, "wet distortion should differ from dry signal");
    }

    fn render_to_mix(mix: f32) -> Vec<f32> {
        let mut fx = EffectsChain::new(44100);
        fx.set_distortion_enabled(true);
        fx.set_distortion_type(DistortionType::Fuzz);
        fx.set_distortion_drive(0.9);
        fx.set_distortion_mix(mix);
        let mut phase = 0.0f32;
        (0..1024)
            .map(|_| {
                phase += 440.0 / 44100.0;
                let s = (phase * std::f32::consts::TAU).sin() * 0.6;
                fx.process_stereo(StereoSample::from_mono(s)).left
            })
            .collect()
    }

    /// Stage 3 gate: Q15 delay storage must not stall the tail — a ping-pong
    /// echo at high feedback keeps decaying past the quantization floor
    /// instead of limit-cycling or hanging.
    #[test]
    fn delay_tail_decays_through_q15_floor() {
        let mut d = Delay::new(44100);
        d.set_delay_time(0.05);
        d.set_feedback(0.9);
        d.set_mix(1.0);
        d.set_ping_pong(false);
        // One impulse, then silence — track the echo envelope.
        let mut peaks = Vec::new();
        let mut peak = 0.0f32;
        for i in 0..44100 * 4 {
            let input = if i == 0 { 0.8 } else { 0.0 };
            let out = d.process_stereo(StereoSample::from_mono(input));
            peak = peak.max(out.left.abs()).max(out.right.abs());
            if (i + 1) % 4410 == 0 {
                peaks.push(peak);
                peak = 0.0;
            }
        }
        // Audible echoes for ~2 s, then below −60 dBFS, then silent —
        // monotone-ish decay, never a stuck limit cycle above −72 dB.
        assert!(peaks[0] > 0.05, "first echo too quiet: {}", peaks[0]);
        assert!(peaks[10] > 1e-4, "echoes died early: {:?}", &peaks[..12]);
        assert!(
            peaks[30] < 1e-3,
            "tail not decaying — limit cycle? peaks={:?}",
            &peaks[28..]
        );
        assert!(
            peaks[39] < 1e-4,
            "tail stuck at quantization floor: {}",
            peaks[39]
        );
    }

    /// Deterministic test signal: enveloped ~440 Hz sine + xorshift noise.
    fn test_signal(n: usize) -> Vec<StereoSample> {
        let mut rng = 0x12345678u32;
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            let noise = (rng as i32 as f32 / i32::MAX as f32) * 0.02;
            let env = 1.0 - (i as f32 / n as f32) * 0.5;
            let s = ((i as f32 * 440.0 / 44100.0) * std::f32::consts::TAU).sin() * env * 0.6;
            let l = (s + noise).clamp(-1.5, 1.5);
            out.push(StereoSample::new(l, l * 0.9));
        }
        out
    }

    /// process_block must be bit-identical to per-sample process_stereo
    /// (all hoisted values are loop-invariant; per-sample order unchanged).
    #[test]
    fn delay_process_block_exact() {
        for ping_pong in [true, false] {
            let mut a = Delay::new(44100);
            let mut b = Delay::new(44100);
            for d in [&mut a, &mut b] {
                d.set_delay_time(0.004); // 176 samples: echoes + feedback land inside the 768-sample signal
                d.set_feedback(0.6);
                d.set_mix(0.4);
                d.set_ping_pong(ping_pong);
            }
            let input = test_signal(768);
            let mut block = input.clone();
            b.process_block(&mut block);
            for (i, (inp, out)) in input.iter().zip(block.iter()).enumerate() {
                let expect = a.process_stereo(*inp);
                assert_eq!(expect.left, out.left, "pp={ping_pong} sample {i} left");
                assert_eq!(expect.right, out.right, "pp={ping_pong} sample {i} right");
            }
        }
    }

    #[test]
    fn delay_settled_slew_process_block_matches_process_stereo() {
        const SR: u32 = 32_768;
        let input = test_signal(1024);
        for ping_pong in [false, true] {
            for (tap, offset) in [(64.0, 0.0), (64.5, 0.0), (64.0, 0.25)] {
                let mut scalar = Delay::new(SR);
                let mut block = Delay::new(SR);
                for d in [&mut scalar, &mut block] {
                    d.set_delay_time(tap / SR as f32);
                    d.set_feedback(0.6);
                    d.set_mix(0.4);
                    d.set_ping_pong(ping_pong);
                    d.set_mods(offset / SR as f32, 0.1, -0.1);
                    d.set_param_slew(true);
                }
                let mut actual = input.clone();
                for chunk in actual.chunks_mut(127) {
                    block.process_block(chunk);
                }
                for (i, (&s, out)) in input.iter().zip(&actual).enumerate() {
                    let expected = scalar.process_stereo(s);
                    assert_eq!(
                        [out.left.to_bits(), out.right.to_bits()],
                        [expected.left.to_bits(), expected.right.to_bits()],
                        "pp={ping_pong} tap={tap}+{offset} sample {i}"
                    );
                }
            }
        }
    }

    #[test]
    fn reverb_process_block_matches_process_stereo() {
        let mut input = test_signal(5000);
        input[0] = StereoSample::new(0.9, -0.25);
        for warmup in [4096, 4097] {
            let mut scalar = Reverb::new(44100);
            let mut block = Reverb::new(44100);
            for reverb in [&mut scalar, &mut block] {
                reverb.set_room_size(0.83);
                reverb.set_damping(0.31);
                reverb.set_mix(0.67);
                reverb.set_mix_mod(-0.12);
                for &s in &input[..warmup] {
                    reverb.process_stereo(s);
                }
            }
            let mut actual = input.clone();
            let mut offset = 0;
            for len in [1, 17, 128, 256, 300].into_iter().cycle() {
                let end = (offset + len).min(actual.len());
                block.process_block(&mut actual[offset..end]);
                for i in offset..end {
                    let out = actual[i];
                    let expected = scalar.process_stereo(input[i]);
                    assert_eq!(
                        [out.left.to_bits(), out.right.to_bits()],
                        [expected.left.to_bits(), expected.right.to_bits()],
                        "warmup={warmup} len={len} sample {i}"
                    );
                }
                offset = end;
                if offset == actual.len() {
                    break;
                }
            }
        }
    }

    #[test]
    fn chorus_settled_slew_process_block_matches_process_stereo() {
        let input = test_signal(4096);
        for with_mods in [false, true] {
            let mut scalar = Chorus::new(44100);
            let mut block = Chorus::new(44100);
            for chorus in [&mut scalar, &mut block] {
                chorus.set_rate(1.7);
                chorus.set_depth(4.2);
                chorus.set_mix(0.45);
                if with_mods {
                    chorus.set_mods(0.3, 0.2, 0.1);
                }
                chorus.set_param_slew(true);
            }
            let mut actual = input.clone();
            for chunk in actual.chunks_mut(128) {
                block.process_block(chunk);
            }
            let mut worst = 0.0_f32;
            for (i, (&s, out)) in input.iter().zip(&actual).enumerate() {
                let expected = scalar.process_stereo(s);
                let diff = (out.left - expected.left)
                    .abs()
                    .max((out.right - expected.right).abs());
                assert!(diff <= 1e-5, "mods={with_mods} sample {i} diff {diff}");
                worst = worst.max(diff);
            }
            eprintln!("settled chorus mods={with_mods} worst_diff={worst:.9}");
        }
    }

    /// Chorus folds the ms→samples constants, so block-vs-sample equality
    /// is ~1e-5 rather than bit-exact — report the worst seen.
    #[test]
    fn chorus_process_block_close() {
        for with_mods in [false, true] {
            let mut a = Chorus::new(44100);
            let mut b = Chorus::new(44100);
            for c in [&mut a, &mut b] {
                c.set_rate(1.7);
                c.set_depth(4.2);
                c.set_mix(0.45);
                if with_mods {
                    c.set_mods(0.3, 0.2, 0.1);
                }
            }
            let input = test_signal(768);
            let mut block = input.clone();
            b.process_block(&mut block);
            let mut worst = 0.0f32;
            for (i, (inp, out)) in input.iter().zip(block.iter()).enumerate() {
                let expect = a.process_stereo(*inp);
                let d = (expect.left - out.left)
                    .abs()
                    .max((expect.right - out.right).abs());
                worst = worst.max(d);
                assert!(d <= 1e-5, "mods={with_mods} sample {i} diff {d}");
            }
            eprintln!("chorus_process_block mods={with_mods} worst_diff={worst:.9}");
        }
    }

    /// Stage 3 gate: stored-sample quantization must not bleed into the dry
    /// path — chorus at mix=0 and delay at mix=0 stay bit-transparent.
    #[test]
    fn dry_path_unaffected_by_q15_storage() {
        let mut d = Delay::new(44100);
        d.set_mix(0.0);
        let mut c = Chorus::new(44100);
        c.set_mix(0.0);
        for i in 0..2048 {
            let s = ((i as f32) * 0.05).sin() * 0.7;
            let inp = StereoSample::from_mono(s);
            let od = d.process_stereo(inp);
            let oc = c.process_stereo(inp);
            assert_eq!(od.left, s);
            assert_eq!(oc.left, s);
        }
    }
}
