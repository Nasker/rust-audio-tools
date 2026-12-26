//! Golden A/B: frozen u32-phase engine (pre-interleave, VOICE_POOL 8) vs
//! the live engine with interleaved inner loops and block FX.
//! Events are only sent at chunk boundaries (multiples of 64).
//! Interleaving preserves per-sample math and order, so output must be
//! BIT-IDENTICAL — except the FX scenario, where Chorus::process_block's
//! folded constants allow a 1e-4 tolerance.

#[path = "ref_engine/engine_u32.rs"]
mod engine_u32;

// The copied engine references `crate::presets::FmPreset`.
pub mod presets {
    pub use rinsynth_fm::presets::*;
}

use rinsynth_fm::{factory_bank, FmEngine, FmParam, FmPreset};
use rinsynth_model::event::SynthEvent;

/// Map the live engine's FmParam onto the frozen copy's identical enum.
fn ref_param(p: FmParam) -> engine_u32::FmParam {
    use engine_u32::FmParam as R;
    match p {
        FmParam::Algorithm => R::Algorithm,
        FmParam::Feedback => R::Feedback,
        FmParam::OpRatio(i) => R::OpRatio(i),
        FmParam::OpLevel(i) => R::OpLevel(i),
        FmParam::OpAttack(i) => R::OpAttack(i),
        FmParam::OpDecay(i) => R::OpDecay(i),
        FmParam::OpSustain(i) => R::OpSustain(i),
        FmParam::OpRelease(i) => R::OpRelease(i),
        FmParam::MasterVolume => R::MasterVolume,
        FmParam::VoiceCap => R::VoiceCap,
        FmParam::Bpm => R::Bpm,
        FmParam::ChorusOn => R::ChorusOn,
        FmParam::ChorusRate => R::ChorusRate,
        FmParam::ChorusDepth => R::ChorusDepth,
        FmParam::ChorusMix => R::ChorusMix,
        FmParam::DelayOn => R::DelayOn,
        FmParam::DelayTime => R::DelayTime,
        FmParam::DelayFeedback => R::DelayFeedback,
        FmParam::DelayMix => R::DelayMix,
        // Full-fidelity DX7 params have no counterpart in the frozen
        // reference engine — the golden tests never exercise them.
        _ => unreachable!("ref engine has no DX7 op/env/lfo params"),
    }
}

/// (sample_idx, action) — actions run before rendering that sample.
type Script = [(usize, Act)];

enum Act {
    Ev(SynthEvent),
    Param(FmParam, f32),
    Cap(usize),
}

fn on(note: u8, vel: u8) -> Act {
    Act::Ev(SynthEvent::note_on_midi(note, vel))
}
fn off(note: u8) -> Act {
    Act::Ev(SynthEvent::note_off(note))
}
fn bend(v: f32) -> Act {
    Act::Ev(SynthEvent::pitch_bend(v))
}

/// `tol == 0.0` demands exact equality; otherwise |diff| <= tol.
fn render_case(name: &str, preset: &FmPreset, script: &Script, total: usize, tol: f32) {
    let mut a = engine_u32::FmEngine::new(8, 44100);
    let mut b = FmEngine::new(8, 44100);
    a.apply_preset(preset);
    b.apply_preset(preset);
    // Scenarios stay within the frozen copy's 8-voice pool.
    a.set_voice_cap(8);
    b.set_voice_cap(8);
    let mut max_diff = 0.0f32;
    let mut script_idx = 0usize;
    for i in 0..total {
        while script_idx < script.len() && script[script_idx].0 == i {
            match &script[script_idx].1 {
                Act::Ev(e) => {
                    a.receive_event(*e);
                    b.receive_event(*e);
                }
                Act::Param(p, v) => {
                    a.set_param(ref_param(*p), *v);
                    b.set_param(*p, *v);
                }
                Act::Cap(n) => {
                    a.set_voice_cap(*n);
                    b.set_voice_cap(*n);
                }
            }
            script_idx += 1;
        }
        let sa = a.next_sample_stereo();
        let sb = b.next_sample_stereo();
        if tol == 0.0 {
            assert_eq!(sa.left, sb.left, "{name}: sample {i} left diverged");
            assert_eq!(sa.right, sb.right, "{name}: sample {i} right diverged");
        } else {
            let d = (sa.left - sb.left).abs().max((sa.right - sb.right).abs());
            max_diff = max_diff.max(d);
            assert!(d <= tol, "{name}: sample {i} diff {d} > {tol}");
        }
    }
    eprintln!("{name}: max_abs_diff={max_diff:.7} tol={tol:.7}");
}

#[test]
fn every_factory_preset_matches() {
    for (i, p) in factory_bank().iter().enumerate() {
        let script = [
            (0, on(60, 100)),
            (0, on(64, 110)),
            (0, on(67, 127)),
            (8192, off(60)),
            (8192, off(64)),
            (8192, off(67)),
        ];
        render_case(&format!("preset[{i}] '{}'", p.name), p, &script, 8192 + 16384, 0.0);
    }
}

#[test]
fn feedback_loop_matches() {
    let mut p = factory_bank()[0].clone();
    p.algorithm = 0;
    p.feedback = 0.7;
    p.ops.iter_mut().for_each(|o| o.level = 0.9);
    let script = [(0, on(64, 120))];
    render_case("cascade fb=0.7", &p, &script, 8192, 0.0);
}

#[test]
fn voice_stealing_matches() {
    let p = factory_bank()[0].clone();
    let script = [
        (0, Act::Cap(2)),
        (0, on(60, 110)),
        (64, on(64, 110)),
        (128, on(67, 110)),
        (192, on(72, 110)),
    ];
    render_case("voice steal cap=2", &p, &script, 8192, 0.0);
}

#[test]
fn pitch_bend_matches() {
    let p = factory_bank()[0].clone();
    let script = [
        (0, on(60, 110)),
        (2048, bend(0.8)),
        (4096, bend(-0.5)),
    ];
    render_case("pitch bend", &p, &script, 8192, 0.0);
}

#[test]
fn fx_chain_matches() {
    let p = factory_bank()[5].clone();
    let script = [
        (0, Act::Param(FmParam::ChorusOn, 1.0)),
        (0, Act::Param(FmParam::DelayOn, 1.0)),
        (0, on(60, 110)),
        (0, on(64, 110)),
        (0, on(67, 110)),
        (8192, off(60)),
        (8192, off(64)),
        (8192, off(67)),
    ];
    // Block-FX constant folding: chorus allows 1e-4, everything else exact.
    render_case("fx chorus+delay", &p, &script, 32768, 1e-4);
}
