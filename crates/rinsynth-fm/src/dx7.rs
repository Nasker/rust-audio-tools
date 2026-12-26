//! DX7-compatible 6-operator FM engine.
//!
//! Faithful port of the "msfa" DX7 emulation's control-rate math and
//! operator-kernel semantics. Original sources:
//!
//!   Copyright 2012 Google Inc.
//!   Copyright 2016-2025 Pascal Gauthier.
//!
//!   Licensed under the Apache License, Version 2.0 (the "License");
//!   you may not use this file except in compliance with the License.
//!   You may obtain a copy of the License at
//!       http://www.apache.org/licenses/LICENSE-2.0
//!   Unless required by applicable law or agreed to in writing, software
//!   distributed under the License is distributed on an "AS IS" BASIS,
//!   WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//!   See the License for the specific language governing permissions and
//!   limitations under the License.
//!
//! Ported pieces (msfa file → here):
//!   env.cc          → `Dx7Env` (log-domain 4-rate/4-level EG, i32 verbatim,
//!                     including the ACCURATE_ENVELOPE static-count path)
//!   pitchenv.cc     → `PitchEnv`
//!   lfo.cc          → `Lfo` (engine-global, one per `Dx7Engine`)
//!   dx7note.cc      → `Dx7VoiceState::note_init` / `render_chunk` control
//!                     section (ScaleVelocity/ScaleRate/ScaleCurve/
//!                     ScaleLevel/osc_freq, pitch-mod + amp-mod math)
//!   fm_core.cc      → `DX7_ALGORITHMS` flag table + the `has_contents` /
//!                     `kLevelThresh` dispatch in `render_chunk`
//!   fm_op_kernel.cc → `op_pure` / `op_mod` / `op_fb` kernel semantics
//!   freqlut.cc      → logfreq→phase-delta conversion (done in f32 at
//!                     control rate instead of the Q24 LUT)
//!
//! Unit conventions vs msfa:
//!   * msfa phase is int32 with 2^24 = 1 turn; op output is
//!     `Sin::lookup (Q24 amplitude) * gain (Q24) >> 24`, i.e. "turns" —
//!     a modulator's output value is added directly into the carrier's
//!     phase. Here phase is u32 (2^32 = 1 turn) and buses are f32 in
//!     turns, so `pm_to_u32(bus_sample)` performs exactly the msfa
//!     "add input to phase" operation.
//!   * msfa `freq` is the Freqlut phase delta per sample in Q24-turn
//!     units; here `inc` is the same delta in u32-turn units
//!     (`freq_hz * 2^32 / sample_rate`).
//!   * Op gain: `gain = 2^((level_in - 14*2^24)/2^24)` computed with
//!     `exp2f` once per chunk per op (msfa's `gain2`); `gain_out` carries
//!     the previous chunk's gain (`gain1`) and the kernel ramps linearly
//!     `(g2-g1)/64` — same as msfa's `dgain`.
//!   * kLevelThresh 1120 in Q24 == 1120/2^24 in f32 gain units.
//!
//! Operator index order follows msfa: ops are processed 0..5 and
//! index 0 corresponds to DX7 OP6 (the first 17-byte op block in packed
//! sysex data).

use crate::engine::{FmParam, RATIOS};
use rinsynth_dsp::embedded::soft_clip;
use rinsynth_dsp::{Chorus, Delay, Distortion, Effect, Reverb};
use rinsynth_model::effects::DistortionType;
use rinsynth_model::event::{SynthEvent, SynthEventKind};
use rinsynth_model::types::StereoSample;

/// Six DX7 operators per voice.
pub const DX7_OPS: usize = 6;
const LUT_SIZE: usize = 2048;
/// msfa LG_N=6 / N=64 — matches the 4-op engine's chunk granularity.
const CHUNK: usize = 64;
const LG_N: i32 = 6;
/// Inline voice pool — same rule as the 4-op engine (no heap in voices).
const VOICE_POOL: usize = 12;
static LUT: std::sync::OnceLock<[f32; LUT_SIZE]> = std::sync::OnceLock::new();
/// fm_core.cc `kLevelThresh` in f32 gain units (1120 / 2^24).
const LEVEL_THRESH: f32 = 1120.0 / 16777216.0;
const BEND_SEMITONES: f32 = 2.0;
/// Q24 logfreq units per bend unit: ±2 semitones over ±1.0.
const BEND_Q24: f32 = 16777216.0 * BEND_SEMITONES / 12.0;
/// Live-param slew times: the master gain (patch volume × CC7) ramps
/// full-range over ~30 ms and the FX wet gates over ~15 ms, both at
/// 64-sample-chunk granularity (~1.5 ms — inaudible steps).
const MASTER_GAIN_SLEW_SECS: f32 = 0.030;
const FX_GATE_SLEW_SECS: f32 = 0.015;
/// msfa pitchmoddepth ceiling ((99 * 165) >> 6) — the wheel/aftertouch
/// mod source interpolates the applied depth toward it.
const PITCHMODDEPTH_MAX: f32 = ((99 * 165) >> 6) as f32;

// ---------------------------------------------------------------------------
// Lookup helpers — copied from engine.rs (it is frozen; these are private
// there). LUT_SIZE/shape identical; the extra 8 KB static is the cost of
// keeping the engines independent.
// ---------------------------------------------------------------------------

/// Control-rate conversion: fractional turns → u32 phase units.
#[inline]
fn turns_to_u32(t: f32) -> u32 {
    let f = t - t.floor();
    (f * 4294967296.0) as u32
}

/// Per-sample phase-mod conversion: f32 turns → u32 at 2^-24-turn
/// resolution, wrapping mod 2^32. Bus samples reach ~±4 turns (op gain
/// tops out near 2^2), far under the ±128-turn saturation point.
#[inline(always)]
fn pm_to_u32(x: f32) -> u32 {
    debug_assert!(x.is_finite() && x.abs() < 64.0);
    let v = unsafe { (x * 16777216.0).to_int_unchecked::<i32>() };
    (v as u32).wrapping_shl(8)
}

/// Sine lookup on u32 phase: 11-bit index + 16-bit lerp fraction.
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

// ---------------------------------------------------------------------------
// msfa tables (verbatim)
// ---------------------------------------------------------------------------

/// dx7note.cc `coarsemul` — logfreq offsets (Q24/octave) for coarse 0..31.
const COARSE_MUL: [i32; 32] = [
    -16777216, 0, 16777216, 26591258, 33554432, 38955489, 43368474, 47099600,
    50331648, 53182516, 55732705, 58039632, 60145690, 62083076, 63876816,
    65546747, 67108864, 68576247, 69959732, 71268397, 72509921, 73690858,
    74816848, 75892776, 76922906, 77910978, 78860292, 79773775, 80654032,
    81503396, 82323963, 83117622,
];

/// dx7note.cc `velocity_data`.
const VELOCITY_DATA: [i32; 64] = [
    0, 70, 86, 97, 106, 114, 121, 126, 132, 138, 142, 148, 152, 156, 160, 163,
    166, 170, 173, 174, 178, 181, 184, 186, 189, 190, 194, 196, 198, 200, 202,
    205, 206, 209, 211, 214, 216, 218, 220, 222, 224, 225, 227, 229, 230, 232,
    233, 235, 237, 238, 240, 241, 242, 243, 244, 246, 246, 248, 249, 250, 251,
    252, 253, 254,
];

/// dx7note.cc `exp_scale_data`.
const EXP_SCALE_DATA: [i32; 33] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 14, 16, 19, 23, 27, 33, 39, 47, 56, 66,
    80, 94, 110, 126, 142, 158, 174, 190, 206, 222, 238, 250,
];

/// dx7note.cc `pitchmodsenstab`.
const PITCHMODSENS_TAB: [i32; 8] = [0, 10, 20, 33, 55, 92, 153, 255];

/// dx7note.cc `ampmodsenstab`.
const AMPMODSENS_TAB: [u32; 4] = [0, 4342338, 7171437, 16777216];

/// env.cc `levellut`.
const LEVEL_LUT: [i32; 20] = [
    0, 5, 9, 13, 17, 20, 23, 25, 27, 29, 31, 33, 35, 37, 39, 41, 42, 43, 45, 46,
];

/// env.cc `statics` (ACCURATE_ENVELOPE hold-time table).
const ENV_STATICS: [i32; 77] = [
    1764000, 1764000, 1411200, 1411200, 1190700, 1014300, 992250,
    882000, 705600, 705600, 584325, 507150, 502740, 441000, 418950,
    352800, 308700, 286650, 253575, 220500, 220500, 176400, 145530,
    145530, 125685, 110250, 110250, 88200, 88200, 74970, 61740,
    61740, 55125, 48510, 44100, 37485, 31311, 30870, 27562, 27562,
    22050, 18522, 17640, 15435, 14112, 13230, 11025, 9261, 9261, 7717,
    6615, 6615, 5512, 5512, 4410, 3969, 3969, 3439, 2866, 2690, 2249,
    1984, 1896, 1808, 1411, 1367, 1234, 1146, 926, 837, 837, 705,
    573, 573, 529, 441, 441,
];

/// lfo.cc `lfoSource`.
const LFO_SOURCE: [f64; 100] = [
    0.062541, 0.125031, 0.312393, 0.437120, 0.624610,
    0.750694, 0.936330, 1.125302, 1.249609, 1.436782,
    1.560915, 1.752081, 1.875117, 2.062494, 2.247191,
    2.374451, 2.560492, 2.686728, 2.873976, 2.998950,
    3.188013, 3.369840, 3.500175, 3.682224, 3.812065,
    4.000800, 4.186202, 4.310716, 4.501260, 4.623209,
    4.814636, 4.930480, 5.121901, 5.315191, 5.434783,
    5.617346, 5.750431, 5.946717, 6.062811, 6.248438,
    6.431695, 6.564264, 6.749460, 6.868132, 7.052186,
    7.250580, 7.375719, 7.556294, 7.687577, 7.877738,
    7.993605, 8.181967, 8.372405, 8.504848, 8.685079,
    8.810573, 8.986341, 9.122423, 9.300595, 9.500285,
    9.607994, 9.798158, 9.950249, 10.117361, 11.251125,
    11.384335, 12.562814, 13.676149, 13.904338, 15.092062,
    16.366612, 16.638935, 17.869907, 19.193858, 19.425019,
    20.833333, 21.034918, 22.502250, 24.003841, 24.260068,
    25.746653, 27.173913, 27.578599, 29.052876, 30.693677,
    31.191516, 32.658393, 34.317090, 34.674064, 36.416606,
    38.197097, 38.550501, 40.387722, 40.749796, 42.625746,
    44.326241, 44.883303, 46.772685, 48.590865, 49.261084,
];

/// pitchenv.cc `pitchenv_rate`.
const PITCHENV_RATE: [i32; 100] = [
    1, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12,
    12, 13, 13, 14, 14, 15, 16, 16, 17, 18, 18, 19, 20, 21, 22, 23, 24,
    25, 26, 27, 28, 30, 31, 33, 34, 36, 37, 38, 39, 41, 42, 44, 46, 47,
    49, 51, 53, 54, 56, 58, 60, 62, 64, 66, 68, 70, 72, 74, 76, 79, 82,
    85, 88, 91, 94, 98, 102, 106, 110, 115, 120, 125, 130, 135, 141, 147,
    153, 159, 165, 171, 178, 185, 193, 202, 211, 232, 243, 254, 255,
];

/// pitchenv.cc `pitchenv_tab`.
const PITCHENV_TAB: [i32; 100] = [
    -128, -116, -104, -95, -85, -76, -68, -61, -56, -52, -49, -46, -43,
    -41, -39, -37, -35, -33, -32, -31, -30, -29, -28, -27, -26, -25, -24,
    -23, -22, -21, -20, -19, -18, -17, -16, -15, -14, -13, -12, -11, -10,
    -9, -8, -7, -6, -5, -4, -3, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10,
    11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27,
    28, 29, 30, 31, 32, 33, 34, 35, 38, 40, 43, 46, 49, 53, 58, 65, 73,
    82, 92, 103, 115, 127,
];

