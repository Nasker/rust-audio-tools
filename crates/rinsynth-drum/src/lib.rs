//! rinsynth-drum — 808/909-style hybrid drum engine.
//!
//! 12 mono parts, each either a synthesized model or a loaded sample, into
//! a stereo mixer with per-part level/pan/send → a 3-slot serial send-FX
//! chain → master tube saturation + stereo-linked limiting. An internal
//! sample-accurate step sequencer (8 patterns × 16 steps, swing, internal
//! BPM or 24 PPQN MIDI clock) triggers parts inside the render loop.
//!
//! Choke groups: closed/open hats are one physical cymbal — they cut each
//! other. Everything else overlaps freely.

mod dsp_util;
mod fx;
mod models;
mod sample;
mod sequencer;
mod strip;

use rinsynth_dsp::embedded::soft_clip;
use rinsynth_model::types::{SampleRate, StereoSample};

pub use fx::{FxChain, FxKind};
pub use sample::SampleVoice;
pub use sample::MAX_SAMPLES;
pub use sequencer::{Pattern, Sequencer, StepFires, Transport, PATTERN_COUNT, STEPS};
pub use strip::{ChannelStrip, DType, FMode};

use models::{Bell, Clap, Cymbal, DrumVoice, Hat, Kick, Rim, Ride, Snare, Tom};

/// Scratch capacity per internal render chunk; the firmware uses smaller blocks.
const MAX_BLOCK: usize = 512;

/// The classic lineup, in part order. BD SD LT MT HT CH OH CY RD CP RS CB.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Part {
    Bd = 0,
    Sd,
    Lt,
    Mt,
    Ht,
    Ch,
    Oh,
    Cy,
    Rd,
    Cp,
    Rs,
    Cb,
}

pub const PART_COUNT: usize = 12;

pub const PART_NAMES: [&str; PART_COUNT] = [
    "BD", "SD", "LT", "MT", "HT", "CH", "OH", "CY", "RD", "CP", "RS", "CB",
];

impl Part {
    pub fn from_index(i: usize) -> Option<Self> {
        Some(match i {
            0 => Part::Bd,
            1 => Part::Sd,
            2 => Part::Lt,
            3 => Part::Mt,
            4 => Part::Ht,
            5 => Part::Ch,
            6 => Part::Oh,
            7 => Part::Cy,
            8 => Part::Rd,
            9 => Part::Cp,
            10 => Part::Rs,
            _ => Part::Cb,
        })
        .filter(|_| i < PART_COUNT)
    }

    /// GM-ish MIDI note for external triggering.
    pub fn midi_note(&self) -> u8 {
        match self {
            Part::Bd => 36,
            Part::Sd => 38,
            Part::Lt => 43,
            Part::Mt => 47,
            Part::Ht => 50,
            Part::Ch => 42,
            Part::Oh => 46,
            Part::Cy => 49,
            Part::Rd => 51,
            Part::Cp => 39,
            Part::Rs => 37,
            Part::Cb => 56,
        }
    }

    pub fn from_midi_note(note: u8) -> Option<Self> {
        Some(match note {
            36 | 35 => Part::Bd,
            38 | 40 => Part::Sd,
            43 | 41 => Part::Lt,
            45 | 47 => Part::Mt,
            48 | 50 => Part::Ht,
            42 | 44 => Part::Ch,
            46 => Part::Oh,
            49 | 52 | 55 | 57 => Part::Cy,
            51 | 53 | 59 => Part::Rd,
            39 => Part::Cp,
            37 | 60 => Part::Rs,
            54 | 56 => Part::Cb,
            _ => return None,
        })
    }
}

/// Per-part generic controls, all normalized 0..1 (pan 0..1 = L..R).
/// `tone` is model-specific color; the models document their mapping.
/// The channel-strip fields are wire enums: `fmode`/`dtype` 0=off, see
/// `strip::{FMode,DType}`; `fcut`/`fres`/`drv`/`dmix` are normalized.
#[derive(Clone, Copy)]
pub struct PartParams {
    pub tune: f32,
    pub decay: f32,
    pub tone: f32,
    pub level: f32,
    pub pan: f32,
    pub send: f32,
    /// Which send-FX slot (0..2) this part's send bus feeds.
    pub fxdst: u8,
    pub fmode: u8,
    pub fcut: f32,
    pub fres: f32,
    pub dtype: u8,
    pub drv: f32,
    pub dmix: f32,
}

