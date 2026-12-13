//! FM preset schema + factory bank.
//!
//! `OpParams` are normalized (0..1 for levels/envelopes, index into
//! `engine::RATIOS` for the ratio) so the web UI and `set_param` share the
//! same value space.

/// Per-operator patch data. `ratio` indexes `engine::RATIOS`
/// ([0.5,1,1.5,2,2.5,3,3.5,4,5,6,7,8,9,10,12,16]).
#[derive(Clone, Copy)]
pub struct OpParams {
    pub ratio: u8,
    pub level: f32,
    pub attack: f32,
    pub decay: f32,
    pub sustain: f32,
    pub release: f32,
}

impl OpParams {
    pub const fn new(ratio: u8, level: f32, attack: f32, decay: f32, sustain: f32, release: f32) -> Self {
        Self { ratio, level, attack, decay, sustain, release }
    }
}

#[derive(Clone)]
pub struct FmPreset {
    pub name: &'static str,
    pub category: &'static str,
    pub algorithm: u8,
    pub feedback: f32,
    pub ops: [OpParams; 4],
    pub master_volume: f32,
}

// Shorthand for readable preset tables below.
const fn op(r: u8, l: f32, a: f32, d: f32, s: f32, rel: f32) -> OpParams {
    OpParams::new(r, l, a, d, s, rel)
}