/// fm_core.cc `FmCore::algorithms` — verbatim.
///
/// Per-op flag byte: bits 7-6 (0xc0) mark the feedback op; bits 5-4 =
/// input bus (0 = none → pure compute, 1/2 = mod buses); bits 1-0 =
/// output bus (0 = audio out, 1/2 = mod buses) plus bit 2 (0x04 =
/// OUT_BUS_ADD: add into the bus instead of assigning). Ops are processed
/// in order 0..5; index 0 corresponds to DX7 OP6.
pub const DX7_ALGORITHMS: [[u8; 6]; 32] = [
    [0xc1, 0x11, 0x11, 0x14, 0x01, 0x14], // 1
    [0x01, 0x11, 0x11, 0x14, 0xc1, 0x14], // 2
    [0xc1, 0x11, 0x14, 0x01, 0x11, 0x14], // 3
    [0xc1, 0x11, 0x94, 0x01, 0x11, 0x14], // 4
    [0xc1, 0x14, 0x01, 0x14, 0x01, 0x14], // 5
    [0xc1, 0x94, 0x01, 0x14, 0x01, 0x14], // 6
    [0xc1, 0x11, 0x05, 0x14, 0x01, 0x14], // 7
    [0x01, 0x11, 0xc5, 0x14, 0x01, 0x14], // 8
    [0x01, 0x11, 0x05, 0x14, 0xc1, 0x14], // 9
    [0x01, 0x05, 0x14, 0xc1, 0x11, 0x14], // 10
    [0xc1, 0x05, 0x14, 0x01, 0x11, 0x14], // 11
    [0x01, 0x05, 0x05, 0x14, 0xc1, 0x14], // 12
    [0xc1, 0x05, 0x05, 0x14, 0x01, 0x14], // 13
    [0xc1, 0x05, 0x11, 0x14, 0x01, 0x14], // 14
    [0x01, 0x05, 0x11, 0x14, 0xc1, 0x14], // 15
    [0xc1, 0x11, 0x02, 0x25, 0x05, 0x14], // 16
    [0x01, 0x11, 0x02, 0x25, 0xc5, 0x14], // 17
    [0x01, 0x11, 0x11, 0xc5, 0x05, 0x14], // 18
    [0xc1, 0x14, 0x14, 0x01, 0x11, 0x14], // 19
    [0x01, 0x05, 0x14, 0xc1, 0x14, 0x14], // 20
    [0x01, 0x14, 0x14, 0xc1, 0x14, 0x14], // 21
    [0xc1, 0x14, 0x14, 0x14, 0x01, 0x14], // 22
    [0xc1, 0x14, 0x14, 0x01, 0x14, 0x04], // 23
    [0xc1, 0x14, 0x14, 0x14, 0x04, 0x04], // 24
    [0xc1, 0x14, 0x14, 0x04, 0x04, 0x04], // 25
    [0xc1, 0x05, 0x14, 0x01, 0x14, 0x04], // 26
    [0x01, 0x05, 0x14, 0xc1, 0x14, 0x04], // 27
    [0x04, 0xc1, 0x11, 0x14, 0x01, 0x14], // 28
    [0xc1, 0x14, 0x01, 0x14, 0x04, 0x04], // 29
    [0x04, 0xc1, 0x11, 0x14, 0x04, 0x04], // 30
    [0xc1, 0x14, 0x04, 0x04, 0x04, 0x04], // 31
    [0xc4, 0x04, 0x04, 0x04, 0x04, 0x04], // 32
];

// ---------------------------------------------------------------------------
// Patch format (a loaded DX7 voice)
// ---------------------------------------------------------------------------

/// One DX7 operator's patch parameters (packed-sysex decoded fields).
/// Index into `Dx7Voice::ops`: 0 = DX7 OP6 (first op block in sysex data).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Dx7Op {
    pub rates: [u8; 4],       // R1-R4, 0..99
    pub levels: [u8; 4],      // L1-L4, 0..99
    pub breakpoint: u8,       // 0..99
    pub left_depth: u8,       // 0..99
    pub right_depth: u8,      // 0..99
    pub left_curve: u8,       // 0..3
    pub right_curve: u8,      // 0..3
    pub rate_scale: u8,       // 0..7
    pub detune: u8,           // 0..14, center 7
    pub ams: u8,              // amp mod sensitivity 0..3
    pub kvs: u8,              // key velocity sensitivity 0..7
    pub out_level: u8,        // 0..99
    pub mode: u8,             // 0 = ratio, 1 = fixed
    pub coarse: u8,           // 0..31
    pub fine: u8,             // 0..99
}

impl Default for Dx7Op {
    fn default() -> Self {
        Self {
            rates: [99, 60, 50, 50],
            levels: [99, 80, 60, 0],
            breakpoint: 39,
            left_depth: 0,
            right_depth: 0,
            left_curve: 0,
            right_curve: 0,
            rate_scale: 0,
            detune: 7,
            ams: 0,
            kvs: 0,
            out_level: 99,
            mode: 0,
            coarse: 1,
            fine: 0,
        }
    }
}

/// DX7 coarse+fine → nearest index into `engine::RATIOS`.
/// coarse 0 → 0.5; otherwise coarse × (1 + fine/100). Shared by the OLED,
/// web preset JSON, and the audio task's OLED-row mirror.
pub fn dx7_ratio_index(op: &Dx7Op) -> u8 {
    let ratio = if op.coarse == 0 {
        0.5
    } else {
        op.coarse as f32 * (1.0 + 0.01 * op.fine as f32)
    };
    let mut best = 0u8;
    let mut best_err = f32::MAX;
    for (i, r) in RATIOS.iter().enumerate() {
        let d = (r - ratio).abs();
        if d < best_err {
            best_err = d;
            best = i as u8;
        }
    }
    best
}

/// A complete DX7 voice (patch). `ops[0]` = DX7 OP6 (sysex order).
#[derive(Clone, Debug, PartialEq)]
pub struct Dx7Voice {
    pub ops: [Dx7Op; 6],
    pub pitch_rates: [u8; 4],
    pub pitch_levels: [u8; 4],
    pub algorithm: u8, // 0..31
    pub feedback: u8,  // 0..7
    pub osc_key_sync: bool,
    pub lfo_speed: u8,
    pub lfo_delay: u8,
    pub lfo_pmd: u8,
    pub lfo_amd: u8,
    pub lfo_wave: u8, // 0..5
    pub lfo_key_sync: bool,
    pub pitch_mod_sens: u8, // 0..7
    pub transpose: u8,      // 0..48, center 24
    pub name: [u8; 10],
    /// Per-op enable bits, bit i = internal op i. Not part of packed
    /// sysex data; defaults to all-on.
    pub op_switch: u8,
    /// When `Some`, this flag row wins over `DX7_ALGORITHMS[algorithm]`
    /// (used by `syx::fm_preset_to_dx7` to keep legacy presets on their
    /// original routings).
    pub custom_flags: Option<[u8; 6]>,
    /// Display category for preset browsers ("DX7" for sysex voices; the
    /// source `FmPreset`'s category for converted legacy presets). Not a
    /// DX7 parameter — metadata carried alongside the patch.
    pub category: &'static str,
    /// For voices converted from a legacy `FmPreset`: the original 4-op
    /// algorithm index (0..7), so UIs can still show the legacy routing
    /// names. `None` for real DX7 voices.
    pub legacy_alg: Option<u8>,
    /// Engine-side output gain, 0..1 (not a DX7 param).
    pub master_volume: f32,
}

impl Dx7Voice {
    /// A minimal audible patch: algorithm 32 (all carriers + fb on OP6),
    /// single loud carrier.
    pub fn init_patch() -> Self {
        let mut ops = [Dx7Op::default(); 6];
        // Only OP1 (internal idx 5) and OP2 (idx 4) loud: a 2-carrier stack.
        for (i, o) in ops.iter_mut().enumerate() {
            o.out_level = if i >= 4 { 99 } else { 0 };
        }
        Self {
            ops,
            pitch_rates: [99, 99, 99, 99],
            pitch_levels: [50, 50, 50, 50],
            algorithm: 31,
            feedback: 0,
            osc_key_sync: false,
            lfo_speed: 30,
            lfo_delay: 0,
            lfo_pmd: 0,
            lfo_amd: 0,
            lfo_wave: 0,
            lfo_key_sync: false,
            pitch_mod_sens: 0,
            transpose: 24,
            name: *b"INIT VOICE",
            op_switch: 0x3f,
            custom_flags: None,
            category: "DX7",
            legacy_alg: None,
            master_volume: 0.7,
        }
    }

    /// Resolved flag row: legacy override first, else the DX7 table.
    pub fn flags(&self) -> [u8; 6] {
        self.custom_flags
            .unwrap_or(DX7_ALGORITHMS[(self.algorithm as usize).min(31)])
    }
}

impl Default for Dx7Voice {
    fn default() -> Self {
        Self::init_patch()
    }
}

// ---------------------------------------------------------------------------
// Envelope (msfa env.cc, ACCURATE_ENVELOPE path — i32 verbatim)
// ---------------------------------------------------------------------------

fn scaleoutlevel(outlevel: i32) -> i32 {
    if outlevel >= 20 {
        28 + outlevel
    } else {
        LEVEL_LUT[outlevel.clamp(0, 19) as usize]
    }
}

#[derive(Clone, Copy)]
struct Dx7Env {
    rates: [i32; 4],
    levels: [i32; 4],
    outlevel: i32,
    rate_scaling: i32,
    /// Q16<<8 log level: 2^24 of level_ = one doubling.
    level: i32,
    targetlevel: i32,
    rising: bool,
    ix: i32,
    inc: i32,
    staticcount: i32,
    down: bool,
    initialised: bool,
}

impl Dx7Env {
    const EMPTY: Self = Self {
        rates: [0; 4],
        levels: [0; 4],
        outlevel: 0,
        rate_scaling: 0,
        level: 0,
        targetlevel: 0,
        rising: false,
        ix: 0,
        inc: 0,
        staticcount: 0,
        down: true,
        initialised: false,
    };

    /// env.cc `Env::init` except `level_` is left at its current value
    /// (fresh voices come in with level == 0; retriggered voices keep it —
    /// same continuation policy as the 4-op engine's note_on).
    fn init(&mut self, r: [i32; 4], l: [i32; 4], ol: i32, rate_scaling: i32) {
        self.initialised = true;
        self.rates = r;
        self.levels = l;
        self.outlevel = ol;
        self.rate_scaling = rate_scaling;
        self.down = true;
        self.advance(0);
    }

    /// One call per CHUNK samples (msfa getsample is likewise per N).
    fn getsample(&mut self) -> i32 {
        if self.staticcount != 0 {
            self.staticcount -= CHUNK as i32;
            if self.staticcount <= 0 {
                self.staticcount = 0;
                self.advance(self.ix + 1);
            }
        }
        if self.ix < 3 || (self.ix < 4 && !self.down) {
            if self.staticcount != 0 {
                // ACCURATE_ENVELOPE hold: level sits at the current target
                // for `staticcount` more samples before moving on.
            } else if self.rising {
                const JUMPTARGET: i32 = 1716 << 16;
                if self.level < JUMPTARGET {
                    self.level = JUMPTARGET;
                }
                self.level += (((17 << 24) - self.level) >> 24) * self.inc;
                if self.level >= self.targetlevel {
                    self.level = self.targetlevel;
                    self.advance(self.ix + 1);
                }
            } else {
                self.level -= self.inc;
                if self.level <= self.targetlevel {
                    self.level = self.targetlevel;
                    self.advance(self.ix + 1);
                }
            }
        }
        self.level
    }

    fn keydown(&mut self, d: bool) {
        if self.down != d {
            self.down = d;
            self.advance(if d { 0 } else { 3 });
        }
    }

    fn advance(&mut self, newix: i32) {
        self.ix = newix;
        if self.ix < 4 {
            let i = self.ix as usize;
            let newlevel = self.levels[i];
            let mut actuallevel = scaleoutlevel(newlevel) >> 1;
            actuallevel = (actuallevel << 6) + self.outlevel - 4256;
            actuallevel = actuallevel.max(16);
            self.targetlevel = actuallevel << 16;
            self.rising = self.targetlevel > self.level;

            let mut qrate = (self.rates[i] * 41) >> 6;
            qrate += self.rate_scaling;
            qrate = qrate.min(63);

            // ACCURATE_ENVELOPE static-count: when already at target (or a
            // zero attack level), hold for the measured number of samples.
            if self.targetlevel == self.level || (self.ix == 0 && newlevel == 0) {
                let mut staticrate = self.rates[i] + self.rate_scaling;
                staticrate = staticrate.min(99);
                self.staticcount = if staticrate < 77 {
                    ENV_STATICS[staticrate.clamp(0, 76) as usize]
                } else {
                    20 * (99 - staticrate)
                };
                if staticrate < 77 && self.ix == 0 && newlevel == 0 {
                    self.staticcount /= 20; // attack is scaled faster
                }
                // sr_multiplier == 1<<24 at 44.1 kHz → ×1.
            } else {
                self.staticcount = 0;
            }

            self.inc = (4 + (qrate & 3)) << (2 + LG_N + (qrate >> 2));
            // sr_multiplier == 1<<24 at 44.1 kHz → ×1.
        }
    }

    /// env.cc isActive: initialised and (not reached L4 yet or L4 > 0).
    fn is_active(&self) -> bool {
        self.initialised && (self.ix < 4 || self.levels[3] > 0)
    }
}

// ---------------------------------------------------------------------------
// Pitch envelope (msfa pitchenv.cc verbatim)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct PitchEnv {
    rates: [i32; 4],
    levels: [i32; 4],
    level: i32,
    targetlevel: i32,
    rising: bool,
    ix: i32,
    inc: i32,
    down: bool,
    unit: i32,
}

impl PitchEnv {
    const EMPTY: Self = Self {
        rates: [0; 4],
        levels: [0; 4],
        level: 0,
        targetlevel: 0,
        rising: false,
        ix: 0,
        inc: 0,
        down: true,
        unit: 1143,
    };

    /// pitchenv.cc `PitchEnv::init`: unit = N * 2^24 / (21.3 * sr) + 0.5.
    fn unit_for(sr: f64) -> i32 {
        (CHUNK as f64 * 16777216.0 / (21.3 * sr) + 0.5) as i32
    }

