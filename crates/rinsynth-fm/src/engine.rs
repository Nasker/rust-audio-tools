//! 4-operator FM voice engine.
//!
//! Per voice: 4 sine operators, each with a ratio multiplier, output level
//! and its own linear ADSR. Algorithm tables wire modulator→carrier routing;
//! operator index 3 (the "top" op) carries the self-feedback path.
//! Pitch bend is ±2 semitones; velocity scales the carrier mix.

use rinsynth_dsp::embedded::soft_clip;
use rinsynth_dsp::{Chorus, Delay, Effect};
use rinsynth_model::event::{SynthEvent, SynthEventKind};
use rinsynth_model::types::{midi_to_frequency, StereoSample};

pub const OPS: usize = 4;
const LUT_SIZE: usize = 2048;
/// Phase-modulation depth in LUT turns per unit modulator output.
const MOD_DEPTH: f32 = 1.0;
/// Render granularity: audio is produced in 64-sample chunks
/// (`render_chunk`) so each operator's hot fields live in registers across
/// a tight inner loop instead of being reloaded per sample. Envelopes still
/// advance per sample via `env_step`, but Attack→Decay→Sustain→Idle
/// transitions are only checked once per chunk (~1.45 ms — the same
/// control-rate trick as the subtractive engine's CONTROL_DIV). Events and
/// params apply at chunk boundaries; the firmware's output blocks are
/// a multiple of 64 frames, so no latency is added there.
const CHUNK: usize = 64;

/// Voice pool is an INLINE array — same rule as the subtractive engine:
/// a `Vec` over 1 KB lands in octal PSRAM and every per-sample state
/// access pays the external bus (measured: render spikes >7 ms under
/// Wi-Fi contention). Same for the 16 KB sine LUT — it lives in a
/// static so it sits in internal DRAM, populated once.
const VOICE_POOL: usize = 12;
static LUT: std::sync::OnceLock<[f32; LUT_SIZE]> = std::sync::OnceLock::new();
/// Feedback excursion cap in turns (param² × this). ±0.75 turns ≈ ±1.5π —
/// roughly the DX7's maximum, reached only at full slider throw.
const FB_MAX_TURNS: f32 = 0.75;
const BEND_SEMITONES: f32 = 2.0;

/// Coarse frequency ratios per operator — index 0..15 comes from the UI.
pub const RATIOS: [f32; 16] = [
    0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 12.0, 16.0,
];
pub const ALGORITHM_NAMES: [&str; 8] = [
    "Cascade", "Pairs", "Par-Mod", "Stack+C", "Bcast", "Duo", "Add+FM", "Additive",
];

const NONE: u8 = 0xFF;

/// One algorithm: `mods[op]` lists up to two modulator operator indices
/// feeding `op`; `carriers` is a bitmask of ops summed to the output.
/// `norm` = 1/√(carrier count) — equalizes per-voice bus gain so a
/// 4-carrier patch doesn't push 12 dB more energy than a single-carrier
/// one into the downstream soft clip.
struct Alg {
    mods: [[u8; 2]; OPS],
    carriers: u8,
    norm: f32,
}

/// Computation order: highest index first, so modulators are always
/// evaluated before the ops they feed.
const ALGS: [Alg; 8] = [
    // 0 Cascade: 4→3→2→1
    Alg { mods: [[1, NONE], [2, NONE], [3, NONE], [NONE, NONE]], carriers: 0b0001, norm: 1.0 },
    // 1 Pairs: (4→2) + (3→1)
    Alg { mods: [[2, NONE], [3, NONE], [NONE, NONE], [NONE, NONE]], carriers: 0b0011, norm: 0.70711 },
    // 2 Par-Mod: (3+4)→2→1
    Alg { mods: [[1, NONE], [2, 3], [NONE, NONE], [NONE, NONE]], carriers: 0b0001, norm: 1.0 },
    // 3 Stack+C: 4→3→2, op1 free carrier
    Alg { mods: [[NONE, NONE], [2, NONE], [3, NONE], [NONE, NONE]], carriers: 0b0011, norm: 0.70711 },
    // 4 Bcast: 4→{1,2,3}
    Alg { mods: [[3, NONE], [3, NONE], [3, NONE], [NONE, NONE]], carriers: 0b0111, norm: 0.57735 },
    // 5 Duo: 4→3; ops 1,2,3 carriers
    Alg { mods: [[NONE, NONE], [NONE, NONE], [3, NONE], [NONE, NONE]], carriers: 0b0111, norm: 0.57735 },
    // 6 Add+FM: 4→1, all carriers
    Alg { mods: [[3, NONE], [NONE, NONE], [NONE, NONE], [NONE, NONE]], carriers: 0b1111, norm: 0.5 },
    // 7 Additive: all four carriers, no FM
    Alg { mods: [[NONE; 2]; OPS], carriers: 0b1111, norm: 0.5 },
];

/// Engine-side parameter addressing — the `v=` float is normalized to the
/// documented range before it reaches `set_param`.
#[derive(Clone, Copy, Debug)]
pub enum FmParam {
    Algorithm,        // 0..7
    Feedback,         // 0..1
    OpRatio(u8),      // index 0..15 into RATIOS
    OpLevel(u8),      // 0..1
    OpAttack(u8),     // 0..1 -> seconds curve
    OpDecay(u8),      // 0..1 -> seconds curve
    OpSustain(u8),    // 0..1
    OpRelease(u8),    // 0..1 -> seconds curve
    // Full-fidelity op fields (Dexed-style web editor). Op index is the
    // WEB index (0 = OP1); dx7_param_from_fm flips to internal order.
    // Env indices pack web_op*4 + seg (seg 0..3); v is raw DX7 0..99
    // unless noted.
    OpEnvRate(u8),    // packed web_op*4+seg, 0..99
    OpEnvLevel(u8),   // packed web_op*4+seg, 0..99
    OpMode(u8),       // 0 = ratio, 1 = fixed
    OpCoarse(u8),     // 0..31
    OpFine(u8),       // 0..99
    OpDetune(u8),     // 0..14
    OpRateScale(u8),  // 0..7
    OpAms(u8),        // 0..3
    OpKvs(u8),        // 0..7
    OpBreakpoint(u8), // 0..99
    OpLeftDepth(u8),  // 0..99
    OpRightDepth(u8), // 0..99
    OpLeftCurve(u8),  // 0..3
    OpRightCurve(u8), // 0..3
    OpMute(u8),       // on = v >= 0.5
    PitchRate(u8),    // seg 0..3, 0..99
    PitchLevel(u8),   // seg 0..3, 0..99
    LfoSpeed,         // 0..99
    LfoDelay,         // 0..99
    LfoPmd,           // 0..99
    LfoAmd,           // 0..99
    LfoWave,          // 0..5
    LfoKeySync,       // on = v >= 0.5
    OscKeySync,       // on = v >= 0.5
    PitchModSens,     // 0..7
    Transpose,        // 0..48
    MasterVolume,     // 0..1
    VoiceCap,         // 1..12
    Bpm,              // 20..300 (retained for future tempo-synced features)
    ChorusOn,         // on = v >= 0.5
    ChorusRate,       // Hz, 0.1..5
    ChorusDepth,      // ms, 0..10
    ChorusMix,        // 0..1
    DelayOn,          // on = v >= 0.5
    DelayTime,        // seconds, 0.02..1.5
    DelayFeedback,    // 0..0.85 (kept under Delay's internal 0.95)
    DelayMix,         // 0..1
    DistOn,           // on = v >= 0.5
    DistType,         // 0..3 (DistortionType::from_index)
    DistDrive,        // 0..1
    DistMix,          // 0..1
    ReverbOn,         // on = v >= 0.5
    ReverbRoom,       // 0..1
    ReverbDamp,       // 0..1
    ReverbMix,        // 0..1
}

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Idle,
    Attack,
    Decay,
    Sustain,
    Release,
}