pub fn factory_bank() -> Vec<FmPreset> {
    vec![
        FmPreset {
            name: "E.Piano 1",
            category: "Keys",
            // Pairs: carrier+mod duo ×2 — the classic glassy tine.
            algorithm: 1,
            feedback: 0.0,
            ops: [
                op(1, 0.95, 0.00, 0.38, 0.00, 0.28), // carrier A
                op(1, 0.70, 0.00, 0.55, 0.05, 0.30), // carrier B (fundamental weight)
                op(4, 0.80, 0.00, 0.22, 0.00, 0.25), // mod → B (bell edge)
                op(1, 0.55, 0.00, 0.18, 0.00, 0.22), // mod → A
            ],
            master_volume: 0.75,
        },
        FmPreset {
            name: "Crystal Bell",
            category: "Bell",
            algorithm: 2, // (3+4)→2→1
            feedback: 0.15,
            ops: [
                op(1, 0.95, 0.00, 0.55, 0.00, 0.75),
                op(2, 0.75, 0.00, 0.50, 0.00, 0.70),
                op(7, 0.65, 0.00, 0.30, 0.00, 0.50),
                op(9, 0.50, 0.00, 0.22, 0.00, 0.45),
            ],
            master_volume: 0.65,
        },
        FmPreset {
            name: "FM Bass",
            category: "Bass",
            algorithm: 0, // cascade for a sharp attack transient
            feedback: 0.30,
            ops: [
                op(1, 1.00, 0.00, 0.28, 0.85, 0.10),
                op(1, 0.75, 0.00, 0.20, 0.10, 0.10),
                op(3, 0.55, 0.00, 0.10, 0.00, 0.08),
                op(2, 0.35, 0.00, 0.06, 0.00, 0.06),
            ],
            master_volume: 0.80,
        },
        FmPreset {
            name: "Brass Pad",
            category: "Brass",
            algorithm: 4, // broadcast: op4 drives all carriers
            feedback: 0.10,
            ops: [
                op(1, 0.85, 0.12, 0.25, 0.80, 0.35),
                op(1, 0.80, 0.14, 0.25, 0.75, 0.35),
                op(2, 0.55, 0.16, 0.30, 0.60, 0.40),
                op(1, 0.45, 0.10, 0.35, 0.50, 0.40),
            ],
            master_volume: 0.65,
        },
        FmPreset {
            name: "Marimba",
            category: "Pluck",
            algorithm: 0,
            feedback: 0.0,
            ops: [
                op(1, 1.00, 0.00, 0.16, 0.00, 0.15),
                op(4, 0.65, 0.00, 0.08, 0.00, 0.10),
                op(1, 0.35, 0.00, 0.05, 0.00, 0.08),
                op(5, 0.30, 0.00, 0.03, 0.00, 0.05),
            ],
            master_volume: 0.80,
        },
        FmPreset {
            name: "Warm Pad",
            category: "Pad",
            algorithm: 6, // additive stack + light FM on op1
            feedback: 0.0,
            ops: [
                op(1, 0.80, 0.30, 0.35, 0.85, 0.55),
                op(2, 0.45, 0.35, 0.35, 0.80, 0.55),
                op(3, 0.30, 0.40, 0.40, 0.75, 0.60),
                op(1, 0.20, 0.25, 0.45, 0.70, 0.60),
            ],
            master_volume: 0.60,
        },
        FmPreset {
            name: "Pluck Bass",
            category: "Bass",
            algorithm: 1,
            feedback: 0.2,
            ops: [
                op(1, 0.95, 0.00, 0.24, 0.30, 0.12),
                op(1, 0.70, 0.00, 0.30, 0.20, 0.12),
                op(2, 0.65, 0.00, 0.10, 0.00, 0.10),
                op(1, 0.55, 0.00, 0.08, 0.00, 0.08),
            ],
            master_volume: 0.80,
        },
        FmPreset {
            name: "Vibraphone",
            category: "Bell",
            algorithm: 2,
            feedback: 0.0,
            ops: [
                op(1, 0.95, 0.00, 0.50, 0.00, 0.55),
                op(4, 0.50, 0.00, 0.45, 0.00, 0.50),
                op(4, 0.45, 0.00, 0.30, 0.00, 0.40),
                op(1, 0.30, 0.00, 0.20, 0.00, 0.35),
            ],
            master_volume: 0.70,
        },
        FmPreset {
            name: "Drawbar Organ",
            category: "Organ",
            algorithm: 7, // pure additive — ratios act as drawbars
            feedback: 0.0,
            ops: [
                op(0, 0.95, 0.00, 0.00, 1.00, 0.06), // 0.5× sub
                op(1, 0.80, 0.00, 0.00, 1.00, 0.06), // fundamental
                op(3, 0.55, 0.00, 0.00, 1.00, 0.06), // 2nd harmonic
                op(5, 0.35, 0.00, 0.00, 1.00, 0.06), // 3rd harmonic
            ],
            master_volume: 0.65,
        },
        FmPreset {
            name: "Growl Lead",
            category: "Lead",
            algorithm: 0,
            feedback: 0.85, // heavy op4 self-feedback = sawtooth-ish edge
            ops: [
                op(1, 0.90, 0.02, 0.30, 0.90, 0.25),
                op(1, 0.70, 0.02, 0.30, 0.60, 0.25),
                op(2, 0.60, 0.02, 0.25, 0.50, 0.22),
                op(1, 0.55, 0.02, 0.20, 0.45, 0.20),
            ],
            master_volume: 0.55,
        },
        FmPreset {
            name: "Ice Keys",
            category: "Keys",
            algorithm: 3, // stack + free carrier
            feedback: 0.05,
            ops: [
                op(1, 0.90, 0.00, 0.45, 0.10, 0.45),
                op(2, 0.60, 0.00, 0.40, 0.00, 0.40),
                op(6, 0.50, 0.00, 0.25, 0.00, 0.30),
                op(9, 0.40, 0.00, 0.15, 0.00, 0.25),
            ],
            master_volume: 0.70,
        },
        FmPreset {
            name: "Tubular",
            category: "Bell",
            algorithm: 1,
            feedback: 0.0,
            ops: [
                op(4, 0.85, 0.00, 0.65, 0.00, 0.85),
                op(1, 0.75, 0.00, 0.75, 0.00, 0.90),
                op(7, 0.60, 0.00, 0.45, 0.00, 0.60),
                op(3, 0.50, 0.00, 0.35, 0.00, 0.50),
            ],
            master_volume: 0.60,
        },
    ]
}