    fn set(&mut self, r: [i32; 4], l: [i32; 4], unit: i32) {
        self.rates = r;
        self.levels = l;
        self.unit = unit;
        self.level = PITCHENV_TAB[l[3].clamp(0, 99) as usize] << 19;
        self.down = true;
        self.advance(0);
    }

    /// One call per CHUNK; result is Q24/octave, added to logfreq.
    fn getsample(&mut self) -> i32 {
        if self.ix < 3 || (self.ix < 4 && !self.down) {
            if self.rising {
                self.level += self.inc;
                if self.level >= self.targetlevel {
                    self.level = self.targetlevel;
                    self.advance(self.ix + 1);
                }
            } else {
                self.level -= self.inc;
                if self.level <= self.targetlevel {
                    self.level = self.targetlevel;
                    self.advance(self.ix + 1);
                }
            }
        }
        self.level
    }

    fn keydown(&mut self, d: bool) {
        if self.down != d {
            self.down = d;
            self.advance(if d { 0 } else { 3 });
        }
    }

    fn advance(&mut self, newix: i32) {
        self.ix = newix;
        if self.ix < 4 {
            let i = self.ix as usize;
            self.targetlevel = PITCHENV_TAB[self.levels[i].clamp(0, 99) as usize] << 19;
            self.rising = self.targetlevel > self.level;
            self.inc = PITCHENV_RATE[self.rates[i].clamp(0, 99) as usize] * self.unit;
        }
    }
}

// ---------------------------------------------------------------------------
// LFO (msfa lfo.cc verbatim, i32/u32; engine-global)
// ---------------------------------------------------------------------------

struct Lfo {
    unit: u32,
    lforatio: u32,
    phase: u32,
    delta: u32,
    waveform: u8,
    randstate: u32,
    sync: bool,
    delaystate: u32,
    delayinc: u32,
    delayinc2: u32,
}

impl Lfo {
    /// lfo.cc `Lfo::init`: unit = N*25190424/sr; lforatio = 4437500000*N/sr.
    fn new(sr: f64) -> Self {
        Self {
            unit: (CHUNK as f64 * 25190424.0 / sr + 0.5) as u32,
            lforatio: (4437500000.0 * CHUNK as f64 / sr) as u32,
            phase: 0,
            delta: 0,
            waveform: 0,
            randstate: 0,
            sync: false,
            delaystate: 0,
            delayinc: 0,
            delayinc2: 0,
        }
    }

    /// lfo.cc `Lfo::reset` (params[0]=speed, [1]=delay, [4]=sync, [5]=wave).
    fn reset(&mut self, speed: u8, delay: u8, wave: u8, sync: bool) {
        let rate = speed.min(99) as usize;
        self.delta = (LFO_SOURCE[rate] * self.lforatio as f64) as u32;
        let mut a = 99 - delay.min(99) as i32;
        if a == 99 {
            self.delayinc = u32::MAX;
            self.delayinc2 = u32::MAX;
        } else {
            a = (16 + (a & 15)) << (1 + (a >> 4));
            self.delayinc = self.unit.wrapping_mul(a as u32);
            a &= 0xff80;
            a = a.max(0x80);
            self.delayinc2 = self.unit.wrapping_mul(a as u32);
        }
        self.waveform = wave;
        self.sync = sync;
    }

    /// One call per CHUNK; result is 0..1 in Q24.
    fn getsample(&mut self, lut: &[f32]) -> i32 {
        self.phase = self.phase.wrapping_add(self.delta);
        match self.waveform {
            0 => {
                // triangle
                let mut x = (self.phase >> 7) as i32;
                x ^= -((self.phase >> 31) as i32);
                x & ((1 << 24) - 1)
            }
            1 => ((!self.phase ^ 0x8000_0000) >> 8) as i32, // sawtooth down
            2 => ((self.phase ^ 0x8000_0000) >> 8) as i32,  // sawtooth up
            3 => ((!self.phase >> 7) & (1 << 24)) as i32,   // square
            4 => {
                // sine (our f32 LUT stands in for msfa's Q24 Sin::lookup)
                (1 << 23) + (sine_u32(lut, (self.phase >> 8) << 8) * 8388608.0) as i32
            }
            5 => {
                // s&h
                if self.phase < self.delta {
                    self.randstate = (self.randstate * 179 + 17) & 0xff;
                }
                let x = self.randstate ^ 0x80;
                ((x + 1) << 16) as i32
            }
            _ => 1 << 23,
        }
    }

    /// One call per CHUNK; result is 0..1 in Q24.
    fn getdelay(&mut self) -> i32 {
        let delta = if self.delaystate < (1 << 31) {
            self.delayinc
        } else {
            self.delayinc2
        };
        let d = self.delaystate as u64 + delta as u64;
        if d > u32::MAX as u64 {
            return 1 << 24;
        }
        self.delaystate = d as u32;
        if d < (1 << 31) {
            0
        } else {
            ((d >> 7) as u32 & ((1 << 24) - 1)) as i32
        }
    }

    fn keydown(&mut self) {
        if self.sync {
            self.phase = (1 << 31) - 1;
        }
        self.delaystate = 0;
    }
}

// ---------------------------------------------------------------------------
// Scaling helpers (msfa dx7note.cc verbatim)
// ---------------------------------------------------------------------------

/// dx7note.cc ScaleVelocity — velocity delta in microsteps (raw MIDI 0-127).
fn scale_velocity(velocity: i32, sensitivity: i32) -> i32 {
    let clamped_vel = velocity.clamp(0, 127);
    let vel_value = VELOCITY_DATA[(clamped_vel >> 1) as usize] - 239;
    ((sensitivity * vel_value + 7) >> 3) << 4
}

/// dx7note.cc ScaleRate.
fn scale_rate(midinote: i32, sensitivity: i32) -> i32 {
    let x = (midinote / 3 - 7).clamp(0, 31);
    (sensitivity * x) >> 3
}

/// dx7note.cc ScaleCurve.
fn scale_curve(group: i32, depth: i32, curve: i32) -> i32 {
    let mut scale;
    if curve == 0 || curve == 3 {
        scale = (group * depth * 329) >> 12;
    } else {
        let raw_exp = EXP_SCALE_DATA[(group as usize).min(32)];
        scale = (raw_exp * depth * 329) >> 15;
    }
    if curve < 2 {
        scale = -scale;
    }
    scale
}

/// dx7note.cc ScaleLevel.
fn scale_level(
    midinote: i32,
    break_pt: i32,
    left_depth: i32,
    right_depth: i32,
    left_curve: i32,
    right_curve: i32,
) -> i32 {
    let offset = midinote - break_pt - 17;
    if offset >= 0 {
        scale_curve((offset + 1) / 3, right_depth, right_curve)
    } else {
        scale_curve(-(offset - 1) / 3, left_depth, left_curve)
    }
}

/// Standard-tuning logfreq (msfa StandardTuning): base + step*note,
/// Q24/octave.
#[inline]
fn midinote_to_logfreq(note: i32) -> i32 {
    const BASE: i32 = 50857777; // (1<<24) * (log2(440) - 69/12)
    const STEP: i32 = (1 << 24) / 12; // 1398101
    BASE + STEP * note
}

/// dx7note.cc `Dx7Note::osc_freq` (standard tuning, no MTS/portamento).
fn osc_freq(midinote: i32, transpose: i32, mode: i32, coarse: i32, fine: i32, detune: i32) -> i32 {
    let mut logfreq;
    if mode == 0 {
        logfreq = midinote_to_logfreq(midinote + transpose);
        // detuneRatio measured from a real DX7 (msfa comment).
        let detune_ratio =
            0.0209 * (-0.396 * (logfreq as f32 / 16777216.0)).exp() / 7.0;
        logfreq += (detune_ratio * logfreq as f32 * (detune - 7) as f32) as i32;
        logfreq += COARSE_MUL[(coarse & 31) as usize];
        if fine != 0 {
            logfreq += (24204406.323123 * (1.0 + 0.01 * fine as f32).ln() + 0.5).floor() as i32;
        }
    } else {
        // ((1 << 24) * log(10) / log(2) * .01) << 3
        logfreq = (4458616 * ((coarse & 3) * 100 + fine)) >> 3;
        if detune > 7 {
            logfreq += 13457 * (detune - 7);
        }
    }
    logfreq
}

// ---------------------------------------------------------------------------
// Voice state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Dx7OpState {
    /// u32 phase accumulator, 1 turn = 2^32.
    phase: u32,
    /// u32 phase increment per sample (control rate).
    inc: u32,
    /// Previous chunk's gain (msfa `gain_out` / kernel `gain1`), linear.
    gain_out: f32,
    /// log-domain env output for this chunk (msfa `level_in`).
    level_in: i32,
    /// Base frequency in Hz before pitch modulation (control rate).
    base_freq: f32,
    /// ampmodsenstab value, 0 if amp mod insensitive.
    ampmodsens: u32,
    /// 0 = ratio (gets pitch_mod), 1 = fixed (bend only).
    mode: u8,
    env: Dx7Env,
}

impl Dx7OpState {
    const EMPTY: Self = Self {
        phase: 0,
        inc: 0,
        gain_out: 0.0,
        level_in: 0,
        base_freq: 0.0,
        ampmodsens: 0,
        mode: 0,
        env: Dx7Env::EMPTY,
    };
}

#[derive(Clone, Copy)]
struct Dx7VoiceState {
    active: bool,
    /// Sustain pedal (CC64): set by note_off while the pedal is down;
    /// the envelope keeps ringing until pedal-up releases it.
    held: bool,
    note: u8,
    /// Raw MIDI velocity (0..127) — kept for diagnostics/UI.
    #[allow(dead_code)]
    vel: i32,
    age: u32,
    pan_l: f32,
    pan_r: f32,
    ops: [Dx7OpState; DX7_OPS],
    /// Resolved algorithm row (patch cached at note_on, msfa-style).
    flags: [u8; 6],
    /// 1/sqrt(n_out) carrier normalization.
    norm: f32,
    fb_buf: [f32; 2],
    fb_shift: i32,
    pitchenv: PitchEnv,
    pitchmoddepth: i32,
    pitchmodsens: i32,
    ampmoddepth: i32,
    op_switch: u8,
}

impl Dx7VoiceState {
    const EMPTY: Self = Self {
        active: false,
        held: false,
        note: 0,
        vel: 0,
        age: 0,
        pan_l: 0.707,
        pan_r: 0.707,
        ops: [Dx7OpState::EMPTY; DX7_OPS],
        flags: [0; 6],
        norm: 1.0,
        fb_buf: [0.0; 2],
        fb_shift: 16,
        pitchenv: PitchEnv::EMPTY,
        pitchmoddepth: 0,
        pitchmodsens: 0,
        ampmoddepth: 0,
        op_switch: 0x3f,
    };

    /// dx7note.cc `Dx7Note::init` (standard tuning, no MTS/MPE/portamento).
    /// Fresh voices come in zeroed (env level_/phase/fb history); a
    /// retriggered voice keeps them — msfa's `init` preserves `level_`
    /// across `advance(0)`, giving the same continuation behavior as the
    /// 4-op engine's note_on.
    fn note_init(&mut self, patch: &Dx7Voice, midinote: u8, vel: i32, pitchenv_unit: i32) {
        let note = midinote as i32;
        let transpose = patch.transpose as i32 - 24;
        self.flags = patch.flags();
        let mut n_out = 0;
        for f in self.flags {
            // fm_core.cc n_out: (flags & 7) == OUT_BUS_ADD
            if f & 7 == 4 {
                n_out += 1;
            }
        }
        self.norm = 1.0 / (n_out.max(1) as f32).sqrt();
        let feedback = patch.feedback.min(7) as i32;
        self.fb_shift = if feedback != 0 { 8 - feedback } else { 16 };
        self.pitchmoddepth = (patch.lfo_pmd as i32 * 165) >> 6;
        self.pitchmodsens = PITCHMODSENS_TAB[(patch.pitch_mod_sens & 7) as usize];
        self.ampmoddepth = (patch.lfo_amd as i32 * 165) >> 6;
        self.op_switch = patch.op_switch;

        for op in 0..DX7_OPS {
            let p = &patch.ops[op];
            let rates = p.rates.map(|r| r.min(99) as i32);
            let levels = p.levels.map(|l| l.min(99) as i32);
            let mut outlevel = scaleoutlevel(p.out_level.min(99) as i32);
            outlevel += scale_level(
                note,
                p.breakpoint as i32,
                p.left_depth as i32,
                p.right_depth as i32,
                p.left_curve as i32,
                p.right_curve as i32,
            );
            outlevel = outlevel.min(127) << 5;
            outlevel += scale_velocity(vel, (p.kvs & 7) as i32);
            outlevel = outlevel.max(0);
            let rate_scaling = scale_rate(note, (p.rate_scale & 7) as i32);
            self.ops[op].env.init(rates, levels, outlevel, rate_scaling);

            let mode = (p.mode & 1) as i32;
            let logfreq = osc_freq(
                note,
                transpose,
                mode,
                p.coarse as i32,
                p.fine.min(99) as i32,
                p.detune.min(14) as i32,
            );
            self.ops[op].mode = mode as u8;
            self.ops[op].base_freq = (logfreq as f32 / 16777216.0).exp2();
            self.ops[op].ampmodsens = AMPMODSENS_TAB[(p.ams & 3) as usize];
            if patch.osc_key_sync {
                // oscSync: oscillator key sync resets phase/gain on every
                // keydown (fresh slots are already zeroed — retrigger only).
                self.ops[op].phase = 0;
                self.ops[op].gain_out = 0.0;
            }
        }
        let prates = patch.pitch_rates.map(|r| r.min(99) as i32);
        let plevels = patch.pitch_levels.map(|l| l.min(99) as i32);
        self.pitchenv.set(prates, plevels, pitchenv_unit);
    }

