//! Golden A/B: frozen pre-refactor engine vs the chunked render loop.
//! Events are only sent at chunk boundaries (multiples of 64) because the
//! new engine applies them per-chunk.

#[path = "ref_engine/engine_ref.rs"]
mod engine_ref;

// The copied engine references `crate::presets::FmPreset`.
pub mod presets {
    pub use rinsynth_fm::presets::*;
}

use rinsynth_fm::{factory_bank, FmEngine, FmParam, FmPreset};
use rinsynth_model::event::SynthEvent;

const TOL: f32 = 2e-3;
const WIN: usize = 1024;

/// Map the live engine's FmParam onto the frozen copy's identical enum.
fn ref_param(p: FmParam) -> engine_ref::FmParam {
    use engine_ref::FmParam as R;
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

/// Windowed check for every case: per 1024-sample window, if ref RMS is
/// above silence (1e-4) the new engine must track it within ±0.5 dB;
/// below that the new engine must also be silent (RMS ≤ 2e-4).
/// `strict` (fb==0 patches) additionally applies the absolute tolerances,
/// but only over the first 4096 samples: the reference engine accumulates
/// phase in f32 in [0,1), drifting up to ~2^-25 turn/sample, and the exact
/// u32 accumulator makes late differences mostly measure that reference
/// drift — worst on high-ratio ops.
fn render_case(name: &str, preset: &FmPreset, script: &Script, total: usize) {
    const STRICT_N: usize = 4096;
    let strict = preset.feedback == 0.0;
    let mut a = engine_ref::FmEngine::new(8, 44100);
    let mut b = FmEngine::new(8, 44100);
    a.apply_preset(preset);
    b.apply_preset(preset);
    let mut max_diff = 0.0f32;
    let mut early_max_diff = 0.0f32;
    let mut sum_sq_diff = 0.0f64;
    let mut sum_sq_ref = 0.0f64;
    let mut early_sq_diff = 0.0f64;
    let mut early_sq_ref = 0.0f64;
    let mut tail_sq_diff = 0.0f64;
    let mut worst_db = 0.0f32;
    let mut win_sq_ref = 0.0f64;
    let mut win_sq_new = 0.0f64;
    let mut win_len = 0usize;
    let mut script_idx = 0usize;
    let mut check_window = |sq_ref: f64,
                          sq_new: f64,
                          len: usize,
                          w: usize,
                          name: &str,
                          worst_db: &mut f32| {
        let rms_ref = (sq_ref / (len as f64 * 2.0)).sqrt();
        let rms_new = (sq_new / (len as f64 * 2.0)).sqrt();
        if rms_ref > 1e-4 {
            let db = (20.0 * (rms_new / rms_ref).log10()).abs() as f32;
            *worst_db = worst_db.max(db);
            assert!(db <= 0.5, "{name}: window {w} off by {db:.3} dB");
        } else {
            assert!(
                rms_new <= 2e-4,
                "{name}: window {w} ref-silent but new rms={rms_new:.6}"
            );
        }
    };
    let mut w = 0usize;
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
        for (x, y) in [(sa.left, sb.left), (sa.right, sb.right)] {
            assert!(x.is_finite() && y.is_finite(), "{name}: non-finite at {i}");
            assert!(x.abs() < 2.0 && y.abs() < 2.0, "{name}: |x|>=2 at {i}");
            let d = (x - y).abs();
            max_diff = max_diff.max(d);
            sum_sq_diff += d as f64 * d as f64;
            sum_sq_ref += x as f64 * x as f64;
            if i < STRICT_N {
                early_max_diff = early_max_diff.max(d);
                early_sq_diff += d as f64 * d as f64;
                early_sq_ref += x as f64 * x as f64;
            }
            if i >= total.saturating_sub(STRICT_N) {
                tail_sq_diff += d as f64 * d as f64;
            }
            win_sq_ref += x as f64 * x as f64;
            win_sq_new += y as f64 * y as f64;
        }
        win_len += 1;
        if win_len == WIN {
            check_window(win_sq_ref, win_sq_new, win_len, w, name, &mut worst_db);
            w += 1;
            win_sq_ref = 0.0;
            win_sq_new = 0.0;
            win_len = 0;
        }
    }
    if win_len > 0 {
        check_window(win_sq_ref, win_sq_new, win_len, w, name, &mut worst_db);
    }
    let tail_n = total.min(STRICT_N);
    let early_rms_diff = (early_sq_diff / (STRICT_N.min(total) as f64 * 2.0)).sqrt() as f32;
    let early_rms_ref = (early_sq_ref / (STRICT_N.min(total) as f64 * 2.0)).sqrt() as f32;
    let tail_rms_diff = (tail_sq_diff / (tail_n as f64 * 2.0)).sqrt() as f32;
    let rms_diff = (sum_sq_diff / (total as f64 * 2.0)).sqrt() as f32;
    let rms_ref = (sum_sq_ref / (total as f64 * 2.0)).sqrt() as f32;
    let rms_lim = 1e-3 * early_rms_ref + 1e-7;
    eprintln!(
        "{name}: mode={} max_abs_diff[0..{STRICT_N}]={early_max_diff:.6} (all={max_diff:.6}) \
         rms_diff[0..{STRICT_N}]={early_rms_diff:.7} \
         rms_diff[tail]={tail_rms_diff:.7} rms_ref={rms_ref:.5} rms_limit={rms_lim:.7} \
         worst_win={worst_db:.3}dB",
        if strict { "strict" } else { "windowed-only" }
    );
    let _ = (rms_diff, rms_ref);
    if strict {
        assert!(
            early_max_diff < TOL,
            "{name}: early max_abs_diff {early_max_diff} >= {TOL}"
        );
        assert!(
            early_rms_diff <= rms_lim,
            "{name}: early rms_diff {early_rms_diff} > {rms_lim}"
        );
    }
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
        render_case(&format!("preset[{i}] '{}'", p.name), p, &script, 8192 + 16384);
    }
}

#[test]
fn feedback_loop_matches() {
    let mut p = factory_bank()[0].clone();
    p.algorithm = 0;
    p.feedback = 0.7;
    p.ops.iter_mut().for_each(|o| o.level = 0.9);
    let script = [(0, on(64, 120))];
    render_case("cascade fb=0.7", &p, &script, 8192);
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
    render_case("voice steal cap=2", &p, &script, 8192);
}

#[test]
fn pitch_bend_matches() {
    let p = factory_bank()[0].clone();
    let script = [
        (0, on(60, 110)),
        (2048, bend(0.8)),
        (4096, bend(-0.5)),
    ];
    render_case("pitch bend", &p, &script, 8192);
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
    render_case("fx chorus+delay", &p, &script, 32768);
}