#[derive(Clone, Copy)]
struct OpState {
    /// Phase accumulator, 1 turn = 2^32 — wraps for free, so the inner
    /// loops never branch on phase and `sine_u32` needs no float→int cast.
    phase: u32,
    /// Phase increment in the same units (converted at control rate).
    inc: u32,
    out: f32,
    /// Feedback history: y[n-1], y[n-2] — DX7-style two-sample average.
    prev_out: f32,
    prev_out2: f32,
    stage: Stage,
    env: f32,
    /// Per-sample envelope increment — the stage machine only runs once
    /// per CHUNK samples (stage transitions are inaudible at that
    /// granularity); the per-sample cost is one add + clamp.
    env_step: f32,
    a_inc: f32,
    d_dec: f32,
    sus: f32,
    r_sec: f32,
    r_dec: f32,
    level: f32,
}

impl OpState {
    const EMPTY: Self = Self {
        phase: 0,
        inc: 0,
        out: 0.0,
        prev_out: 0.0,
        prev_out2: 0.0,
        stage: Stage::Idle,
        env: 0.0,
        env_step: 0.0,
        a_inc: 0.0,
        d_dec: 0.0,
        sus: 0.0,
        r_sec: 0.0,
        r_dec: 0.0,
        level: 0.0,
    };
}

#[derive(Clone, Copy)]
struct Voice {
    active: bool,
    note: u8,
    vel: f32,
    freq: f32,
    age: u32,
    pan_l: f32,
    pan_r: f32,
    ops: [OpState; OPS],
}

impl Voice {
    const EMPTY: Self = Self {
        active: false,
        note: 0,
        vel: 0.0,
        freq: 0.0,
        age: 0,
        pan_l: 0.707,
        pan_r: 0.707,
        ops: [OpState::EMPTY; OPS],
    };
}

/// Live patch — mirrors `FmPreset` fields so `set_param` can mutate a single
/// value without carrying the name/category metadata.
#[derive(Clone)]
pub struct FmPatch {
    pub algorithm: usize,
    pub feedback: f32,
    pub op_ratio: [u8; OPS],
    pub op_level: [f32; OPS],
    pub op_attack: [f32; OPS],
    pub op_decay: [f32; OPS],
    pub op_sustain: [f32; OPS],
    pub op_release: [f32; OPS],
    pub master_volume: f32,
}

impl Default for FmPatch {
    fn default() -> Self {
        Self {
            algorithm: 0,
            feedback: 0.0,
            op_ratio: [1; OPS],
            op_level: [0.9, 0.0, 0.0, 0.0],
            op_attack: [0.01; OPS],
            op_decay: [0.3; OPS],
            op_sustain: [0.7; OPS],
            op_release: [0.2; OPS],
            master_volume: 0.7,
        }
    }
}

/// Map a normalized param (0..1) to envelope seconds: 1 ms .. ~4 s,
/// quadratic so the low end keeps fine control.
fn env_secs(p: f32) -> f32 {
    0.001 + p.clamp(0.0, 1.0) * p.clamp(0.0, 1.0) * 4.0
}

pub struct FmEngine {
    voices: [Voice; VOICE_POOL],
    cap: usize,
    pub patch: FmPatch,
    bend: f32,
    bpm: f32,
    sr: f32,
    age: u32,
    lut: &'static [f32],
    /// Chunk buffer: `buf_pos == CHUNK` forces a render on the next call.
    buf: [StereoSample; CHUNK],
    buf_pos: usize,
    // Global FX chain — applied after the voice mix, NOT part of presets.
    // Their Vec delay buffers land in PSRAM (only streamed per sample).
    chorus: Chorus,
    delay: Delay,
    chorus_on: bool,
    delay_on: bool,
}

impl FmEngine {
    pub fn new(max_voices: usize, sample_rate: u32) -> Self {
        let lut = LUT.get_or_init(|| {
            let mut a = [0.0f32; LUT_SIZE];
            for (i, s) in a.iter_mut().enumerate() {
                *s = (i as f32 / LUT_SIZE as f32 * core::f32::consts::TAU).sin();
            }
            a
        });
        // Engine FX defaults — mirrored by the web page and OLED rows.
        let mut chorus = Chorus::new(sample_rate);
        chorus.set_rate(0.8);
        chorus.set_depth(3.0);
        chorus.set_mix(0.35);
        let mut delay = Delay::new(sample_rate);
        delay.set_delay_time(0.35);
        delay.set_feedback(0.35);
        delay.set_mix(0.25);
        delay.set_ping_pong(true);
        Self {
            voices: [Voice::EMPTY; VOICE_POOL],
            cap: max_voices.max(1).min(VOICE_POOL),
            patch: FmPatch::default(),
            bend: 0.0,
            bpm: 120.0,
            sr: sample_rate as f32,
            age: 0,
            lut,
            buf: [StereoSample::ZERO; CHUNK],
            buf_pos: CHUNK,
            chorus,
            delay,
            chorus_on: false,
            delay_on: false,
        }
    }

    /// Control-rate conversion: fractional turns → u32 phase units.
    /// `as u32` saturates, so f*2^32 rounding up lands on u32::MAX — fine.
    fn turns_to_u32(t: f32) -> u32 {
        let f = t - t.floor();
        (f * 4294967296.0) as u32
    }