    /// msfa isPlaying: any carrier's amp envelope is active.
    /// (msfa `isCarrier` tests the OUT_BUS_ADD bit, verbatim.)
    fn is_playing(&self) -> bool {
        self.ops
            .iter()
            .enumerate()
            .any(|(i, o)| self.flags[i] & 4 != 0 && o.env.is_active())
    }
}

// ---------------------------------------------------------------------------
// Per-op kernels (fm_op_kernel.cc semantics, f32/u32)
// ---------------------------------------------------------------------------

/// compute_pure: no modulation input.
#[inline]
fn op_pure(out: &mut [f32; CHUNK], o: &mut Dx7OpState, lut: &[f32], g1: f32, g2: f32, add: bool) {
    let dg = (g2 - g1) / CHUNK as f32;
    let mut gain = g1;
    let mut phase = o.phase;
    let inc = o.inc;
    if add {
        for k in 0..CHUNK {
            gain += dg;
            out[k] += sine_u32(lut, phase) * gain;
            phase = phase.wrapping_add(inc);
        }
    } else {
        for k in 0..CHUNK {
            gain += dg;
            out[k] = sine_u32(lut, phase) * gain;
            phase = phase.wrapping_add(inc);
        }
    }
    o.phase = phase;
}

/// compute: modulated by `input` (bus sample = phase offset in turns).
#[inline]
fn op_mod(
    out: &mut [f32; CHUNK],
    input: &[f32; CHUNK],
    o: &mut Dx7OpState,
    lut: &[f32],
    g1: f32,
    g2: f32,
    add: bool,
) {
    let dg = (g2 - g1) / CHUNK as f32;
    let mut gain = g1;
    let mut phase = o.phase;
    let inc = o.inc;
    if add {
        for k in 0..CHUNK {
            gain += dg;
            let p = phase.wrapping_add(pm_to_u32(input[k]));
            out[k] += sine_u32(lut, p) * gain;
            phase = phase.wrapping_add(inc);
        }
    } else {
        for k in 0..CHUNK {
            gain += dg;
            let p = phase.wrapping_add(pm_to_u32(input[k]));
            out[k] = sine_u32(lut, p) * gain;
            phase = phase.wrapping_add(inc);
        }
    }
    o.phase = phase;
}