impl Default for PartParams {
    fn default() -> Self {
        Self {
            tune: 0.5,
            decay: 0.5,
            tone: 0.5,
            level: 0.8,
            pan: 0.5,
            send: 0.0,
            fxdst: 0,
            fmode: 0,
            fcut: 1.0,
            fres: 0.0,
            dtype: 0,
            drv: 0.5,
            dmix: 1.0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum EngineKind {
    Model,
    Sample,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PartParam {
    Tune,
    Decay,
    Tone,
    Level,
    Pan,
    Send,
    FxDst,
    FMode,
    FCut,
    FRes,
    DType,
    Drv,
    DMix,
}

impl PartParam {
    pub fn from_name(s: &str) -> Option<Self> {
        Some(match s {
            "tune" => PartParam::Tune,
            "decay" => PartParam::Decay,
            "tone" => PartParam::Tone,
            "level" | "lvl" => PartParam::Level,
            "pan" => PartParam::Pan,
            "send" => PartParam::Send,
            "fxdst" | "fxd" => PartParam::FxDst,
            "fmode" => PartParam::FMode,
            "fcut" => PartParam::FCut,
            "fres" => PartParam::FRes,
            "dtype" => PartParam::DType,
            "drv" => PartParam::Drv,
            "dmix" => PartParam::DMix,
            _ => return None,
        })
    }
}

/// Per-part voice slot: the synthesized model is chosen by part identity;
/// a sample slot can shadow it.
enum Voice {
    Kick(Kick),
    Snare(Snare),
    Tom(Tom),
    Hat(Hat),
    Cymbal(Cymbal),
    Ride(Ride),
    Clap(Clap),
    Rim(Rim),
    Bell(Bell),
}

impl Voice {
    fn for_part(part: Part, sr: SampleRate) -> Self {
        match part {
            Part::Bd => Voice::Kick(Kick::new(sr)),
            Part::Sd => Voice::Snare(Snare::new(sr)),
            Part::Lt => Voice::Tom(Tom::new(sr, 80.0)),
            Part::Mt => Voice::Tom(Tom::new(sr, 125.0)),
            Part::Ht => Voice::Tom(Tom::new(sr, 185.0)),
            Part::Ch => Voice::Hat(Hat::new(sr, false)),
            Part::Oh => Voice::Hat(Hat::new(sr, true)),
            Part::Cy => Voice::Cymbal(Cymbal::new(sr)),
            Part::Rd => Voice::Ride(Ride::new(sr)),
            Part::Cp => Voice::Clap(Clap::new(sr)),
            Part::Rs => Voice::Rim(Rim::new(sr)),
            Part::Cb => Voice::Bell(Bell::new(sr)),
        }
    }
}

impl DrumVoice for Voice {
    fn trigger(&mut self, vel: f32, p: &PartParams) {
        match self {
            Voice::Kick(v) => v.trigger(vel, p),
            Voice::Snare(v) => v.trigger(vel, p),
            Voice::Tom(v) => v.trigger(vel, p),
            Voice::Hat(v) => v.trigger(vel, p),
            Voice::Cymbal(v) => v.trigger(vel, p),
            Voice::Ride(v) => v.trigger(vel, p),
            Voice::Clap(v) => v.trigger(vel, p),
            Voice::Rim(v) => v.trigger(vel, p),
            Voice::Bell(v) => v.trigger(vel, p),
        }
    }

    fn next_sample(&mut self) -> f32 {
        match self {
            Voice::Kick(v) => v.next_sample(),
            Voice::Snare(v) => v.next_sample(),
            Voice::Tom(v) => v.next_sample(),
            Voice::Hat(v) => v.next_sample(),
            Voice::Cymbal(v) => v.next_sample(),
            Voice::Ride(v) => v.next_sample(),
            Voice::Clap(v) => v.next_sample(),
            Voice::Rim(v) => v.next_sample(),
            Voice::Bell(v) => v.next_sample(),
        }
    }

    fn active(&self) -> bool {
        match self {
            Voice::Kick(v) => v.active(),
            Voice::Snare(v) => v.active(),
            Voice::Tom(v) => v.active(),
            Voice::Hat(v) => v.active(),
            Voice::Cymbal(v) => v.active(),
            Voice::Ride(v) => v.active(),
            Voice::Clap(v) => v.active(),
            Voice::Rim(v) => v.active(),
            Voice::Bell(v) => v.active(),
        }
    }

    fn choke(&mut self) {
        match self {
            Voice::Kick(v) => v.choke(),
            Voice::Snare(v) => v.choke(),
            Voice::Tom(v) => v.choke(),
            Voice::Hat(v) => v.choke(),
            Voice::Cymbal(v) => v.choke(),
            Voice::Ride(v) => v.choke(),
            Voice::Clap(v) => v.choke(),
            Voice::Rim(v) => v.choke(),
            Voice::Bell(v) => v.choke(),
        }
    }
}

struct PartSlot {
    voice: Voice,
    sample: SampleVoice,
    engine: EngineKind,
    params: PartParams,
    strip: strip::ChannelStrip,
}

struct TubeDrive {
    pre: f32,
    bias: f32,
    dc: f32,
    comp: f32,
}

impl TubeDrive {
    #[inline]
    fn saturate(&self, x: f32) -> f32 {
        (fast_tanh(x * self.pre + self.bias) - self.dc) * self.comp
    }
}

#[inline]
fn fast_tanh(y: f32) -> f32 {
    if y.abs() > 3.0 {
        y.signum()
    } else {
        let y2 = y * y;
        y * (27.0 + y2) / (27.0 + 9.0 * y2)
    }
}

struct MasterBus {
    env: f32,
    atk: f32,
    rel: f32,
}

impl MasterBus {
    fn new(sample_rate: SampleRate) -> Self {
        let sr = sample_rate as f32;
        Self {
            env: 0.0,
            atk: 1.0 - (-1.0 / (0.0005 * sr)).exp(),
            rel: 1.0 - (-1.0 / (0.065 * sr)).exp(),
        }
    }

    #[inline]
    #[cfg_attr(target_os = "espidf", link_section = ".iram1.text")]
    fn process(&mut self, s: StereoSample, tube: Option<&TubeDrive>, makeup: f32) -> StereoSample {
        let (mut l, mut r) = (s.left, s.right);
        if let Some(tube) = tube {
            l = tube.saturate(l);
            r = tube.saturate(r);
        }
        l *= makeup;
        r *= makeup;

        let pk = l.abs().max(r.abs());
        let response = if pk > self.env { self.atk } else { self.rel };
        self.env += response * (pk - self.env);

        const KNEE_LO: f32 = 0.74;
        const KNEE_HI: f32 = 0.94;
        const CEILING: f32 = 0.84;
        let gain = if self.env <= KNEE_LO {
            if self.env < 1e-20 {
                self.env = 0.0;
            }
            1.0
        } else if self.env < KNEE_HI {
            let t = (self.env - KNEE_LO) * 5.0;
            let out = KNEE_LO + (0.20 - 0.10 * t) * t;
            out / self.env
        } else {
            CEILING / self.env
        };
        StereoSample::new(soft_clip(l * gain), soft_clip(r * gain))
    }
}

/// The whole machine: parts + mixer + send FX + sequencer.
///
/// Parts are inline, not a Vec: a heap array lands in PSRAM on the target
/// and every per-sample voice access would cross the octal bus — the same
/// rule the sibling engines follow (engine struct rides the audio stack).
pub struct DrumEngine {
    sr: f32,
    parts: [PartSlot; PART_COUNT],
    pub seq: Sequencer,
    send_fx: fx::SendFx,
    /// How the three send slots interconnect (serial / parallel / chains).
    fx_chain: fx::FxChain,
    master_bus: MasterBus,
    /// Kit-blob drive encoding: 1.0 = clean, 6.0 = maximum drive.
    drive: f32,
}

impl DrumEngine {
    pub fn new(sample_rate: SampleRate) -> Self {
        Self {
            sr: sample_rate as f32,
            parts: std::array::from_fn(|i| {
                let part = Part::from_index(i).unwrap();
                PartSlot {
                    voice: Voice::for_part(part, sample_rate),
                    sample: SampleVoice::new(sample_rate),
                    engine: EngineKind::Model,
                    params: PartParams::default(),
                    strip: strip::ChannelStrip::new(sample_rate),
                }
            }),
            seq: Sequencer::new(sample_rate),
            send_fx: fx::SendFx::new(sample_rate),
            fx_chain: fx::FxChain::Serial,
            master_bus: MasterBus::new(sample_rate),
            drive: 1.0,
        }
    }

    // -- triggers -------------------------------------------------------

    /// Choke groups: hats are one cymbal — CH and OH cut each other.
    /// The cut is a fast ~5 ms fade, not a hard stop (avoids the click).
    fn apply_choke(&mut self, part: Part) {
        if part == Part::Ch || part == Part::Oh {
            let other = if part == Part::Ch { Part::Oh } else { Part::Ch };
            self.parts[other as usize].voice.choke();
            self.parts[other as usize].sample.choke();
        }
    }

    /// Trigger a part; velocity 0..127 → 0..1. Chokes first, then fires
    /// whichever engine is selected for the part.
    pub fn trigger(&mut self, part: Part, velocity: u8) {
        self.apply_choke(part);
        let vel = (velocity as f32 / 127.0).clamp(0.0, 1.0);
        let slot = &mut self.parts[part as usize];
        match slot.engine {
            EngineKind::Model => slot.voice.trigger(vel, &slot.params),
            EngineKind::Sample => {
                let p = slot.params;
                slot.sample.trigger(vel, &p, self.sr)
            }
        }
    }

    /// MIDI note-on mapping; `None` for unmapped notes.
    pub fn note_on(&mut self, note: u8, velocity: u8) {
        if let Some(p) = Part::from_midi_note(note) {
            self.trigger(p, velocity);
        }
    }

    // -- params ---------------------------------------------------------

    pub fn part_params(&self, part: Part) -> PartParams {
        self.parts[part as usize].params
    }

    /// Bulk-assign a part's params (kit restore) — same clamps as the
    /// individual setters. Non-finite fields are ignored (clamp passes
    /// NaN through, so a corrupt blob could otherwise poison a part).
    pub fn set_params(&mut self, part: Part, p: PartParams) {
        let slot = &mut self.parts[part as usize];
        let q = &mut slot.params;
        if p.tune.is_finite() {
            q.tune = p.tune.clamp(0.0, 1.0);
        }
        if p.decay.is_finite() {
            q.decay = p.decay.clamp(0.0, 1.0);
        }
        if p.tone.is_finite() {
            q.tone = p.tone.clamp(0.0, 1.0);
        }
        if p.level.is_finite() {
            q.level = p.level.clamp(0.0, 1.0);
        }
        if p.pan.is_finite() {
            q.pan = p.pan.clamp(0.0, 1.0);
        }
        if p.send.is_finite() {
            q.send = p.send.clamp(0.0, 1.0);
        }
        q.fxdst = p.fxdst.min(2);
        let fmode = p.fmode % 5;
        if q.fmode != fmode {
            q.fmode = fmode;
            slot.strip.invalidate_filter_mode();
        }
        if p.fcut.is_finite() {
            q.fcut = p.fcut.clamp(0.0, 1.0);
        }
        if p.fres.is_finite() {
            q.fres = p.fres.clamp(0.0, 1.0);
        }
        q.dtype = p.dtype % 5;
        if p.drv.is_finite() {
            q.drv = p.drv.clamp(0.0, 1.0);
        }
        if p.dmix.is_finite() {
            q.dmix = p.dmix.clamp(0.0, 1.0);
        }
    }

    pub fn set_part_param(&mut self, part: Part, param: PartParam, v: f32) {
        // NaN/Inf (malformed cmd values, corrupt blobs) would pass through
        // the clamps below and persist into kit blobs — drop them here.
        if !v.is_finite() {
            return;
        }
        let slot = &mut self.parts[part as usize];
        let p = &mut slot.params;
        match param {
            PartParam::Tune => p.tune = v.clamp(0.0, 1.0),
            PartParam::Decay => p.decay = v.clamp(0.0, 1.0),
            PartParam::Tone => p.tone = v.clamp(0.0, 1.0),
            PartParam::Level => p.level = v.clamp(0.0, 1.0),
            PartParam::Pan => p.pan = v.clamp(0.0, 1.0),
            PartParam::Send => p.send = v.clamp(0.0, 1.0),
            PartParam::FxDst => p.fxdst = (v as u8).min(2),
            PartParam::FMode => {
                let fmode = v as u8 % 5;
                if p.fmode != fmode {
                    p.fmode = fmode;
                    slot.strip.invalidate_filter_mode();
                }
            }
            PartParam::FCut => p.fcut = v.clamp(0.0, 1.0),
            PartParam::FRes => p.fres = v.clamp(0.0, 1.0),
            PartParam::DType => p.dtype = v as u8 % 5,
            PartParam::Drv => p.drv = v.clamp(0.0, 1.0),
            PartParam::DMix => p.dmix = v.clamp(0.0, 1.0),
        }
    }

    pub fn set_engine(&mut self, part: Part, kind: EngineKind) {
        self.parts[part as usize].engine = kind;
    }

    pub fn engine(&self, part: Part) -> EngineKind {
        self.parts[part as usize].engine
    }

    /// Load (or replace) a part's sample slot. Mono f32, native rate.
    pub fn load_sample(&mut self, part: Part, data: &[f32]) {
        self.parts[part as usize].sample.set_sample(data);
    }

    pub fn load_sample_i16(&mut self, part: Part, data: Vec<i16>) -> Vec<i16> {
        self.parts[part as usize].sample.set_sample_i16(data)
    }

    pub fn has_sample(&self, part: Part) -> bool {
        self.parts[part as usize].sample.has_sample()
    }

    /// The slot's PCM data (empty when unused) — for firmware persistence.
    pub fn sample_data(&self, part: Part) -> &[i16] {
        &self.parts[part as usize].sample.data
    }

    // -- master / FX ----------------------------------------------------

    /// Normalized master drive (0..1), stored in the kit's 1..6 encoding.
    pub fn set_drive(&mut self, v: f32) {
        if !v.is_finite() {
            return;
        }
        self.drive = 1.0 + v.clamp(0.0, 1.0) * 5.0;
    }

    /// Raw drive encoding (1.0 = clean) for persistence round-trips.
    pub fn drive(&self) -> f32 {
        self.drive
    }

    pub fn set_drive_raw(&mut self, v: f32) {
        if !v.is_finite() {
            return;
        }
        self.drive = v.clamp(1.0, 6.0);
    }

    pub fn set_fx_kind(&mut self, slot: usize, kind: FxKind) {
        self.send_fx.set_kind(slot, kind);
    }

    pub fn fx_kind(&self, slot: usize) -> FxKind {
        self.send_fx.kind(slot)
    }

    pub fn set_fx_param(&mut self, slot: usize, which: u8, v: f32) {
        self.send_fx.set_param(slot, which, v);
    }

    /// Last normalized p0/p1 written to an FX slot (kit blob read-back).
    pub fn fx_param(&self, slot: usize, which: u8) -> f32 {
        self.send_fx.param(slot, which)
    }

    /// Push the current tempo (UI BPM or tracked external MIDI clock) into
    /// tempo-synced send effects — currently the delay slots.
    pub fn set_fx_bpm(&mut self, bpm: f32) {
        self.send_fx.set_bpm(bpm);
    }

    /// Per-slot delay tempo sync: while on, the slot's time knob selects a
    /// beat division instead of a free 20 ms–1 s sweep.
    pub fn set_fx_sync(&mut self, slot: usize, on: bool) {
        self.send_fx.set_sync(slot, on);
    }

    pub fn fx_sync(&self, slot: usize) -> bool {
        self.send_fx.sync(slot)
    }

    /// How the three send slots interconnect (serial / parallel / chains).
    pub fn set_fx_chain(&mut self, chain: FxChain) {
        self.fx_chain = chain;
    }

    pub fn fx_chain(&self) -> FxChain {
        self.fx_chain
    }

    /// Any voice still sounding — UI/governor bookkeeping.
    pub fn active_voices(&self) -> usize {
        self.parts
            .iter()
            .filter(|p| match p.engine {
                EngineKind::Model => p.voice.active(),
                EngineKind::Sample => p.sample.active(),
            })
            .count()
    }

    // -- render ---------------------------------------------------------

    /// Render voices into a slice: `out` gets the dry mix and `sends` the
    /// three pre-FX send buses — each part's send lands on the bus its
    /// `fxdst` selects. All slices must be the same length.
    ///
    /// Part-major layout: inactive parts, the per-part pan gains and the
    /// send destination are resolved once per segment — per-sample
    /// trig/branches are what made idle rendering cost milliseconds.
    #[cfg_attr(target_os = "espidf", link_section = ".iram1.text")]
    fn render_segment(&mut self, out: &mut [StereoSample], sends: &mut [&mut [StereoSample]; 3]) {
        for s in out.iter_mut() {
            *s = StereoSample::ZERO;
        }
        for bus in sends.iter_mut() {
            bus.fill(StereoSample::ZERO);
        }
        for slot in self.parts.iter_mut() {
            let active = match slot.engine {
                EngineKind::Model => slot.voice.active(),
                EngineKind::Sample => slot.sample.active(),
            };
            if !active {
                continue;
            }
            // Equal-power pan (pan 0..1 → 0..π/2), resolved once per segment.
            let angle = slot.params.pan * std::f32::consts::FRAC_PI_2;
            let (gl, gr) = (angle.cos() * slot.params.level, angle.sin() * slot.params.level);
            let send_g = slot.params.send;
            let strip_on = slot.strip.active(&slot.params);
            if strip_on {
                slot.strip.sync(&slot.params);
            }
            let w = &mut *sends[(slot.params.fxdst % 3) as usize];
            for (o, w) in out.iter_mut().zip(w.iter_mut()) {
                let mut v = match slot.engine {
                    EngineKind::Model => slot.voice.next_sample(),
                    EngineKind::Sample => slot.sample.next_sample(),
                };
                if strip_on {
                    v = slot.strip.process(v, &slot.params);
                }
                if v == 0.0 {
                    continue;
                }
                o.left += v * gl;
                o.right += v * gr;
                w.left += v * send_g * gl;
                w.right += v * send_g * gr;
            }
        }
    }

    /// Render a block, firing sequencer steps at their exact sample offset.
    /// `out` is overwritten with dry mix + post-FX send return.
    #[cfg_attr(target_os = "espidf", link_section = ".iram1.text")]
    pub fn process_block(&mut self, out: &mut [StereoSample]) {
        let d = ((self.drive - 1.0) / 5.0).clamp(0.0, 1.0);
        let tube = (d > 0.001).then(|| {
            let bias = 0.08 * d;
            TubeDrive {
                pre: 1.0 + 3.5 * d * d,
                bias,
                dc: fast_tanh(bias),
                comp: 1.0 / (1.0 + 1.8 * d * d).sqrt(),
            }
        });
        let makeup = 1.10 + 0.25 * d;
        // Send-bus scratch on the stack — a heap buffer would land in PSRAM
        // and stall every sample write over the octal bus. `out` is chunked
        // to the scratch size; effects are per-sample, so chunk boundaries
        // don't change semantics.
        let mut send_scratch = [[StereoSample::ZERO; MAX_BLOCK]; 3];
        let [b0, b1, b2] = &mut send_scratch;
        let terminals = self.fx_chain.terminals();
        for chunk in out.chunks_mut(MAX_BLOCK) {
            let n = chunk.len();
            let mut done = 0usize;
            while done < n {
                let remaining = n - done;
                let seg = self
                    .seq
                    .next_event_in(remaining)
                    .unwrap_or(remaining)
                    .min(remaining);
                let mut seg_buses: [&mut [StereoSample]; 3] = [
                    &mut b0[done..done + seg],
                    &mut b1[done..done + seg],
                    &mut b2[done..done + seg],
                ];
                self.render_segment(&mut chunk[done..done + seg], &mut seg_buses);
                done += seg;
                if let Some(fires) = self.seq.advance(seg) {
                    for i in 0..fires.count {
                        let (part, vel) = fires.hits[i];
                        self.trigger(Part::from_index(part).unwrap(), vel);
                    }
                }
            }

            let mut buses: [&mut [StereoSample]; 3] =
                [&mut b0[..n], &mut b1[..n], &mut b2[..n]];
            self.send_fx.process_buses(&mut buses, self.fx_chain);
            let [t0, t1, t2] = terminals;
            for (i, o) in chunk.iter_mut().enumerate() {
                let mut wet = StereoSample::ZERO;
                if t0 {
                    wet = wet + b0[i];
                }
                if t1 {
                    wet = wet + b1[i];
                }
                if t2 {
                    wet = wet + b2[i];
                }
                *o = self.master_bus.process(*o + wet, tube.as_ref(), makeup);
            }
        }
    }
}