    /// Per-sample phase-mod conversion: f32 turns → u32 at 2^-24-turn
    /// resolution, wrapping mod 2^32. SAFETY: |x| ≤ 2 modulator outputs
    /// (each ≤ 1.0) + feedback term ≤ FB_MAX_TURNS (0.75), so
    /// |x·2^24| < 5e7 ≪ 2^31 and the inputs are finite — `to_int_unchecked`
    /// never escapes i32 range.
    #[inline(always)]
    fn pm_to_u32(x: f32) -> u32 {
        debug_assert!(x.is_finite() && x.abs() < 64.0);
        let v = unsafe { (x * 16777216.0).to_int_unchecked::<i32>() };
        (v as u32).wrapping_shl(8)
    }

    /// Sine lookup on u32 phase: 11-bit index + 16-bit lerp fraction,
    /// integer-only so no float→int cast runs per sample.
    #[inline(always)]
    #[link_section = ".iram1.text"]
    fn sine_u32(lut: &[f32], p: u32) -> f32 {
        const _: () = assert!(LUT_SIZE == 2048);
        let idx = (p >> 21) as usize;
        let frac = ((p >> 5) & 0xFFFF) as i32 as f32 * (1.0 / 65536.0);
        // SAFETY: idx is the top 11 bits of p, so idx < LUT_SIZE and
        // (idx+1)&mask wraps the final entry to index 0.
        let a = unsafe { *lut.get_unchecked(idx) };
        let b = unsafe { *lut.get_unchecked((idx + 1) & (LUT_SIZE - 1)) };
        a + (b - a) * frac
    }

    fn ratio(&self, op: usize) -> f32 {
        RATIOS[self.patch.op_ratio[op].min(15) as usize]
    }

    /// Push patch env/ratio/level state into a voice's live increments.
    /// Static so it can run inside `self.voices` iterators.
    fn retune(patch: &FmPatch, sr: f32, bend: f32, v: &mut Voice) {
        let mult = (bend * BEND_SEMITONES / 12.0 * core::f32::consts::LN_2).exp();
        for (i, op) in v.ops.iter_mut().enumerate() {
            op.a_inc = 1.0 / (env_secs(patch.op_attack[i]) * sr);
            op.d_dec =
                (1.0 - patch.op_sustain[i].clamp(0.0, 1.0)) / (env_secs(patch.op_decay[i]) * sr);
            op.sus = patch.op_sustain[i].clamp(0.0, 1.0);
            op.r_sec = env_secs(patch.op_release[i]);
            op.level = patch.op_level[i].clamp(0.0, 1.0);
            op.inc =
                Self::turns_to_u32(v.freq * mult * RATIOS[patch.op_ratio[i].min(15) as usize] / sr);
            // Keep the step consistent if a patch lands mid-note.
            op.env_step = match op.stage {
                Stage::Attack => op.a_inc,
                Stage::Decay => -op.d_dec,
                Stage::Release => -op.r_dec,
                _ => 0.0,
            };
        }
    }

    #[inline]
    fn bend_mult(&self) -> f32 {
        (self.bend * BEND_SEMITONES / 12.0 * core::f32::consts::LN_2).exp()
    }

    pub fn receive_event(&mut self, ev: SynthEvent) {
        match ev.kind {
            SynthEventKind::NoteOn if ev.velocity > 0.0 => self.note_on(ev.note, ev.velocity),
            SynthEventKind::NoteOn | SynthEventKind::NoteOff => self.note_off(ev.note),
            SynthEventKind::PitchBend(v) => self.set_bend(v),
            _ => {}
        }
    }