/// compute_fb: self-feedback via two-sample history of the op's own
/// post-gain output. fb_shift = 8 - feedback (fb 0 → 16, i.e. off).
#[inline]
fn op_fb(
    out: &mut [f32; CHUNK],
    o: &mut Dx7OpState,
    lut: &[f32],
    g1: f32,
    g2: f32,
    fb_shift: i32,
    fb_buf: &mut [f32; 2],
    add: bool,
) {
    let dg = (g2 - g1) / CHUNK as f32;
    let fb_scale = 2.0f32.powi(-(fb_shift + 1));
    let mut gain = g1;
    let mut phase = o.phase;
    let inc = o.inc;
    let mut y0 = fb_buf[0];
    let mut y = fb_buf[1];
    if add {
        for k in 0..CHUNK {
            gain += dg;
            let scaled_fb = (y0 + y) * fb_scale;
            y0 = y;
            let p = phase.wrapping_add(pm_to_u32(scaled_fb));
            y = sine_u32(lut, p) * gain;
            out[k] += y;
            phase = phase.wrapping_add(inc);
        }
    } else {
        for k in 0..CHUNK {
            gain += dg;
            let scaled_fb = (y0 + y) * fb_scale;
            y0 = y;
            let p = phase.wrapping_add(pm_to_u32(scaled_fb));
            y = sine_u32(lut, p) * gain;
            out[k] = y;
            phase = phase.wrapping_add(inc);
        }
    }
    fb_buf[0] = y0;
    fb_buf[1] = y;
    o.phase = phase;
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

/// Common block-processing shape of the engine's two FX (both are
/// `process_block(&mut [StereoSample])`).
trait BlockProcess {
    fn process_block(&mut self, buf: &mut [StereoSample]);
}
impl BlockProcess for Distortion {
    fn process_block(&mut self, buf: &mut [StereoSample]) {
        Distortion::process_block(self, buf);
    }
}
impl BlockProcess for Chorus {
    fn process_block(&mut self, buf: &mut [StereoSample]) {
        Chorus::process_block(self, buf);
    }
}
impl BlockProcess for Delay {
    fn process_block(&mut self, buf: &mut [StereoSample]) {
        Delay::process_block(self, buf);
    }
}
impl BlockProcess for Reverb {
    fn process_block(&mut self, buf: &mut [StereoSample]) {
        Reverb::process_block(self, buf);
    }
}

/// Engine-side parameter addressing — patch parameters (algorithm, op
/// levels, LFO…) apply to subsequently triggered notes (msfa caches patch
/// values into the voice at `init`); FX/master/cap/bpm are live.
#[derive(Clone, Copy, Debug)]
pub enum Dx7Param {
    Algorithm,      // 0..31
    Feedback,       // 0..7
    /// Normalized 0..1 → DX7 output level 0..99 (same slider semantics
    /// as the envelope-rate setters below — the only op param the
    /// web/OLED drives, so it shares their convention).
    OpLevel(u8),    // internal op index 0..5
    OpRateScale(u8),// internal op index, 0..7
    OpDetune(u8),   // internal op index, 0..14
    /// Envelope segment rates, normalized 0..1 → DX7 rate 0..99
    /// (legacy-UI slider semantics: higher = faster). Applied to the
    /// live patch — sounding voices keep their cached envelopes.
    OpAttack(u8),   // internal op index → rates[0]
    OpDecay(u8),    // internal op index → rates[1]
    OpSustain(u8),  // internal op index → levels[1] AND levels[2]
    OpRelease(u8),  // internal op index → rates[3]
    /// Index 0..15 into `engine::RATIOS` (same wire value as
    /// `FmParam::OpRatio`); resolved to DX7 coarse/fine via the same
    /// rule as `syx::fm_preset_to_dx7`.
    OpRatio(u8),
    /// Per-op enable: v >= 0.5 sets `op_switch` bit i, else clears it.
    /// (The 4-op engine has no OpMute — it fakes mutes via OpLevel 0;
    /// the DX7 hardware switch is native.)
    OpMute(u8),
    /// Full-fidelity EG access for the Dexed-style web editor:
    /// i = op*4+seg (op internal 0..5, seg 0..3 = R1..R4), v = 0..99.
    /// Unlike the ADSR setters these hit one segment exactly.
    OpEnvRate(u8),
    /// i = op*4+seg → levels[seg] (L1..L4), v = 0..99.
    OpEnvLevel(u8),
    OpMode(u8),       // internal op index; 0 = ratio, 1 = fixed freq
    OpCoarse(u8),     // internal op index, 0..31
    OpFine(u8),       // internal op index, 0..99
    OpAms(u8),        // internal op index, amp-mod sensitivity 0..3
    OpKvs(u8),        // internal op index, key-velocity sensitivity 0..7
    OpBreakpoint(u8), // internal op index, key-scale breakpoint 0..99
    OpLeftDepth(u8),  // internal op index, 0..99
    OpRightDepth(u8), // internal op index, 0..99
    OpLeftCurve(u8),  // internal op index, 0..3
    OpRightCurve(u8), // internal op index, 0..3
    PitchRate(u8),    // seg 0..3 → pitch_rates, v = 0..99
    PitchLevel(u8),   // seg 0..3 → pitch_levels, v = 0..99
    LfoWave,          // 0..5
    LfoKeySync,       // on = v >= 0.5
    OscKeySync,       // on = v >= 0.5
    LfoSpeed,       // 0..99
    LfoDelay,       // 0..99
    LfoPmd,         // 0..99
    LfoAmd,         // 0..99
    PitchModSens,   // 0..7
    Transpose,      // 0..48
    MasterVolume,   // 0..1
    VoiceCap,       // 1..12
    Bpm,            // 20..300
    ChorusOn,       // on = v >= 0.5
    ChorusRate,     // Hz, 0.1..5
    ChorusDepth,    // ms, 0..10
    ChorusMix,      // 0..1
    DelayOn,        // on = v >= 0.5
    DelayTime,      // seconds, 0.02..1.5
    DelayFeedback,  // 0..0.85
    DelayMix,       // 0..1
    DistOn,         // on = v >= 0.5
    DistType,       // DistortionType::from_index
    DistDrive,      // 0..1
    DistMix,        // 0..1
    ReverbOn,       // on = v >= 0.5
    ReverbRoom,     // 0..1
    ReverbDamp,     // 0..1
    ReverbMix,      // 0..1
}

pub struct Dx7Engine {
    voices: [Dx7VoiceState; VOICE_POOL],
    cap: usize,
    /// The live patch — loaded via `apply_voice`, mutated by `set_param`.
    pub patch: Dx7Voice,
    /// Pitch bend, -1..1 = ±BEND_SEMITONES.
    bend: f32,
    bpm: f32,
    sr: f32,
    age: u32,
    lut: &'static [f32],
    pitchenv_unit: i32,
    /// Engine-global LFO (one for all voices, like dexed).
    lfo: Lfo,
    buf: [StereoSample; CHUNK],
    buf_pos: usize,
    // Global FX chain — applied after the voice mix, NOT part of patches.
    // FX chain: Distortion → Chorus → Delay → Reverb (same order as the
    // subtractive engine's embedded chain).
    dist: Distortion,
    chorus: Chorus,
    delay: Delay,
    reverb: Reverb,
    dist_on: bool,
    chorus_on: bool,
    delay_on: bool,
    reverb_on: bool,
    /// FX wet gates: ramp 0→1 over ~15 ms after enabling so the effect
    /// fades in instead of stepping the mix. 1.0 = fully applied.
    dist_gate: f32,
    chorus_gate: f32,
    delay_gate: f32,
    reverb_gate: f32,
    // MIDI expression state (Part 1: CC/aftertouch handling).
    /// CC64 sustain pedal (value >= 64 = down).
    sustain_pedal: bool,
    /// CC1 mod wheel / CC2 breath / CC4 foot, 0..127 each; the applied
    /// pitch-mod depth uses their max.
    mod_wheel: u8,
    breath: u8,
    foot: u8,
    /// Channel/poly aftertouch, 0..1 — a fourth mod source on the same
    /// pitch-mod channel.
    aftertouch: f32,
    /// CC7 channel volume, 0..1 (init 1.0); multiplies patch volume.
    cc_volume: f32,
    /// Slewd output gain (patch.master_volume * cc_volume), approached
    /// in render_chunk over ~30 ms.
    master_gain: f32,
}

impl Dx7Engine {
    pub fn new(max_voices: usize, sample_rate: u32) -> Self {
        let lut = LUT.get_or_init(|| {
            let mut a = [0.0f32; LUT_SIZE];
            for (i, s) in a.iter_mut().enumerate() {
                *s = (i as f32 / LUT_SIZE as f32 * core::f32::consts::TAU).sin();
            }
            a
        });
        let mut chorus = Chorus::new(sample_rate);
        chorus.set_rate(0.8);
        chorus.set_depth(3.0);
        chorus.set_mix(0.35);
        chorus.set_param_slew(true);
        let mut delay = Delay::new(sample_rate);
        delay.set_delay_time(0.35);
        delay.set_feedback(0.35);
        delay.set_mix(0.25);
        delay.set_ping_pong(true);
        delay.set_param_slew(true);
        let mut dist = Distortion::new();
        dist.set_drive(0.35);
        dist.set_mix(0.5);
        let mut reverb = Reverb::new(sample_rate);
        reverb.set_room_size(0.55);
        reverb.set_damping(0.45);
        reverb.set_mix(0.2);
        let patch = Dx7Voice::init_patch();
        // Boot gain = patch volume: no fade-in on power-up.
        let boot_gain = patch.master_volume;
        let mut lfo = Lfo::new(sample_rate as f64);
        lfo.reset(patch.lfo_speed, patch.lfo_delay, patch.lfo_wave, patch.lfo_key_sync);
        Self {
            voices: [Dx7VoiceState::EMPTY; VOICE_POOL],
            cap: max_voices.max(1).min(VOICE_POOL),
            patch,
            bend: 0.0,
            bpm: 120.0,
            sr: sample_rate as f32,
            age: 0,
            lut,
            pitchenv_unit: PitchEnv::unit_for(sample_rate as f64),
            lfo,
            buf: [StereoSample::ZERO; CHUNK],
            buf_pos: CHUNK,
            dist,
            chorus,
            delay,
            reverb,
            dist_on: false,
            chorus_on: false,
            delay_on: false,
            reverb_on: false,
            dist_gate: 0.0,
            chorus_gate: 0.0,
            delay_gate: 0.0,
            reverb_gate: 0.0,
            sustain_pedal: false,
            // NOTE: the mod sources default to 0 (not 127) — the applied
            // depth is pmd + (max - pmd) * mod_eff, so 0 reproduces the
            // patch's own pmd, i.e. today's sound for users with no
            // controller attached. A default of 127 would force every
            // patch to full vibrato depth.
            mod_wheel: 0,
            breath: 0,
            foot: 0,
            aftertouch: 0.0,
            cc_volume: 1.0,
            master_gain: boot_gain,
        }
    }

    /// `SynthEvent::velocity` is normalized 0..1 (`note_on_midi` divides
    /// the raw byte by 127); we recover the raw MIDI value by ×127.
    pub fn receive_event(&mut self, ev: SynthEvent) {
        match ev.kind {
            SynthEventKind::NoteOn if ev.velocity > 0.0 => {
                let vel = (ev.velocity.clamp(0.0, 1.0) * 127.0).round() as i32;
                self.note_on(ev.note, vel)
            }
            SynthEventKind::NoteOn | SynthEventKind::NoteOff => self.note_off(ev.note),
            SynthEventKind::PitchBend(v) => self.set_bend(v),
            SynthEventKind::ControlChange { cc, value } => self.control_change(cc, value),
            SynthEventKind::Aftertouch(v) => self.aftertouch = v.clamp(0.0, 1.0),
            _ => {}
        }
    }

    /// MIDI continuous controllers. Anything not listed is ignored.
    fn control_change(&mut self, cc: u8, value: u8) {
        let value = value.min(127);
        match cc {
            // Sustain pedal: note_off while down marks the voice `held`
            // instead of releasing; lifting the pedal releases all held
            // voices exactly like a normal key-up.
            64 => {
                let down = value >= 64;
                if self.sustain_pedal && !down {
                    for v in self.voices[..self.cap].iter_mut() {
                        if v.active && v.held {
                            Self::keyoff(v);
                        }
                    }
                }
                self.sustain_pedal = down;
            }
            // Expression mod sources feeding the pitch-mod channel.
            1 => self.mod_wheel = value,
            2 => self.breath = value,
            4 => self.foot = value,
            // Channel volume: folded into the slewed master gain.
            7 => {
                self.cc_volume = value as f32 / 127.0;
                self.snap_master_gain_if_idle();
            }
            // All sound off: kill outright, no release phase.
            120 => {
                for v in self.voices.iter_mut() {
                    v.active = false;
                    v.held = false;
                }
            }
            // All notes off: key-up every voice — honoring the pedal.
            123 => {
                for v in self.voices.iter_mut() {
                    if v.active {
                        if self.sustain_pedal {
                            v.held = true;
                        } else {
                            Self::keyoff(v);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Key-up a voice: all op envs + pitch env advance to release.
    fn keyoff(v: &mut Dx7VoiceState) {
        for op in v.ops.iter_mut() {
            op.env.keydown(false);
        }
        v.pitchenv.keydown(false);
        v.held = false;
    }

    /// A gain step on silence can't zipper: when no voice is live the
    /// master gain snaps to the new target immediately; while voices
    /// are sounding render_chunk slews it (~30 ms) instead.
    fn snap_master_gain_if_idle(&mut self) {
        if !self.voices[..self.cap].iter().any(|v| v.active) {
            self.master_gain = self.patch.master_volume * self.cc_volume;
        }
    }

    /// Normalized expression depth 0..1 for the LFO pitch-mod channel:
    /// max(mod wheel, breath, foot, aftertouch).
    fn mod_eff(&self) -> f32 {
        let cc = self.mod_wheel.max(self.breath).max(self.foot) as f32 / 127.0;
        cc.max(self.aftertouch)
    }

    fn note_on(&mut self, note: u8, vel_midi: i32) {
        self.age = self.age.wrapping_add(1);
        // dexed semantics: LFO key sync fires only when no other key held.
        let trigger_lfo = !self.voices[..self.cap].iter().any(|v| v.active);
        let idx = {
            let live = &self.voices[..self.cap];
            if let Some(i) = live.iter().position(|v| v.active && v.note == note) {
                i
            } else if let Some(i) = live.iter().position(|v| !v.active) {
                i
            } else {
                // Steal the oldest voice in key-up state, else the oldest.
                let releasing = live
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| v.ops.iter().all(|o| o.env.down == false))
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
        let fresh = !self.voices[idx].active;
        if fresh {
            self.voices[idx] = Dx7VoiceState::EMPTY;
        }
        let v = &mut self.voices[idx];
        v.active = true;
        // Stealing a held-but-not-released voice frees it outright.
        v.held = false;
        v.note = note;
        v.vel = vel_midi;
        v.age = self.age;
        let pan = ((idx % 3) as f32 - 1.0) * 0.22;
        let angle = (pan + 1.0) * 0.5 * core::f32::consts::FRAC_PI_2;
        v.pan_l = angle.cos();
        v.pan_r = angle.sin();
        if trigger_lfo {
            self.lfo.keydown();
        }
        v.note_init(&self.patch, note, vel_midi, self.pitchenv_unit);
    }

    fn note_off(&mut self, note: u8) {
        for v in self.voices.iter_mut() {
            if v.active && v.note == note && !v.held {
                if self.sustain_pedal {
                    // Pedal down: keep ringing, release on pedal-up.
                    v.held = true;
                } else {
                    Self::keyoff(v);
                }
            }
        }
    }

    fn set_bend(&mut self, bend: f32) {
        self.bend = bend.clamp(-1.0, 1.0);
    }

    /// Per-sample entry point — audio is produced one CHUNK at a time by
    /// `render_chunk` and doled out here (same contract as `FmEngine`).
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

    #[link_section = ".iram1.text"]
    fn render_chunk(&mut self) {
        // Engine-global LFO — one sample+delay value per N-block, as in
        // dexed's audio loop. Runs even with zero voices (cheap).
        let lfo_val = self.lfo.getsample(self.lut);
        let lfo_delay = self.lfo.getdelay() as f32;
        let lut = self.lut;
        let sr = self.sr;
        let bend_q24 = self.bend * BEND_Q24;
        // Live master gain: patch.master_volume × CC7, slewed toward the
        // target once per chunk (full-range in ~MASTER_GAIN_SLEW_SECS).
        let master_target = self.patch.master_volume * self.cc_volume;
        let mstep = CHUNK as f32 / (MASTER_GAIN_SLEW_SECS * sr);
        self.master_gain += (master_target - self.master_gain).clamp(-mstep, mstep);
        let master_volume = self.master_gain;
        // Expression depth for the LFO pitch-mod channel (CC1/2/4/AT).
        let mod_eff = self.mod_eff();

        let mut mix = [StereoSample::ZERO; CHUNK];
        for v in self.voices[..self.cap].iter_mut() {
            if !v.active {
                continue;
            }
            // ==== control rate (dx7note.cc Dx7Note::compute) ====
            // Pitch mod: pmod_1 = (pmd * senslfo) >> 39; with no
            // controller pitch_mod the abs-then-sign dance collapses to
            // the signed product (pmd >= 0).
            //
            // Mod wheel / breath / foot / aftertouch scale the LFO
            // pitch-mod depth: pmd_eff = pmd + (99 - pmd) * mod_eff
            // (in msfa-scaled units, toward PITCHMODDEPTH_MAX).
            // DELIBERATE DEVIATION from the real DX7/dexed: there the
            // controller feeds the separate pmod_2 term and wheel-at-0
            // means ZERO extra modulation (pitch_mod = max(pmod_1,
            // pmod_2)); here the wheel ADDS depth on top of the patch's
            // pmd — wheel at 0 keeps the patch's pmd (today's sound),
            // wheel at max forces full depth. mod_eff == 0 reproduces
            // the original pmd bit-for-bit.
            let pmd_s = v.pitchmoddepth as f32
                + (PITCHMODDEPTH_MAX - v.pitchmoddepth as f32) * mod_eff;
            let pmd = pmd_s * lfo_delay; // Q32-ish
            let senslfo = v.pitchmodsens as f32 * (lfo_val - (1 << 23)) as f32;
            let pmod = pmd * senslfo * (1.0 / 549755813888.0); // >> 39
            let pitch_mod = v.pitchenv.getsample() as f32 + pmod + bend_q24;
            let pmult = (pitch_mod * (1.0 / 16777216.0)).exp2();
            let pbmult = (bend_q24 * (1.0 / 16777216.0)).exp2();

            // Amp mod: amod_1 = ((ampmoddepth * lfo_delay) >> 8 * lfo_val') >> 24
            // (lfo_val' = (1<<24) - lfo_val). eg_mod is always full (no
            // controllers), so its term reduces to 0 and drops out.
            let lfo_inv = ((1 << 24) - lfo_val) as f32;
            let amd_mod = v.ampmoddepth as f32 * lfo_delay * lfo_inv * (1.0 / 4294967296.0);

            for op in 0..DX7_OPS {
                let o = &mut v.ops[op];
                if v.op_switch & (1 << op) == 0 {
                    // Disabled op: env still advances, contributes nothing.
                    o.env.getsample();
                    o.level_in = 0;
                } else {
                    let mult = if o.mode == 0 { pmult } else { pbmult };
                    o.inc = turns_to_u32(o.base_freq * mult / sr);
                    let mut level = o.env.getsample();
                    if o.ampmodsens != 0 {
                        // sensamp = amd_mod * ampmodsens >> 24;
                        // pt = exp(sensamp/262144 * 0.07 + 12.2);
                        // ldiff = level * (pt << 4) >> 28  (= level*pt/2^24)
                        let sensamp = amd_mod * o.ampmodsens as f32 * (1.0 / 16777216.0);
                        let pt = (sensamp * (0.07 / 262144.0) + 12.2).exp();
                        let ldiff = level as f32 * pt * (1.0 / 16777216.0);
                        level = level.saturating_sub(ldiff as i32);
                    }
                    o.level_in = level;
                }
            }

            // ==== kernel (fm_core.cc FmCore::render dispatch) ====
            let mut out = [0.0f32; CHUNK];
            let mut bus1 = [0.0f32; CHUNK];
            let mut bus2 = [0.0f32; CHUNK];
            // has_contents[0] (audio out) always true; bus flags per chunk.
            // Stale bus data is never read: has_contents[inbus]==false
            // routes to the pure kernel instead.
            let mut has_contents = [true, false, false];
            for opi in 0..DX7_OPS {
                let flags = v.flags[opi];
                let mut add = flags & 0x04 != 0;
                let inbus = ((flags >> 4) & 3) as usize;
                let outbus = (flags & 3) as usize;
                let o = &mut v.ops[opi];
                let gain1 = o.gain_out;
                let gain2 = ((o.level_in as f32) * (1.0 / 16777216.0) - 14.0).exp2();
                o.gain_out = gain2;

                if gain1 >= LEVEL_THRESH || gain2 >= LEVEL_THRESH {
                    if !has_contents[outbus] {
                        add = false;
                    }
                    // Copy the mod bus before writing the out bus — safe
                    // and identical when inbus == outbus (msfa reads
                    // input[i] before writing output[i] element-wise).
                    let input = if inbus != 0 && has_contents[inbus] {
                        Some(if inbus == 1 { bus1 } else { bus2 })
                    } else {
                        None
                    };
                    let outbuf = match outbus {
                        0 => &mut out,
                        1 => &mut bus1,
                        _ => &mut bus2,
                    };
                    if let Some(ib) = input {
                        op_mod(outbuf, &ib, o, lut, gain1, gain2, add);
                    } else if (flags & 0xc0) == 0xc0 && v.fb_shift < 16 {
                        op_fb(outbuf, o, lut, gain1, gain2, v.fb_shift, &mut v.fb_buf, add);
                    } else {
                        op_pure(outbuf, o, lut, gain1, gain2, add);
                    }
                    has_contents[outbus] = true;
                } else if !add {
                    has_contents[outbus] = false;
                }
            }

            // ==== staging ====
            // DX7 carriers top out near ±4 (gain ≈ 2^(~16-14)); /8 gives
            // ≈ ±0.5 worst case per carrier, then the same headroom policy
            // as the 4-op engine: 0.30 × 1/√n_out × master_volume.
            let g = 0.125 * 0.30 * v.norm * master_volume;
            let gl = g * v.pan_l;
            let gr = g * v.pan_r;
            for k in 0..CHUNK {
                mix[k].left += out[k] * gl;
                mix[k].right += out[k] * gr;
            }
            if !v.is_playing() {
                v.active = false;
            }
        }

        // FX wet gates: ramp 0→1 over ~FX_GATE_SLEW_SECS after enable so
        // toggling mid-audio crossfades instead of stepping the mix.
        // Disable cuts outright (tail cut is acceptable).
        // Order matches the subtractive's embedded chain: Dist→Cho→Dly→Rev.
        if self.dist_on {
            let gstep = CHUNK as f32 / (FX_GATE_SLEW_SECS * sr);
            self.dist_gate = (self.dist_gate + gstep).min(1.0);
            Self::apply_fx_gated(&mut self.dist, &mut mix, self.dist_gate);
        }
        if self.chorus_on {
            let gstep = CHUNK as f32 / (FX_GATE_SLEW_SECS * sr);
            self.chorus_gate = (self.chorus_gate + gstep).min(1.0);
            Self::apply_fx_gated(&mut self.chorus, &mut mix, self.chorus_gate);
        }
        if self.delay_on {
            let gstep = CHUNK as f32 / (FX_GATE_SLEW_SECS * sr);
            self.delay_gate = (self.delay_gate + gstep).min(1.0);
            Self::apply_fx_gated(&mut self.delay, &mut mix, self.delay_gate);
        }
        if self.reverb_on {
            let gstep = CHUNK as f32 / (FX_GATE_SLEW_SECS * sr);
            self.reverb_gate = (self.reverb_gate + gstep).min(1.0);
            Self::apply_fx_gated(&mut self.reverb, &mut mix, self.reverb_gate);
        }
        for s in mix.iter_mut() {
            s.left = soft_clip(s.left);
            s.right = soft_clip(s.right);
        }
        self.buf = mix;
    }

    /// Run a block effect, crossfading dry→effect by `gate` (0..1) so
    /// enabling it mid-audio ramps instead of stepping the mix. The
    /// effect still processes while the gate opens (its internal state
    /// — chorus LFO, delay lines — tracks the signal through the fade).
    fn apply_fx_gated<F: BlockProcess>(
        fx: &mut F,
        mix: &mut [StereoSample; CHUNK],
        gate: f32,
    ) {
        if gate >= 1.0 {
            fx.process_block(mix);
            return;
        }
        let mut wet = *mix;
        fx.process_block(&mut wet);
        for k in 0..CHUNK {
            mix[k].left += (wet[k].left - mix[k].left) * gate;
            mix[k].right += (wet[k].right - mix[k].right) * gate;
        }
    }

    /// Load a full DX7 voice as the live patch. Resets the global LFO
    /// params (like a program change on real hardware); sounding voices
    /// keep their cached per-note state (msfa `update` semantics are not
    /// ported — new params apply to the next note).
    pub fn apply_voice(&mut self, voice: &Dx7Voice) {
        self.patch = voice.clone();
        self.lfo.reset(
            voice.lfo_speed,
            voice.lfo_delay,
            voice.lfo_wave,
            voice.lfo_key_sync,
        );
        self.snap_master_gain_if_idle();
    }

    pub fn set_param(&mut self, param: Dx7Param, v: f32) {
        let p = &mut self.patch;
        match param {
            Dx7Param::Algorithm => {
                p.algorithm = (v.clamp(0.0, 31.0)) as u8;
                // Choosing a DX7 algorithm retires the legacy routing
                // override, or the edit would silently do nothing.
                p.custom_flags = None;
            }
            Dx7Param::Feedback => p.feedback = (v.clamp(0.0, 7.0)) as u8,
            Dx7Param::OpLevel(i) => {
                p.ops[(i as usize).min(5)].out_level =
                    (v.clamp(0.0, 1.0) * 99.0).round() as u8
            }
            Dx7Param::OpRateScale(i) => {
                p.ops[(i as usize).min(5)].rate_scale = v.clamp(0.0, 7.0) as u8
            }
            Dx7Param::OpDetune(i) => p.ops[(i as usize).min(5)].detune = v.clamp(0.0, 14.0) as u8,
            Dx7Param::OpAttack(i) => {
                p.ops[(i as usize).min(5)].rates[0] = (v.clamp(0.0, 1.0) * 99.0).round() as u8
            }
            Dx7Param::OpDecay(i) => {
                p.ops[(i as usize).min(5)].rates[1] = (v.clamp(0.0, 1.0) * 99.0).round() as u8
            }
            Dx7Param::OpSustain(i) => {
                let l = (v.clamp(0.0, 1.0) * 99.0).round() as u8;
                let o = &mut p.ops[(i as usize).min(5)];
                o.levels[1] = l;
                o.levels[2] = l;
            }
            Dx7Param::OpRelease(i) => {
                p.ops[(i as usize).min(5)].rates[3] = (v.clamp(0.0, 1.0) * 99.0).round() as u8
            }
            Dx7Param::OpRatio(i) => {
                let (coarse, fine) =
                    crate::syx::ratio_to_coarse_fine(RATIOS[(v as usize).min(15)]);
                let o = &mut p.ops[(i as usize).min(5)];
                o.coarse = coarse;
                o.fine = fine;
                o.mode = 0; // ratio mode — a "fixed" op keeps its frequency
            }
            Dx7Param::OpMute(i) => {
                let i = (i as usize).min(5);
                if v >= 0.5 {
                    p.op_switch |= 1 << i;
                } else {
                    p.op_switch &= !(1 << i);
                }
            }
            Dx7Param::OpEnvRate(i) => {
                let (o, s) = ((i / 4) as usize & 7, (i % 4) as usize);
                p.ops[o.min(5)].rates[s] = v.clamp(0.0, 99.0) as u8
            }
            Dx7Param::OpEnvLevel(i) => {
                let (o, s) = ((i / 4) as usize & 7, (i % 4) as usize);
                p.ops[o.min(5)].levels[s] = v.clamp(0.0, 99.0) as u8
            }
            Dx7Param::OpMode(i) => {
                p.ops[(i as usize).min(5)].mode = (v >= 0.5) as u8
            }
            Dx7Param::OpCoarse(i) => {
                p.ops[(i as usize).min(5)].coarse = v.clamp(0.0, 31.0) as u8
            }
            Dx7Param::OpFine(i) => {
                p.ops[(i as usize).min(5)].fine = v.clamp(0.0, 99.0) as u8
            }
            Dx7Param::OpAms(i) => p.ops[(i as usize).min(5)].ams = v.clamp(0.0, 3.0) as u8,
            Dx7Param::OpKvs(i) => p.ops[(i as usize).min(5)].kvs = v.clamp(0.0, 7.0) as u8,
            Dx7Param::OpBreakpoint(i) => {
                p.ops[(i as usize).min(5)].breakpoint = v.clamp(0.0, 99.0) as u8
            }
            Dx7Param::OpLeftDepth(i) => {
                p.ops[(i as usize).min(5)].left_depth = v.clamp(0.0, 99.0) as u8
            }
            Dx7Param::OpRightDepth(i) => {
                p.ops[(i as usize).min(5)].right_depth = v.clamp(0.0, 99.0) as u8
            }
            Dx7Param::OpLeftCurve(i) => {
                p.ops[(i as usize).min(5)].left_curve = v.clamp(0.0, 3.0) as u8
            }
            Dx7Param::OpRightCurve(i) => {
                p.ops[(i as usize).min(5)].right_curve = v.clamp(0.0, 3.0) as u8
            }
            Dx7Param::PitchRate(s) => {
                p.pitch_rates[(s as usize).min(3)] = v.clamp(0.0, 99.0) as u8
            }
            Dx7Param::PitchLevel(s) => {
                p.pitch_levels[(s as usize).min(3)] = v.clamp(0.0, 99.0) as u8
            }
            Dx7Param::LfoWave => {
                p.lfo_wave = v.clamp(0.0, 5.0) as u8;
                self.lfo.reset(p.lfo_speed, p.lfo_delay, p.lfo_wave, p.lfo_key_sync);
            }
            Dx7Param::LfoKeySync => {
                p.lfo_key_sync = v >= 0.5;
                self.lfo.reset(p.lfo_speed, p.lfo_delay, p.lfo_wave, p.lfo_key_sync);
            }
            Dx7Param::OscKeySync => p.osc_key_sync = v >= 0.5,
            Dx7Param::LfoSpeed => {
                p.lfo_speed = v.clamp(0.0, 99.0) as u8;
                self.lfo.reset(p.lfo_speed, p.lfo_delay, p.lfo_wave, p.lfo_key_sync);
            }
            Dx7Param::LfoDelay => {
                p.lfo_delay = v.clamp(0.0, 99.0) as u8;
                self.lfo.reset(p.lfo_speed, p.lfo_delay, p.lfo_wave, p.lfo_key_sync);
            }
            Dx7Param::LfoPmd => p.lfo_pmd = v.clamp(0.0, 99.0) as u8,
            Dx7Param::LfoAmd => p.lfo_amd = v.clamp(0.0, 99.0) as u8,
            Dx7Param::PitchModSens => p.pitch_mod_sens = v.clamp(0.0, 7.0) as u8,
            Dx7Param::Transpose => p.transpose = v.clamp(0.0, 48.0) as u8,
            Dx7Param::MasterVolume => p.master_volume = v.clamp(0.0, 1.0),
            Dx7Param::VoiceCap => self.set_voice_cap(v as usize),
            Dx7Param::Bpm => self.set_bpm(v),
            Dx7Param::ChorusOn => {
                let on = v >= 0.5;
                if on && !self.chorus_on {
                    self.chorus.reset();
                    self.chorus_gate = 0.0; // fade in over ~15 ms
                }
                self.chorus_on = on;
            }
            Dx7Param::ChorusRate => self.chorus.set_rate_slewed(v.clamp(0.1, 5.0)),
            Dx7Param::ChorusDepth => self.chorus.set_depth_slewed(v.clamp(0.0, 10.0)),
            Dx7Param::ChorusMix => self.chorus.set_mix_slewed(v.clamp(0.0, 1.0)),
            Dx7Param::DelayOn => {
                let on = v >= 0.5;
                if on && !self.delay_on {
                    self.delay.reset();
                    self.delay_gate = 0.0; // fade in over ~15 ms
                }
                self.delay_on = on;
            }
            Dx7Param::DelayTime => self.delay.set_delay_time_slewed(v.clamp(0.02, 1.5)),
            Dx7Param::DelayFeedback => self.delay.set_feedback_slewed(v.clamp(0.0, 0.85)),
            Dx7Param::DelayMix => self.delay.set_mix_slewed(v.clamp(0.0, 1.0)),
            Dx7Param::DistOn => {
                let on = v >= 0.5;
                if on && !self.dist_on {
                    self.dist_gate = 0.0; // fade in over ~15 ms
                }
                self.dist_on = on;
            }
            Dx7Param::DistType => self.dist.set_type(DistortionType::from_index(v as u8)),
            Dx7Param::DistDrive => self.dist.set_drive(v),
            Dx7Param::DistMix => self.dist.set_mix(v),
            Dx7Param::ReverbOn => {
                let on = v >= 0.5;
                if on && !self.reverb_on {
                    self.reverb_gate = 0.0; // fade in over ~15 ms
                }
                self.reverb_on = on;
            }
            Dx7Param::ReverbRoom => self.reverb.set_room_size(v),
            Dx7Param::ReverbDamp => self.reverb.set_damping(v),
            Dx7Param::ReverbMix => self.reverb.set_mix(v),
        }
        // Volume changes while silent snap; while sounding they slew in
        // render_chunk. (Runs for every arm — cheap and only mutates
        // when idle.)
        self.snap_master_gain_if_idle();
    }

    pub fn set_master_volume(&mut self, v: f32) {
        self.patch.master_volume = v.clamp(0.0, 1.0);
        self.snap_master_gain_if_idle();
    }
    pub fn set_bpm(&mut self, bpm: f32) {
        self.bpm = bpm.clamp(20.0, 300.0);
        self.delay.set_bpm(bpm);
    }
    pub fn bpm(&self) -> f32 {
        self.bpm
    }
    pub fn chorus_on(&self) -> bool {
        self.chorus_on
    }
    pub fn delay_on(&self) -> bool {
        self.delay_on
    }
    pub fn dist_on(&self) -> bool {
        self.dist_on
    }
    pub fn reverb_on(&self) -> bool {
        self.reverb_on
    }
    /// FX units for the UI state mirror (the subtractive's web surface
    /// publishes these in `/patch`; params live on the units themselves).
    pub fn dist(&self) -> &Distortion {
        &self.dist
    }
    pub fn chorus(&self) -> &Chorus {
        &self.chorus
    }
    pub fn delay(&self) -> &Delay {
        &self.delay
    }
    pub fn reverb(&self) -> &Reverb {
        &self.reverb
    }
    pub fn set_voice_cap(&mut self, n: usize) {
        self.cap = n.clamp(1, self.voices.len());
    }
    pub fn active_voice_count(&self) -> usize {
        self.voices[..self.cap].iter().filter(|v| v.active).count()
    }

    /// Governor hook: force the quietest voice into key-up and report it.
    pub fn shed_voice(&mut self) -> Option<u8> {
        let idx = self.voices[..self.cap]
            .iter()
            .enumerate()
            .filter(|(_, v)| v.active)
            .min_by(|(_, a), (_, b)| {
                let ea: f32 = a.ops.iter().map(|o| o.env.level as f32).sum();
                let eb: f32 = b.ops.iter().map(|o| o.env.level as f32).sum();
                ea.partial_cmp(&eb).unwrap_or(core::cmp::Ordering::Equal)
            })
            .map(|(i, _)| i)?;
        let v = &mut self.voices[idx];
        let note = v.note;
        Self::keyoff(v);
        Some(note)
    }
}

/// The legacy 4-op factory bank converted to DX7 voices. Each preset keeps
/// its original routing via `custom_flags` and its legacy algorithm index
/// via `legacy_alg`; categories carry over from `FmPreset`.
pub fn factory_bank_dx7() -> Vec<Dx7Voice> {
    crate::presets::factory_bank()
        .iter()
        .map(crate::syx::fm_preset_to_dx7)
        .collect()
}

/// Translate a firmware/UI wire param (`FmParam`, as carried by
/// `FmCommand`) into the equivalent `Dx7Param`.
///
/// Op index rule: firmware per-op params are addressed by 0-based `i`
/// (the web/OLED "OP n" control sends i = n-1), and web "OP n" means DX7
/// OP n — DX7 OP n is internal index 6-n, so `FmParam::OpX(i)` →
/// `Dx7Param::OpX(5-i)` (i clamped to 0..5).
///
/// `v` is currently unused: the wire value passes through unchanged for
/// every mappable param EXCEPT `Feedback` — the wire is 0..1 while
/// `Dx7Param::Feedback` takes DX7 units 0..7, so the CALLER must scale
/// `v * 7.0` when the returned param is `Dx7Param::Feedback`. (Scaling
/// here is impossible — this function returns only the param; scaling in
/// the setter would change `Dx7Param`'s native DX7-unit contract.)
///
/// Returns `None` for params with no DX7 equivalent (none today — every
/// `FmParam` maps).
pub fn dx7_param_from_fm(p: FmParam, _v: f32) -> Option<Dx7Param> {
    let op = |i: u8| 5 - i.min(5);
    // Packed web index (web_op*4+seg) → packed internal index.
    let seg = |i: u8| op(i / 4) * 4 + i % 4;
    Some(match p {
        FmParam::Algorithm => Dx7Param::Algorithm,
        FmParam::Feedback => Dx7Param::Feedback,
        FmParam::OpRatio(i) => Dx7Param::OpRatio(op(i)),
        FmParam::OpLevel(i) => Dx7Param::OpLevel(op(i)),
        FmParam::OpAttack(i) => Dx7Param::OpAttack(op(i)),
        FmParam::OpDecay(i) => Dx7Param::OpDecay(op(i)),
        FmParam::OpSustain(i) => Dx7Param::OpSustain(op(i)),
        FmParam::OpRelease(i) => Dx7Param::OpRelease(op(i)),
        FmParam::OpEnvRate(i) => Dx7Param::OpEnvRate(seg(i)),
        FmParam::OpEnvLevel(i) => Dx7Param::OpEnvLevel(seg(i)),
        FmParam::OpMode(i) => Dx7Param::OpMode(op(i)),
        FmParam::OpCoarse(i) => Dx7Param::OpCoarse(op(i)),
        FmParam::OpFine(i) => Dx7Param::OpFine(op(i)),
        FmParam::OpDetune(i) => Dx7Param::OpDetune(op(i)),
        FmParam::OpRateScale(i) => Dx7Param::OpRateScale(op(i)),
        FmParam::OpAms(i) => Dx7Param::OpAms(op(i)),
        FmParam::OpKvs(i) => Dx7Param::OpKvs(op(i)),
        FmParam::OpBreakpoint(i) => Dx7Param::OpBreakpoint(op(i)),
        FmParam::OpLeftDepth(i) => Dx7Param::OpLeftDepth(op(i)),
        FmParam::OpRightDepth(i) => Dx7Param::OpRightDepth(op(i)),
        FmParam::OpLeftCurve(i) => Dx7Param::OpLeftCurve(op(i)),
        FmParam::OpRightCurve(i) => Dx7Param::OpRightCurve(op(i)),
        FmParam::OpMute(i) => Dx7Param::OpMute(op(i)),
        FmParam::PitchRate(s) => Dx7Param::PitchRate(s),
        FmParam::PitchLevel(s) => Dx7Param::PitchLevel(s),
        FmParam::LfoSpeed => Dx7Param::LfoSpeed,
        FmParam::LfoDelay => Dx7Param::LfoDelay,
        FmParam::LfoPmd => Dx7Param::LfoPmd,
        FmParam::LfoAmd => Dx7Param::LfoAmd,
        FmParam::LfoWave => Dx7Param::LfoWave,
        FmParam::LfoKeySync => Dx7Param::LfoKeySync,
        FmParam::OscKeySync => Dx7Param::OscKeySync,
        FmParam::PitchModSens => Dx7Param::PitchModSens,
        FmParam::Transpose => Dx7Param::Transpose,
        FmParam::MasterVolume => Dx7Param::MasterVolume,
        FmParam::VoiceCap => Dx7Param::VoiceCap,
        FmParam::Bpm => Dx7Param::Bpm,
        FmParam::ChorusOn => Dx7Param::ChorusOn,
        FmParam::ChorusRate => Dx7Param::ChorusRate,
        FmParam::ChorusDepth => Dx7Param::ChorusDepth,
        FmParam::ChorusMix => Dx7Param::ChorusMix,
        FmParam::DelayOn => Dx7Param::DelayOn,
        FmParam::DelayTime => Dx7Param::DelayTime,
        FmParam::DelayFeedback => Dx7Param::DelayFeedback,
        FmParam::DelayMix => Dx7Param::DelayMix,
        FmParam::DistOn => Dx7Param::DistOn,
        FmParam::DistType => Dx7Param::DistType,
        FmParam::DistDrive => Dx7Param::DistDrive,
        FmParam::DistMix => Dx7Param::DistMix,
        FmParam::ReverbOn => Dx7Param::ReverbOn,
        FmParam::ReverbRoom => Dx7Param::ReverbRoom,
        FmParam::ReverbDamp => Dx7Param::ReverbDamp,
        FmParam::ReverbMix => Dx7Param::ReverbMix,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syx::fm_preset_to_dx7;
    use crate::presets::factory_bank;

    fn render_n(e: &mut Dx7Engine, n: usize) -> f32 {
        let mut peak = 0.0f32;
        for _ in 0..n {
            let s = e.next_sample_stereo();
            assert!(s.left.is_finite() && s.right.is_finite(), "NaN/inf sample");
            peak = peak.max(s.left.abs()).max(s.right.abs());
        }
        peak
    }

    /// A loud carrier-only patch on the given DX7 algorithm.
    fn loud_patch(alg: u8) -> Dx7Voice {
        let mut v = Dx7Voice::init_patch();
        v.algorithm = alg;
        v.feedback = 0;
        for o in v.ops.iter_mut() {
            o.rates = [99, 99, 99, 80];
            o.levels = [99, 99, 99, 0];
            o.out_level = 99;
            o.coarse = 1;
            o.detune = 7;
            o.kvs = 0;
            o.rate_scale = 0;
        }
        v.master_volume = 1.0;
        v
    }

    #[test]
    fn every_dx7_algorithm_renders() {
        for alg in 0..32 {
            let mut e = Dx7Engine::new(4, 44100);
            e.apply_voice(&loud_patch(alg));
            e.receive_event(SynthEvent::note_on_midi(60, 127));
            let peak = render_n(&mut e, 4410);
            assert!(peak > 0.005, "algorithm {alg} produced silence/near-silence (peak {peak})");
        }
    }

    #[test]
    fn modulator_changes_output() {
        // Algorithm 5 (idx 4): 6-op cascade — carrier OP1 driven by OP2.
        // Compare high-frequency energy (sum of |Δsample|) with the
        // modulator (OP2) at ol 99 vs ol 0.
        let hf_energy = |v: &Dx7Voice| -> f32 {
            let mut e = Dx7Engine::new(1, 44100);
            e.apply_voice(v);
            e.receive_event(SynthEvent::note_on_midi(60, 127));
            let mut prev = e.next_sample_stereo().left;
            let mut acc = 0.0f32;
            for _ in 0..8820 {
                let s = e.next_sample_stereo().left;
                acc += (s - prev).abs();
                prev = s;
            }
            acc
        };
        let on = loud_patch(4);
        let mut off = loud_patch(4);
        off.ops[1].out_level = 0; // kill the modulator feeding the fb op
        let a = hf_energy(&on);
        let b = hf_energy(&off);
        assert!(a > b * 1.2, "modulator inaudible: {a} vs {b}");
    }

    #[test]
    fn feedback_changes_output_and_stays_finite() {
        let mk = |fb: u8| {
            let mut v = loud_patch(0); // cascade, fb on OP6
            v.feedback = fb;
            v
        };
        // Feedback reshapes the waveform more than the peak — compare
        // sample streams, not just peaks.
        let mut dry = Dx7Engine::new(1, 44100);
        dry.apply_voice(&mk(0));
        dry.receive_event(SynthEvent::note_on_midi(60, 127));
        let mut wet = Dx7Engine::new(1, 44100);
        wet.apply_voice(&mk(7));
        wet.receive_event(SynthEvent::note_on_midi(60, 127));
        let mut diff = 0.0f32;
        let mut wet_peak = 0.0f32;
        for _ in 0..22050 {
            let a = dry.next_sample_stereo().left;
            let b = wet.next_sample_stereo().left;
            diff += (a - b).abs();
            wet_peak = wet_peak.max(b.abs());
        }
        assert!(wet_peak.is_finite() && wet_peak < 2.0, "feedback blew up: {wet_peak}");
        assert!(diff > 1.0, "feedback inaudible: Σ|Δ|={diff}");
    }

    #[test]
    fn velocity_scales_output() {
        let mut v = loud_patch(31); // all carriers
        for o in v.ops.iter_mut() {
            o.kvs = 7;
        }
        let mut loud = Dx7Engine::new(1, 44100);
        loud.apply_voice(&v);
        loud.receive_event(SynthEvent::note_on_midi(60, 127));
        let hi = render_n(&mut loud, 22050);
        let mut soft = Dx7Engine::new(1, 44100);
        soft.apply_voice(&v);
        soft.receive_event(SynthEvent::note_on_midi(60, 30));
        let lo = render_n(&mut soft, 22050);
        assert!(lo > 1e-5, "low velocity silent: {lo}");
        assert!(hi > lo * 1.2, "velocity inaudible: {hi} vs {lo}");
    }

    #[test]
    fn envelope_sustains_and_frees() {
        let mut v = loud_patch(31);
        for o in v.ops.iter_mut() {
            o.levels = [99, 99, 80, 0]; // sustain at L3, L4 = 0
        }
        let mut e = Dx7Engine::new(2, 44100);
        e.apply_voice(&v);
        e.receive_event(SynthEvent::note_on_midi(60, 110));
        render_n(&mut e, 44100);
        let sus = render_n(&mut e, 44100);
        assert!(sus > 0.005, "sustain silent: {sus}");
        e.receive_event(SynthEvent::note_off(60));
        render_n(&mut e, 44100 * 2);
        assert_eq!(e.active_voice_count(), 0, "voice should have freed");
    }

    #[test]
    fn op_switch_silences() {
        let mut v = loud_patch(31);
        v.op_switch = 0;
        let mut e = Dx7Engine::new(1, 44100);
        e.apply_voice(&v);
        e.receive_event(SynthEvent::note_on_midi(60, 127));
        assert_eq!(render_n(&mut e, 4410), 0.0);
    }

    #[test]
    fn factory_presets_convert_and_render() {
        for p in factory_bank() {
            let dv = fm_preset_to_dx7(&p);
            assert!(dv.custom_flags.is_some());
            let mut e = Dx7Engine::new(4, 44100);
            e.apply_voice(&dv);
            for n in [60u8, 64, 67, 72, 76] {
                e.receive_event(SynthEvent::note_on_midi(n, 110));
            }
            let peak = render_n(&mut e, 22050);
            assert!(peak > 0.005, "preset {} went silent", p.name);
            assert!(peak < 2.0, "preset {} clipped: {peak}", p.name);
        }
    }

    #[test]
    fn dx7_param_from_fm_maps_every_fmparam() {
        use crate::engine::FmParam as F;
        // Op index rule: web "OP n" sends i = n-1 → DX7 internal 6-n.
        // OP1 (i=0) → internal 5; OP6 (i=5) → internal 0.
        assert!(matches!(
            dx7_param_from_fm(F::OpLevel(0), 0.5),
            Some(Dx7Param::OpLevel(5))
        ));
        assert!(matches!(
            dx7_param_from_fm(F::OpRatio(3), 2.0),
            Some(Dx7Param::OpRatio(2))
        ));
        assert!(matches!(
            dx7_param_from_fm(F::OpAttack(5), 0.5),
            Some(Dx7Param::OpAttack(0))
        ));
        let all = [
            F::Algorithm, F::Feedback, F::OpRatio(0), F::OpLevel(0),
            F::OpAttack(0), F::OpDecay(0), F::OpSustain(0), F::OpRelease(0),
            F::MasterVolume, F::VoiceCap, F::Bpm, F::ChorusOn, F::ChorusRate,
            F::ChorusDepth, F::ChorusMix, F::DelayOn, F::DelayTime,
            F::DelayFeedback, F::DelayMix,
        ];
        for p in all {
            assert!(dx7_param_from_fm(p, 0.5).is_some(), "{p:?} unmapped");
        }
    }

    #[test]
    fn dx7_param_setters_touch_the_live_patch() {
        let mut e = Dx7Engine::new(2, 44100);
        e.apply_voice(&Dx7Voice::init_patch());
        e.set_param(Dx7Param::OpAttack(5), 0.5);
        assert_eq!(e.patch.ops[5].rates[0], 50);
        e.set_param(Dx7Param::OpDecay(5), 1.0);
        assert_eq!(e.patch.ops[5].rates[1], 99);
        e.set_param(Dx7Param::OpRelease(5), 0.0);
        assert_eq!(e.patch.ops[5].rates[3], 0);
        e.set_param(Dx7Param::OpSustain(5), 0.4);
        assert_eq!(e.patch.ops[5].levels[1], 40);
        assert_eq!(e.patch.ops[5].levels[2], 40);
        // OpRatio v = index into RATIOS: 9 → 6.0 → (coarse 6, fine 0).
        e.set_param(Dx7Param::OpRatio(5), 9.0);
        assert_eq!((e.patch.ops[5].coarse, e.patch.ops[5].fine), (6, 0));
        e.set_param(Dx7Param::OpRatio(5), 0.0); // 0.5 → coarse 0
        assert_eq!(e.patch.ops[5].coarse, 0);
        // OpMute flips the op_switch bit.
        e.set_param(Dx7Param::OpMute(5), 0.0);
        assert_eq!(e.patch.op_switch & (1 << 5), 0);
        e.set_param(Dx7Param::OpMute(5), 1.0);
        assert_eq!(e.patch.op_switch & (1 << 5), 1 << 5);
        // Algorithm selection retires a legacy routing override.
        let mut v = Dx7Voice::init_patch();
        v.custom_flags = Some(crate::syx::LEGACY_ALG_FLAGS[2]);
        v.legacy_alg = Some(2);
        e.apply_voice(&v);
        assert!(e.patch.custom_flags.is_some());
        e.set_param(Dx7Param::Algorithm, 4.0);
        assert_eq!(e.patch.algorithm, 4);
        assert!(e.patch.custom_flags.is_none());
    }

    #[test]
    fn factory_bank_dx7_preserves_metadata() {
        let bank = factory_bank_dx7();
        assert_eq!(bank.len(), factory_bank().len());
        for v in &bank {
            assert!(v.custom_flags.is_some());
            assert!(v.legacy_alg.is_some());
            assert_ne!(v.category, "DX7");
        }
        assert_eq!(bank[0].category, "Keys");
    }

    #[test]
    fn bend_shifts_inc() {
        let mut e = Dx7Engine::new(1, 44100);
        e.apply_voice(&loud_patch(31));
        e.receive_event(SynthEvent::note_on_midi(60, 127));
        render_n(&mut e, 64);
        let inc0 = e.voices[0].ops[5].inc;
        e.receive_event(SynthEvent::pitch_bend(1.0));
        render_n(&mut e, 64);
        let inc1 = e.voices[0].ops[5].inc;
        let ratio = inc1 as f64 / inc0 as f64;
        assert!((ratio - 2f64.powf(2.0 / 12.0)).abs() < 0.01, "ratio={ratio}");
    }

    // ------------------------------------------------------------------
    // MIDI expression (CC / aftertouch)
    // ------------------------------------------------------------------

    /// Sustaining patch: env parks at L3 until key-up, then decays.
    fn sustaining_patch() -> Dx7Voice {
        let mut v = loud_patch(31);
        for o in v.ops.iter_mut() {
            o.levels = [99, 99, 80, 0];
            o.rates = [99, 99, 99, 60];
        }
        v
    }

    #[test]
    fn sustain_pedal_holds_and_releases() {
        let mut e = Dx7Engine::new(2, 44100);
        e.apply_voice(&sustaining_patch());
        e.receive_event(SynthEvent::note_on_midi(60, 110));
        render_n(&mut e, 22050);
        e.receive_event(SynthEvent::control_change(64, 127)); // pedal down
        e.receive_event(SynthEvent::note_off(60));
        assert!(e.voices[0].held, "voice not marked held");
        // Still sounding well past a normal release window.
        let held_peak = render_n(&mut e, 44100);
        assert!(held_peak > 0.005, "held voice went silent: {held_peak}");
        assert_eq!(e.active_voice_count(), 1);
        e.receive_event(SynthEvent::control_change(64, 0)); // pedal up
        assert!(!e.voices[0].held, "voice still held after pedal-up");
        render_n(&mut e, 44100 * 2);
        assert_eq!(e.active_voice_count(), 0, "held voice never released");
    }

    #[test]
    fn sustain_pedal_steal_and_toggles_no_zombies() {
        let mut e = Dx7Engine::new(1, 44100); // cap 1 → every new note steals
        e.apply_voice(&sustaining_patch());
        e.receive_event(SynthEvent::control_change(64, 127));
        e.receive_event(SynthEvent::note_on_midi(60, 110));
        render_n(&mut e, 4410);
        e.receive_event(SynthEvent::note_off(60));
        assert!(e.voices[0].held);
        // Stealing the held-but-not-released voice frees it outright:
        // the slot is reused immediately for the new note.
        e.receive_event(SynthEvent::note_on_midi(64, 110));
        assert_eq!(e.voices[0].note, 64);
        assert!(e.voices[0].active && !e.voices[0].held);
        // Pedal toggles with held/retriggered notes must not leave
        // zombie voices or stuck held flags.
        e.receive_event(SynthEvent::note_off(64));
        assert!(e.voices[0].held);
        e.receive_event(SynthEvent::control_change(64, 0)); // up: release
        e.receive_event(SynthEvent::control_change(64, 127)); // down again
        e.receive_event(SynthEvent::note_on_midi(67, 110));
        e.receive_event(SynthEvent::note_off(67));
        e.receive_event(SynthEvent::control_change(64, 0));
        render_n(&mut e, 44100 * 2);
        assert_eq!(e.active_voice_count(), 0, "zombie voice survived");
        assert!(e.voices.iter().all(|v| !v.held), "stuck held flag");
    }

    #[test]
    fn cc123_all_notes_off_releases_and_honors_pedal() {
        // Without the pedal, CC123 behaves like note_off on every voice.
        let mut e = Dx7Engine::new(4, 44100);
        e.apply_voice(&sustaining_patch());
        for n in [60u8, 64, 67] {
            e.receive_event(SynthEvent::note_on_midi(n, 110));
        }
        render_n(&mut e, 4410);
        e.receive_event(SynthEvent::control_change(123, 0));
        render_n(&mut e, 44100 * 2);
        assert_eq!(e.active_voice_count(), 0, "cc123 voices never freed");

        // With the pedal down, CC123 marks voices held instead.
        let mut e = Dx7Engine::new(4, 44100);
        e.apply_voice(&sustaining_patch());
        e.receive_event(SynthEvent::control_change(64, 127));
        e.receive_event(SynthEvent::note_on_midi(60, 110));
        render_n(&mut e, 4410);
        e.receive_event(SynthEvent::control_change(123, 0));
        assert!(e.voices[0].held, "cc123 ignored sustain pedal");
        let held_peak = render_n(&mut e, 22050);
        assert!(held_peak > 0.005, "cc123+pedal voice went silent");
        e.receive_event(SynthEvent::control_change(64, 0));
        render_n(&mut e, 44100 * 2);
        assert_eq!(e.active_voice_count(), 0);
    }

    #[test]
    fn cc120_all_sound_off_kills_immediately() {
        let mut e = Dx7Engine::new(4, 44100);
        e.apply_voice(&sustaining_patch());
        e.receive_event(SynthEvent::control_change(64, 127)); // pedal held
        for n in [60u8, 64] {
            e.receive_event(SynthEvent::note_on_midi(n, 110));
        }
        e.receive_event(SynthEvent::note_off(60)); // held by pedal
        render_n(&mut e, 4410);
        e.receive_event(SynthEvent::control_change(120, 0));
        assert_eq!(e.active_voice_count(), 0, "cc120 left voices active");
        assert!(e.voices.iter().all(|v| !v.held));
        // The currently-buffered chunk (≤64 samples) may still carry
        // pre-kill audio; the NEXT chunk must be pure silence.
        render_n(&mut e, 64);
        assert_eq!(render_n(&mut e, 64), 0.0, "cc120 kept sounding");
    }

    #[test]
    fn mod_wheel_and_aftertouch_add_pitch_mod() {
        // lfo_pmd = 0 patch: with no controller the LFO pitch mod is
        // silent; wheel/aftertouch raise it toward full depth.
        let mk = || {
            let mut v = loud_patch(31);
            v.lfo_pmd = 0;
            v.lfo_amd = 0;
            v.lfo_speed = 60;
            v.lfo_delay = 0;
            v.pitch_mod_sens = 7;
            v
        };
        let render = |e: &mut Dx7Engine, n: usize| -> Vec<f32> {
            (0..n).map(|_| e.next_sample_stereo().left).collect()
        };
        // Baseline: no CC at all; explicit wheel=0 must be IDENTICAL
        // (mod_eff == 0 → the patch's pmd path runs bit-for-bit).
        let mut a = Dx7Engine::new(1, 44100);
        a.apply_voice(&mk());
        a.receive_event(SynthEvent::note_on_midi(60, 127));
        let mut b = Dx7Engine::new(1, 44100);
        b.apply_voice(&mk());
        b.receive_event(SynthEvent::control_change(1, 0));
        b.receive_event(SynthEvent::note_on_midi(60, 127));
        let sa = render(&mut a, 22050);
        let sb = render(&mut b, 22050);
        assert_eq!(sa, sb, "wheel=0 changed the sound");

        // Wheel at max: same engine now gets full LFO depth → streams
        // diverge once the LFO runs (skip the first few chunks).
        let mut c = Dx7Engine::new(1, 44100);
        c.apply_voice(&mk());
        c.receive_event(SynthEvent::control_change(1, 127));
        c.receive_event(SynthEvent::note_on_midi(60, 127));
        let sc = render(&mut c, 22050);
        let diff: f32 = sa
            .iter()
            .zip(sc.iter())
            .skip(1024)
            .map(|(x, y)| (x - y).abs())
            .sum();
        assert!(diff > 1.0, "mod wheel inaudible: Σ|Δ|={diff}");

        // Aftertouch feeds the same channel.
        let mut d = Dx7Engine::new(1, 44100);
        d.apply_voice(&mk());
        d.receive_event(SynthEvent::aftertouch(1.0));
        d.receive_event(SynthEvent::note_on_midi(60, 127));
        let sd = render(&mut d, 22050);
        let diff_at: f32 = sa
            .iter()
            .zip(sd.iter())
            .skip(1024)
            .map(|(x, y)| (x - y).abs())
            .sum();
        assert!(diff_at > 1.0, "aftertouch inaudible: Σ|Δ|={diff_at}");
    }

    #[test]
    fn master_volume_ramps_without_clicks() {
        let mut e = Dx7Engine::new(1, 44100);
        e.apply_voice(&loud_patch(31));
        e.receive_event(SynthEvent::note_on_midi(60, 127));
        render_n(&mut e, 22050); // settle: env at sustain, gain at target
        // Step master volume to 0 mid-note, then back to 1 — both must
        // ramp (no single-sample jump above ~0.1 at the boundary).
        for target in [0.0f32, 1.0] {
            e.set_param(Dx7Param::MasterVolume, target);
            let mut prev = e.next_sample_stereo();
            let mut max_jump = 0.0f32;
            for _ in 0..4410 {
                let s = e.next_sample_stereo();
                max_jump = max_jump
                    .max((s.left - prev.left).abs())
                    .max((s.right - prev.right).abs());
                prev = s;
            }
            assert!(
                max_jump < 0.1,
                "volume step to {target} clicked: Δ={max_jump}"
            );
        }
    }

    #[test]
    fn cc7_scales_master_volume() {
        let mut e = Dx7Engine::new(1, 44100);
        e.apply_voice(&loud_patch(31));
        e.receive_event(SynthEvent::note_on_midi(60, 127));
        let full = render_n(&mut e, 22050);
        assert!(full > 0.05);
        e.receive_event(SynthEvent::control_change(7, 0));
        render_n(&mut e, 4410); // let the ~30 ms ramp converge
        let muted = render_n(&mut e, 22050);
        assert!(muted < full * 0.05, "cc7=0 not muted: {muted} vs {full}");
        e.receive_event(SynthEvent::control_change(7, 64));
        render_n(&mut e, 4410); // settle the ramp again
        let half = render_n(&mut e, 22050);
        assert!(
            half > full * 0.3 && half < full * 0.7,
            "cc7=64 off scale: {half} vs {full}"
        );
    }

    #[test]
    fn fx_toggles_fade_in_without_step() {
        let mut e = Dx7Engine::new(2, 44100);
        e.apply_voice(&sustaining_patch());
        e.receive_event(SynthEvent::note_on_midi(60, 110));
        render_n(&mut e, 22050);
        // Enabling chorus mid-note must not step the output harder than
        // the sounding signal's own sample-to-sample slew.
        e.set_param(Dx7Param::ChorusOn, 1.0);
        e.set_param(Dx7Param::DelayOn, 1.0);
        let mut prev = e.next_sample_stereo();
        let mut max_jump = 0.0f32;
        for _ in 0..4410 {
            let s = e.next_sample_stereo();
            max_jump = max_jump
                .max((s.left - prev.left).abs())
                .max((s.right - prev.right).abs());
            prev = s;
        }
        assert!(max_jump < 0.15, "fx enable stepped: Δ={max_jump}");
        // Gates converge to 1 (fully wet path) within ~15 ms.
        assert_eq!(e.chorus_gate, 1.0);
        assert_eq!(e.delay_gate, 1.0);
    }
}