    fn note_on(&mut self, note: u8, vel: f32) {
        self.age = self.age.wrapping_add(1);
        // Reuse a voice already on this note, else a free one, else steal the
        // oldest releasing one, else the overall oldest.
        let idx = {
            let live = &self.voices[..self.cap];
            if let Some(i) = live.iter().position(|v| v.active && v.note == note) {
                i
            } else if let Some(i) = live.iter().position(|v| !v.active) {
                i
            } else {
                let releasing = live
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| v.ops.iter().all(|o| o.stage == Stage::Release))
                    .min_by_key(|(_, v)| v.age);
                match releasing {
                    Some((i, _)) => i,
                    None => live
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, v)| v.age)
                        .map(|(i, _)| i)
                        .unwrap_or(0),
                }
            }
        };
        let v = &mut self.voices[idx];
        // Retriggering a SOUNDING voice (same-note reuse or steal of a
        // still-ringing slot) must not hard-cut the envelope to zero —
        // that discontinuity is the measured retrigger click. Keep each
        // op's env/phase (both continuous) and the op-3 feedback history
        // (continuous with env) and retarget the envelope to Attack from
        // its current level, DX7-keydown style. Fresh slots keep the
        // full reset, so their envs still rise from 0.
        if !v.active {
            *v = Voice::EMPTY;
            v.active = true;
        }
        v.note = note;
        v.vel = vel.clamp(0.0, 1.0);
        v.freq = midi_to_frequency(note);
        v.age = self.age;
        // Subtle deterministic spread so chords don't sum dead-center.
        let pan = ((idx % 3) as f32 - 1.0) * 0.22;
        let angle = (pan + 1.0) * 0.5 * core::f32::consts::FRAC_PI_2;
        v.pan_l = angle.cos();
        v.pan_r = angle.sin();
        Self::retune(&self.patch, self.sr, self.bend, v);
        for op in v.ops.iter_mut() {
            op.stage = Stage::Attack;
            op.env_step = op.a_inc;
        }
    }

    fn note_off(&mut self, note: u8) {
        for v in self.voices.iter_mut() {
            if v.active && v.note == note {
                for op in v.ops.iter_mut() {
                    if op.stage != Stage::Idle {
                        op.stage = Stage::Release;
                        op.r_dec = op.env / (op.r_sec * self.sr).max(1.0);
                        op.env_step = -op.r_dec;
                    }
                }
            }
        }
    }

    fn set_bend(&mut self, bend: f32) {
        self.bend = bend.clamp(-1.0, 1.0);
        let mult = self.bend_mult();
        let ratios = self.patch.op_ratio.map(|r| RATIOS[r.min(15) as usize]);
        for v in self.voices.iter_mut().filter(|v| v.active) {
            for (i, op) in v.ops.iter_mut().enumerate() {
                op.inc = Self::turns_to_u32(v.freq * mult * ratios[i] / self.sr);
            }
        }
    }

    /// Per-sample entry point — audio is produced one CHUNK at a time by
    /// `render_chunk` and doled out here; callers and the firmware's
    /// BlockRenderer stay unchanged.
    #[inline]
    pub fn next_sample_stereo(&mut self) -> StereoSample {
        if self.buf_pos == CHUNK {
            self.render_chunk();
            self.buf_pos = 0;
        }
        let s = self.buf[self.buf_pos];
        self.buf_pos += 1;
        s
    }

    /// Render CHUNK samples into `self.buf`. Op-major layout: each live
    /// operator renders its whole chunk in a tight loop with phase/env in
    /// locals — the ~150 cyc/sample the sample-major loop spent reloading
    /// OpState fields and branching is the win. Per-sample math is
    /// unchanged; envelope stage transitions run once per chunk.
    #[link_section = ".iram1.text"]
    fn render_chunk(&mut self) {
        // Hoist the algorithm's fields out of .rodata — ALGS lives in
        // flash, and a dcache miss under Wi-Fi bus contention costs
        // ~100-200 cycles per access × every op × every sample.
        let mods = ALGS[self.patch.algorithm.min(ALGS.len() - 1)].mods;
        let carriers = ALGS[self.patch.algorithm.min(ALGS.len() - 1)].carriers;
        let norm = ALGS[self.patch.algorithm.min(ALGS.len() - 1)].norm;
        // Quadratic taper: the musical feedback zone lives in the low
        // half of the slider; linear mapping crammed it into ~10%.
        let fb_param = self.patch.feedback.clamp(0.0, 1.0);
        let fb = fb_param * fb_param * FB_MAX_TURNS;
        let do_fb = fb > 0.0;
        // Op 3 (the feedback op) never has PM sources in ALGS — the fb
        // loop below relies on that to stay branch-free.
        debug_assert_eq!(mods[OPS - 1], [NONE, NONE]);
        let mut mix = [StereoSample::ZERO; CHUNK];
        for v in self.voices[..self.cap].iter_mut() {
            if !v.active {
                continue;
            }
            // Per-op chunk buffers — modulators are rendered before the
            // ops that read them (descending index). 1 KB stack, same rule
            // as the inline voice pool.
            let mut obuf = [[0.0f32; CHUNK]; OPS];
            // Pass 1: samples 0..CHUNK-1 with the stages as they were when
            // the chunk began. The original loop evaluated stage
            // transitions on every 64th sample (index ≡ CHUNK-1), so the
            // stage machine runs between the two passes — same sample
            // indices as before, zero drift vs the golden engine.
            let mut live = [false; OPS];
            let mut live_any = false;
            for (i, op) in v.ops.iter_mut().enumerate() {
                // Idle ops contribute nothing; level==0 ops produce out=0
                // (nothing as carrier OR modulator input); env<-66dB means
                // inaudible — all three skip the LUT read + math entirely.
                live[i] = !(matches!(op.stage, Stage::Idle)
                    || op.level <= 0.0
                    || (op.env < 0.0005 && !matches!(op.stage, Stage::Attack)));
                live_any |= live[i];
            }
            if !live_any {
                v.active = false;
                continue;
            }
            for i in (0..OPS).rev() {
                if live[i] {
                    Self::render_op_span(
                        &mut v.ops[i],
                        self.lut,
                        &mut obuf,
                        i,
                        mods[i],
                        &live,
                        fb,
                        do_fb,
                        0..CHUNK - 1,
                    );
                }
            }
            // Envelope stage transitions — the pre-refactor "tick" slot,
            // i.e. the last sample of each chunk.
            for op in v.ops.iter_mut() {
                match op.stage {
                    Stage::Attack if op.env >= 1.0 => {
                        op.env = 1.0;
                        op.stage = Stage::Decay;
                        op.env_step = -op.d_dec;
                    }
                    Stage::Decay if op.env <= op.sus => {
                        op.env = op.sus;
                        // sus==0 ops are done — Idle frees them (zombie
                        // voices otherwise sit at env=0 forever, still
                        // burning polyphony and per-sample cost).
                        op.stage = if op.sus > 0.0 {
                            Stage::Sustain
                        } else {
                            Stage::Idle
                        };
                        op.env_step = 0.0;
                    }
                    Stage::Release if op.env <= 0.0 => {
                        op.env = 0.0;
                        op.stage = Stage::Idle;
                        op.env_step = 0.0;
                    }
                    _ => {}
                }
            }
            // Pass 2: the boundary sample under the post-transition state.
            // Transitions can only kill ops (never revive them), so a
            // freshly-idle op keeps its zeroed slot and feeds silence.
            let mut live2 = [false; OPS];
            let mut live2_any = false;
            for (i, op) in v.ops.iter_mut().enumerate() {
                live2[i] = !(matches!(op.stage, Stage::Idle)
                    || op.level <= 0.0
                    || (op.env < 0.0005 && !matches!(op.stage, Stage::Attack)));
                live2_any |= live2[i];
            }
            for i in (0..OPS).rev() {
                if live2[i] {
                    Self::render_op_span(
                        &mut v.ops[i],
                        self.lut,
                        &mut obuf,
                        i,
                        mods[i],
                        &live2,
                        fb,
                        do_fb,
                        CHUNK - 1..CHUNK,
                    );
                }
            }
            if !live2_any {
                v.active = false;
            }
            // Static gain staging — no dynamic bus ducking (audibly pumps
            // on sustained chords; learned on the subtractive engine too).
            // -9 dB per-voice headroom + 1/√n carrier normalization.
            // Velocity is quadratic with a small floor: soft playing is
            // ~17 dB down from full instead of ~12, so ghost notes ghost.
            let g = 0.30
                * norm
                * (0.15 + 0.85 * v.vel * v.vel)
                * self.patch.master_volume;
            let gl = g * v.pan_l;
            let gr = g * v.pan_r;
            let mut acc = [0.0f32; CHUNK];
            let mut first = true;
            for i in 0..OPS {
                if live[i] && carriers & (1 << i) != 0 {
                    if first {
                        acc.copy_from_slice(&obuf[i]);
                        first = false;
                    } else {
                        for k in 0..CHUNK {
                            acc[k] += obuf[i][k];
                        }
                    }
                }
            }
            for k in 0..CHUNK {
                mix[k].left += acc[k] * gl;
                mix[k].right += acc[k] * gr;
            }
        }
        // Global FX — gated so a disabled effect costs nothing.
        if self.chorus_on {
            self.chorus.process_block(&mut mix);
        }
        if self.delay_on {
            self.delay.process_block(&mut mix);
        }
        // Output soft clip — loud chords otherwise exceed 1.0 and
        // hard-clip on i16 conversion. Signals under the 0.90 knee pass
        // through bit-identical; peaks fold (same knee as the
        // subtractive engine's output stage).
        for s in mix.iter_mut() {
            s.left = soft_clip(s.left);
            s.right = soft_clip(s.right);
        }
        self.buf = mix;
    }

    /// Render `op` over `range` samples into `obuf[i]`. Hot fields are
    /// copied to locals for the span and stored back after — no per-sample
    /// OpState loads/stores. `srcs` are the already-rendered higher op
    /// buffers (ALGS only feeds higher indices into lower ones).
    /// Separate inner loops per modulation shape keep the spans branch-free.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn render_op_span(
        op: &mut OpState,
        lut: &[f32],
        obuf: &mut [[f32; CHUNK]; OPS],
        i: usize,
        [m0, m1]: [u8; 2],
        live: &[bool; OPS],
        fb: f32,
        do_fb: bool,
        range: core::ops::Range<usize>,
    ) {
        let (lo, hi) = (range.start, range.end);
        let (dst, srcs) = obuf[i..].split_first_mut().unwrap();
        let src = |m: u8| -> Option<&[f32; CHUNK]> {
            if m != NONE && live[m as usize] {
                Some(&srcs[m as usize - i - 1])
            } else {
                None
            }
        };
        let b0 = src(m0);
        let b1 = src(m1);
        let mut phase = op.phase;
        let inc = op.inc;
        let mut env = op.env;
        let env_step = op.env_step;
        let level = op.level;
        if i == OPS - 1 && do_fb {
            // Yamaha-style loop: two-sample average (delays the chaos
            // threshold ~2×) on the post-envelope tap, so feedback decays
            // with the note instead of ringing.
            let mut p1 = op.prev_out;
            let mut p2 = op.prev_out2;
            for k in lo..hi {
                env = (env + env_step).clamp(0.0, 1.0);
                let fb_in = (p1 + p2) * 0.5;
                let p = phase.wrapping_add(Self::pm_to_u32(fb * fb_in));
                let s = Self::sine_u32(lut, p);
                p2 = p1;
                p1 = s * env;
                dst[k] = s * env * level;
                phase = phase.wrapping_add(inc);
            }
            op.prev_out = p1;
            op.prev_out2 = p2;
        } else if let (Some(b0), Some(b1)) = (b0, b1) {
            // Two samples per iteration: the FPU-latency-bound dependent
            // chain (load → trunc.s → LUT loads → lerp) stalls ~90 cycles
            // per sample; two independent chains interleave the stalls.
            // Math/order per sample is identical — bit-identical output.
            let inc2 = inc.wrapping_add(inc);
            let mut k = lo;
            while k + 1 < hi {
                let env0 = (env + env_step).clamp(0.0, 1.0);
                let env1 = (env0 + env_step).clamp(0.0, 1.0);
                env = env1;
                let pm0 = (b0[k] + b1[k]) * MOD_DEPTH;
                let pm1 = (b0[k + 1] + b1[k + 1]) * MOD_DEPTH;
                let p0 = phase.wrapping_add(Self::pm_to_u32(pm0));
                let ph1 = phase.wrapping_add(inc);
                let p1 = ph1.wrapping_add(Self::pm_to_u32(pm1));
                let s0 = Self::sine_u32(lut, p0);
                let s1 = Self::sine_u32(lut, p1);
                dst[k] = s0 * env0 * level;
                dst[k + 1] = s1 * env1 * level;
                phase = phase.wrapping_add(inc2);
                k += 2;
            }
            if k < hi {
                env = (env + env_step).clamp(0.0, 1.0);
                let pm = (b0[k] + b1[k]) * MOD_DEPTH;
                let p = phase.wrapping_add(Self::pm_to_u32(pm));
                let s = Self::sine_u32(lut, p);
                dst[k] = s * env * level;
                phase = phase.wrapping_add(inc);
            }
        } else if let Some(b0) = b0.or(b1) {
            let inc2 = inc.wrapping_add(inc);
            let mut k = lo;
            while k + 1 < hi {
                let env0 = (env + env_step).clamp(0.0, 1.0);
                let env1 = (env0 + env_step).clamp(0.0, 1.0);
                env = env1;
                let pm0 = b0[k] * MOD_DEPTH;
                let pm1 = b0[k + 1] * MOD_DEPTH;
                let p0 = phase.wrapping_add(Self::pm_to_u32(pm0));
                let ph1 = phase.wrapping_add(inc);
                let p1 = ph1.wrapping_add(Self::pm_to_u32(pm1));
                let s0 = Self::sine_u32(lut, p0);
                let s1 = Self::sine_u32(lut, p1);
                dst[k] = s0 * env0 * level;
                dst[k + 1] = s1 * env1 * level;
                phase = phase.wrapping_add(inc2);
                k += 2;
            }
            if k < hi {
                env = (env + env_step).clamp(0.0, 1.0);
                let pm = b0[k] * MOD_DEPTH;
                let p = phase.wrapping_add(Self::pm_to_u32(pm));
                let s = Self::sine_u32(lut, p);
                dst[k] = s * env * level;
                phase = phase.wrapping_add(inc);
            }
        } else {
            let inc2 = inc.wrapping_add(inc);
            let mut k = lo;
            while k + 1 < hi {
                let env0 = (env + env_step).clamp(0.0, 1.0);
                let env1 = (env0 + env_step).clamp(0.0, 1.0);
                env = env1;
                let s0 = Self::sine_u32(lut, phase);
                let s1 = Self::sine_u32(lut, phase.wrapping_add(inc));
                dst[k] = s0 * env0 * level;
                dst[k + 1] = s1 * env1 * level;
                phase = phase.wrapping_add(inc2);
                k += 2;
            }
            if k < hi {
                env = (env + env_step).clamp(0.0, 1.0);
                let s = Self::sine_u32(lut, phase);
                dst[k] = s * env * level;
                phase = phase.wrapping_add(inc);
            }
        }
        op.phase = phase;
        op.env = env;
        op.out = dst[hi - 1];
    }

    /// Apply a full preset: patch params + live voice retune (ratio/level
    /// take effect immediately; envelopes apply on the next note).
    pub fn apply_preset(&mut self, p: &crate::presets::FmPreset) {
        self.patch.algorithm = p.algorithm.min(7) as usize;
        self.patch.feedback = p.feedback.clamp(0.0, 1.0);
        for (i, o) in p.ops.iter().enumerate() {
            self.patch.op_ratio[i] = o.ratio;
            self.patch.op_level[i] = o.level;
            self.patch.op_attack[i] = o.attack;
            self.patch.op_decay[i] = o.decay;
            self.patch.op_sustain[i] = o.sustain;
            self.patch.op_release[i] = o.release;
        }
        self.patch.master_volume = p.master_volume.clamp(0.0, 1.0);
        for v in self.voices.iter_mut().filter(|v| v.active) {
            Self::retune(&self.patch, self.sr, self.bend, v);
        }
    }

    pub fn set_param(&mut self, param: FmParam, v: f32) {
        let p = &mut self.patch;
        match param {
            FmParam::Algorithm => p.algorithm = (v as usize).min(ALGS.len() - 1),
            FmParam::Feedback => p.feedback = v.clamp(0.0, 1.0),
            FmParam::OpRatio(i) => {
                let i = (i as usize).min(OPS - 1);
                p.op_ratio[i] = (v as u8).min(15);
                let mult = self.bend_mult();
                let ratio = self.ratio(i);
                for voice in self.voices.iter_mut().filter(|v| v.active) {
                    voice.ops[i].inc = Self::turns_to_u32(voice.freq * mult * ratio / self.sr);
                }
            }
            FmParam::OpLevel(i) => {
                p.op_level[(i as usize).min(OPS - 1)] = v.clamp(0.0, 1.0);
                for voice in self.voices.iter_mut().filter(|v| v.active) {
                    voice.ops[(i as usize).min(OPS - 1)].level = v.clamp(0.0, 1.0);
                }
            }
            FmParam::OpAttack(i) => {
                let i = (i as usize).min(OPS - 1);
                p.op_attack[i] = v.clamp(0.0, 1.0);
                let inc = 1.0 / (env_secs(v) * self.sr);
                for voice in self.voices.iter_mut().filter(|v| v.active) {
                    voice.ops[i].a_inc = inc;
                }
            }
            FmParam::OpDecay(i) => {
                let i = (i as usize).min(OPS - 1);
                p.op_decay[i] = v.clamp(0.0, 1.0);
                let dec = (1.0 - p.op_sustain[i]) / (env_secs(v) * self.sr);
                for voice in self.voices.iter_mut().filter(|v| v.active) {
                    voice.ops[i].d_dec = dec;
                }
            }
            FmParam::OpSustain(i) => {
                let i = (i as usize).min(OPS - 1);
                p.op_sustain[i] = v.clamp(0.0, 1.0);
                let sus = p.op_sustain[i];
                let dec = (1.0 - sus) / (env_secs(p.op_decay[i]) * self.sr);
                for voice in self.voices.iter_mut().filter(|v| v.active) {
                    voice.ops[i].sus = sus;
                    voice.ops[i].d_dec = dec;
                }
            }
            FmParam::OpRelease(i) => {
                let i = (i as usize).min(OPS - 1);
                p.op_release[i] = v.clamp(0.0, 1.0);
                for voice in self.voices.iter_mut().filter(|v| v.active) {
                    voice.ops[i].r_sec = env_secs(v);
                }
            }
            FmParam::MasterVolume => p.master_volume = v.clamp(0.0, 1.0),
            FmParam::VoiceCap => self.set_voice_cap(v as usize),
            FmParam::Bpm => self.set_bpm(v),
            FmParam::ChorusOn => {
                let on = v >= 0.5;
                if on && !self.chorus_on {
                    // Off→on: drop stale buffer content before it replays.
                    self.chorus.reset();
                }
                self.chorus_on = on;
            }
            FmParam::ChorusRate => self.chorus.set_rate(v.clamp(0.1, 5.0)),
            FmParam::ChorusDepth => self.chorus.set_depth(v.clamp(0.0, 10.0)),
            FmParam::ChorusMix => self.chorus.set_mix(v.clamp(0.0, 1.0)),
            FmParam::DelayOn => {
                let on = v >= 0.5;
                if on && !self.delay_on {
                    self.delay.reset();
                }
                self.delay_on = on;
            }
            FmParam::DelayTime => self.delay.set_delay_time(v.clamp(0.02, 1.5)),
            FmParam::DelayFeedback => self.delay.set_feedback(v.clamp(0.0, 0.85)),
            FmParam::DelayMix => self.delay.set_mix(v.clamp(0.0, 1.0)),
            // DX7-only params (full-fidelity web editor): no-op on the
            // 4-op engine — they map to Dx7Param in dx7_param_from_fm.
            _ => {}
        }
    }

    pub fn apply_patch(&mut self, patch: FmPatch) {
        self.patch = patch;
    }

    pub fn set_master_volume(&mut self, v: f32) {
        self.patch.master_volume = v.clamp(0.0, 1.0);
    }
    pub fn set_bpm(&mut self, bpm: f32) {
        self.bpm = bpm.clamp(20.0, 300.0);
        self.delay.set_bpm(bpm); // harmless — tempo sync stays off
    }
    pub fn bpm(&self) -> f32 {
        self.bpm
    }
    pub fn set_voice_cap(&mut self, n: usize) {
        self.cap = n.clamp(1, self.voices.len());
    }
    pub fn active_voice_count(&self) -> usize {
        self.voices[..self.cap].iter().filter(|v| v.active).count()
    }

    /// Governor hook: fade the quietest voice (release stage) and report it.
    pub fn shed_voice(&mut self) -> Option<u8> {
        let idx = self.voices[..self.cap]
            .iter()
            .enumerate()
            .filter(|(_, v)| v.active)
            .min_by(|(_, a), (_, b)| {
                let ea: f32 = a.ops.iter().map(|o| o.env).sum();
                let eb: f32 = b.ops.iter().map(|o| o.env).sum();
                ea.partial_cmp(&eb).unwrap_or(core::cmp::Ordering::Equal)
            })
            .map(|(i, _)| i)?;
        let v = &mut self.voices[idx];
        let note = v.note;
        for op in v.ops.iter_mut() {
            op.stage = Stage::Release;
            op.r_dec = op.env / (0.15 * self.sr).max(1.0); // ~150 ms forced fade
            op.env_step = -op.r_dec;
        }
        Some(note)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presets::factory_bank;

    fn render_n(e: &mut FmEngine, n: usize) -> f32 {
        let mut peak = 0.0f32;
        for _ in 0..n {
            let s = e.next_sample_stereo();
            peak = peak.max(s.left.abs()).max(s.right.abs());
        }
        peak
    }

    #[test]
    fn note_on_produces_audio_and_note_off_releases() {
        let mut e = FmEngine::new(6, 44100);
        e.apply_preset(&factory_bank()[0]);
        e.receive_event(SynthEvent::note_on_midi(60, 120));
        let peak = render_n(&mut e, 44100 / 10);
        assert!(peak > 0.05, "expected audible output, peak={peak}");
        e.receive_event(SynthEvent::note_off(60));
        render_n(&mut e, 44100);
        assert_eq!(e.active_voice_count(), 0, "voice should have released");
    }

    #[test]
    fn every_algorithm_renders_nonzero() {
        let bank = factory_bank();
        for alg in 0..8 {
            let mut e = FmEngine::new(4, 44100);
            let mut p = bank[0].clone();
            p.algorithm = alg;
            p.ops.iter_mut().for_each(|o| o.level = 0.8);
            e.apply_preset(&p);
            e.receive_event(SynthEvent::note_on_midi(64, 127));
            let peak = render_n(&mut e, 4410);
            assert!(peak > 0.01, "algorithm {alg} produced silence");
        }
    }

    #[test]
    fn carrier_sum_normalization_bounds_worst_case() {
        // Worst case: 4-carrier algorithm, every op at level 1.0, full
        // velocity, master 1.0 — must stay under the 0.9 soft-clip knee.
        let mut e = FmEngine::new(1, 44100);
        let mut p = factory_bank()[0].clone();
        p.algorithm = 7; // Additive
        p.master_volume = 1.0;
        p.ops.iter_mut().for_each(|o| {
            o.level = 1.0;
            o.attack = 0.0;
        });
        e.apply_preset(&p);
        e.receive_event(SynthEvent::note_on_midi(60, 127));
        let peak = render_n(&mut e, 44100);
        assert!(peak > 0.3, "additive patch went quiet: peak={peak}");
        assert!(peak < 0.9, "additive patch crosses the clip knee: peak={peak}");
    }

    #[test]
    fn velocity_curve_widens_dynamic_response() {
        let mut e = FmEngine::new(1, 44100);
        let mut p = factory_bank()[0].clone();
        p.ops.iter_mut().for_each(|o| o.attack = 0.0);
        e.apply_preset(&p);
        e.receive_event(SynthEvent::note_on_midi(60, 127));
        let loud = render_n(&mut e, 44100 / 5);
        e.receive_event(SynthEvent::note_off(60));
        render_n(&mut e, 44100); // release fully
        e.receive_event(SynthEvent::note_on_midi(60, 30));
        let soft = render_n(&mut e, 44100 / 5);
        assert!(soft > 0.001, "low velocity went silent: soft={soft}");
        assert!(loud / soft > 3.0, "dynamic range too narrow: {loud}/{soft}");
    }

    #[test]
    fn polyphony_sum_stays_bounded() {
        // Static staging: 4 full-tilt additive voices must stay under the
        // pre-norm worst case (~2.8) — the dimmer is per-voice, no ducking.
        let mut e = FmEngine::new(4, 44100);
        let mut p = factory_bank()[0].clone();
        p.algorithm = 7; // Additive — worst case
        p.master_volume = 1.0;
        p.ops.iter_mut().for_each(|o| {
            o.level = 1.0;
            o.attack = 0.0;
            o.sustain = 1.0;
        });
        e.apply_preset(&p);
        for n in [60, 64, 67, 71] {
            e.receive_event(SynthEvent::note_on_midi(n, 127));
        }
        let four = render_n(&mut e, 44100 / 5);
        assert!(four > 0.3, "chord went quiet: {four}");
        assert!(four < 2.1, "4-voice additive chord unbounded: {four}");
    }

    #[test]
    fn feedback_changes_output_and_stays_finite() {
        let mut e = FmEngine::new(1, 44100);
        let mut p = factory_bank()[0].clone();
        p.ops.iter_mut().for_each(|o| o.attack = 0.0);
        e.apply_preset(&p);
        e.receive_event(SynthEvent::note_on_midi(60, 127));
        let dry = render_n(&mut e, 22050);
        e.receive_event(SynthEvent::note_off(60));
        render_n(&mut e, 44100);
        e.set_param(FmParam::Feedback, 0.5);
        e.receive_event(SynthEvent::note_on_midi(60, 127));
        let wet = render_n(&mut e, 22050);
        assert!(wet.is_finite() && wet < 2.0, "feedback blew up: wet={wet}");
        assert!((wet - dry).abs() > 0.001, "feedback inaudible: {dry} vs {wet}");
        e.set_param(FmParam::Feedback, 1.0);
        render_n(&mut e, 22050);
        let maxed = render_n(&mut e, 22050);
        assert!(maxed.is_finite(), "maxed feedback diverged");
    }

    #[test]
    fn voice_cap_and_shedding_bound_polyphony() {
        let mut e = FmEngine::new(6, 44100);
        e.set_voice_cap(2);
        for n in [60, 64, 67, 72] {
            e.receive_event(SynthEvent::note_on_midi(n, 100));
        }
        assert_eq!(e.active_voice_count(), 2); // cap bounds allocation
        let shed = e.shed_voice().unwrap();
        assert!(e.active_voice_count() >= 2);
        assert!([60, 64, 67, 72].contains(&shed));
    }

    #[test]
    fn pitch_bend_shifts_phase_increment() {
        let mut e = FmEngine::new(2, 44100);
        e.receive_event(SynthEvent::note_on_midi(60, 100));
        let inc_before = e.voices[0].ops[0].inc;
        e.receive_event(SynthEvent::pitch_bend(1.0));
        let inc_after = e.voices[0].ops[0].inc;
        let ratio = inc_after as f64 / inc_before as f64;
        assert!((ratio - 2f64.powf(2.0 / 12.0)).abs() < 0.01, "ratio={ratio}");
    }

    #[test]
    fn param_changes_apply_live() {
        let mut e = FmEngine::new(2, 44100);
        e.set_param(FmParam::MasterVolume, 0.0);
        e.receive_event(SynthEvent::note_on_midi(60, 127));
        assert_eq!(render_n(&mut e, 4410), 0.0);
        e.set_param(FmParam::MasterVolume, 1.0);
        e.set_param(FmParam::OpLevel(0), 1.0);
        e.set_param(FmParam::Algorithm, 7.0);
        assert!(render_n(&mut e, 4410) > 0.0);
    }

    #[test]
    fn warm_pad_sustains_audibly() {
        // Ex-tests/padtest.rs: Warm Pad must still be audible in its
        // sustain window after 2 s with 5 voices held.
        let mut e = FmEngine::new(6, 44100);
        e.apply_preset(&factory_bank()[5]);
        for n in [60u8, 64, 67, 72, 76] {
            e.receive_event(SynthEvent::note_on_midi(n, 108));
        }
        let mut peak_sus = 0.0f32;
        for i in 0..(44100 * 3) {
            let s = e.next_sample_stereo();
            if i > 44100 * 2 {
                peak_sus = peak_sus.max(s.left.abs());
            }
        }
        assert!(peak_sus > 0.01, "sustain is near-silent: {peak_sus}");
    }

    #[test]
    fn fx_off_is_bit_identical() {
        let bank = factory_bank();
        let mut a = FmEngine::new(6, 44100);
        let mut b = FmEngine::new(6, 44100);
        a.apply_preset(&bank[0]);
        b.apply_preset(&bank[0]);
        b.set_param(FmParam::ChorusOn, 0.0);
        b.set_param(FmParam::DelayOn, 0.0);
        a.receive_event(SynthEvent::note_on_midi(60, 110));
        b.receive_event(SynthEvent::note_on_midi(60, 110));
        for i in 0..4096 {
            let sa = a.next_sample_stereo();
            let sb = b.next_sample_stereo();
            assert_eq!(sa.left, sb.left, "sample {i} left diverged");
            assert_eq!(sa.right, sb.right, "sample {i} right diverged");
        }
    }

    #[test]
    fn delay_produces_echo_tail() {
        let mut e = FmEngine::new(1, 44100);
        let mut p = factory_bank()[0].clone();
        // Minimum release so the dry voice dies fast after note_off.
        p.ops.iter_mut().for_each(|o| {
            o.attack = 0.0;
            o.release = 0.0;
        });
        e.apply_preset(&p);
        e.set_param(FmParam::DelayOn, 1.0);
        e.set_param(FmParam::DelayMix, 0.5);
        e.set_param(FmParam::DelayTime, 0.05);
        e.receive_event(SynthEvent::note_on_midi(60, 120));
        // ~10 ms of note, then release.
        render_n(&mut e, 441);
        e.receive_event(SynthEvent::note_off(60));
        // Let the dry signal die (~1 ms release = env_secs(0)), keep echoing.
        let mut peak = 0.0f32;
        let mut tail_peak = 0.0f32;
        for i in 0..8820 {
            // 0..0.2 s: first 0.05 s may still hold dry; 0.1..0.2 s is echo-only.
            let s = e.next_sample_stereo();
            assert!(s.left.is_finite() && s.right.is_finite(), "sample {i} NaN");
            assert!(s.left.abs() < 2.0 && s.right.abs() < 2.0, "sample {i} clipped");
            let m = s.left.abs().max(s.right.abs());
            if i >= 4410 {
                tail_peak = tail_peak.max(m);
            }
            peak = peak.max(m);
        }
        assert!(peak > 0.01, "no output at all: {peak}");
        assert!(tail_peak > 0.0, "no echo tail after dry signal: {tail_peak}");
    }

    #[test]
    fn fx_reenable_clears_old_echoes() {
        let mut e = FmEngine::new(1, 44100);
        e.apply_preset(&factory_bank()[0]);
        e.set_param(FmParam::DelayOn, 1.0);
        e.set_param(FmParam::DelayMix, 0.5);
        e.set_param(FmParam::DelayTime, 0.05);
        e.receive_event(SynthEvent::note_on_midi(60, 120));
        render_n(&mut e, 22050); // fill the delay line
        e.receive_event(SynthEvent::note_off(60));
        e.set_param(FmParam::DelayOn, 0.0);
        render_n(&mut e, 44100); // render silence with FX off
        e.set_param(FmParam::DelayOn, 1.0); // re-enable: buffers must be clear
        for i in 0..256 {
            let s = e.next_sample_stereo();
            assert!(
                s.left.abs() < 1e-4 && s.right.abs() < 1e-4,
                "sample {i} replayed old echo: {s:?}"
            );
        }
    }

    #[test]
    fn retrigger_has_no_hard_cut() {
        // Envelope continuation: retriggering a sounding note keeps env
        // and phase continuous, so the largest sample-to-sample step
        // after the second note_on must stay within the first attack's
        // own slew (×1.2). Before the fix the env cut to zero produced
        // a discontinuity of ~the sounding level.
        let mut e = FmEngine::new(6, 44100);
        e.apply_preset(&factory_bank()[5]); // Warm Pad — sustaining
        e.receive_event(SynthEvent::note_on_midi(60, 127));
        let mut prev = e.next_sample_stereo();
        let mut attack_delta = 0.0f32;
        for _ in 0..256 {
            let s = e.next_sample_stereo();
            attack_delta = attack_delta
                .max((s.left - prev.left).abs())
                .max((s.right - prev.right).abs());
            prev = s;
        }
        assert!(attack_delta > 0.0, "attack produced no slope at all");
        // Warm Pad's attack is ~0.4 s, so the early-attack slew is far
        // below the sounding note's own oscillator slew — the fair bound
        // is the max step the RINGING note already makes, measured over
        // a window long enough to cover full waveform periods. A hard
        // cut to env=0 lands at ~full amplitude, >10x that.
        let mut sounding_delta = 0.0f32;
        for _ in 0..(44100 - 257 - 4096) {
            prev = e.next_sample_stereo();
        }
        for _ in 0..4096 {
            let s = e.next_sample_stereo();
            sounding_delta = sounding_delta
                .max((s.left - prev.left).abs())
                .max((s.right - prev.right).abs());
            prev = s;
        }
        e.receive_event(SynthEvent::note_on_midi(60, 127));
        let mut retrigger_delta = 0.0f32;
        for _ in 0..64 {
            let s = e.next_sample_stereo();
            retrigger_delta = retrigger_delta
                .max((s.left - prev.left).abs())
                .max((s.right - prev.right).abs());
            prev = s;
        }
        assert!(
            retrigger_delta < sounding_delta * 1.2,
            "retrigger hard-cut: post-retrigger delta {retrigger_delta} \
             vs sounding delta {sounding_delta} (attack delta {attack_delta})"
        );
    }

    #[test]
    fn chord_peaks_fold_softly() {
        // 8-note FM Bass chord at full velocity exceeded 1.0 peak before
        // the output soft clip — the engine now folds peaks under the
        // ceiling instead of hard-clipping on i16 conversion.
        let mut e = FmEngine::new(12, 44100);
        e.apply_preset(&factory_bank()[2]); // FM Bass
        for n in [48u8, 52, 55, 60, 64, 67, 72, 76] {
            e.receive_event(SynthEvent::note_on_midi(n, 127));
        }
        for i in 0..(44100 / 20) {
            // first 50 ms
            let s = e.next_sample_stereo();
            assert!(
                s.left.abs() <= 1.0 + 1e-6 && s.right.abs() <= 1.0 + 1e-6,
                "sample {i} exceeds ceiling: {s:?}"
            );
        }
    }
}
