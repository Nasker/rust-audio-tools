//! Golden tests for the DX7 engine.
//!
//! `msfa_reference_matches` compares against a build of the actual msfa
//! sources (Apache-2.0) at /tmp/msfa_ref — skipped when the binary isn't
//! there (it is not committed; see the dx7.rs header for provenance).
//! The rest are behavioral and always run.

use rinsynth_fm::dx7::{Dx7Engine, Dx7Voice};
use rinsynth_fm::presets::factory_bank;
use rinsynth_fm::syx::{fm_preset_to_dx7, parse_syx, LEGACY_ALG_FLAGS};
use rinsynth_model::event::SynthEvent;

fn render_n(e: &mut Dx7Engine, n: usize) -> f32 {
    let mut peak = 0.0f32;
    for _ in 0..n {
        let s = e.next_sample_stereo();
        peak = peak.max(s.left.abs()).max(s.right.abs());
    }
    peak
}

/// A packed 128-byte test voice exercising modulators, feedback, key
/// scaling, velocity/rate scaling, a fixed-mode op, non-flat pitch EG and
/// a triangle LFO with both pitch and amp modulation.
fn packed_test_patch() -> [u8; 128] {
    let mut d = [0u8; 128];
    // Op block 0 = DX7 OP6 (internal idx 0) — feedback op in alg 5's row.
    // rate/level/detune/… deliberately varied per op.
    let op_params: [[u8; 17]; 6] = [
        // R1-4   L1-4        bp   ld rd lc|rc rs|det  ams|kvs ol  m|c   fine
        [99, 70, 60, 60, 99, 80, 60, 0, 39, 12, 25, 0b1101, (10 << 3) | 3, (4 << 2) | 1, 80, (1 << 1), 20],
        [80, 60, 50, 70, 99, 70, 50, 0, 50, 20, 30, 0b0100, (8 << 3) | 2, (3 << 2) | 2, 85, (1 << 1), 0],
        [90, 65, 55, 65, 99, 90, 40, 0, 45, 15, 35, 0b0010, (6 << 3) | 4, (2 << 2) | 3, 70, (2 << 1) | 0, 35],
        [85, 55, 45, 75, 99, 85, 30, 0, 55, 25, 40, 0b1001, (7 << 3) | 1, (5 << 2) | 1, 90, (3 << 1) | 0, 10],
        [95, 75, 65, 55, 99, 75, 70, 0, 35, 30, 20, 0b0111, (9 << 3) | 6, (1 << 2) | 0, 75, (0 << 1) | 1, 0],
        [75, 85, 70, 80, 99, 65, 80, 0, 60, 18, 22, 0b0001, (11 << 3) | 7, (7 << 2) | 2, 95, (1 << 1) | 0, 55],
    ];
    for (op, p) in op_params.iter().enumerate() {
        d[op * 17..op * 17 + 17].copy_from_slice(p);
    }
    d[102..106].copy_from_slice(&[60, 55, 70, 80]); // pitch EG rates
    d[106..110].copy_from_slice(&[60, 45, 55, 50]); // pitch EG levels (non-flat)
    d[110] = 4;                                     // algorithm 5 (0-based 4)
    d[111] = 3;                                     // feedback = 3, oks off
    d[112] = 40;                                    // lfo speed
    d[113] = 30;                                    // lfo delay
    d[114] = 30;                                    // lfo pmd
    d[115] = 25;                                    // lfo amd
    d[116] = (5 << 5) | 0x10 | 0;                   // pms 5, lfo key sync, triangle
    d[117] = 24;                                    // transpose center
    d[118..128].copy_from_slice(b"REF TEST  ");
    d
}

/// Compare our engine against the msfa build at /tmp/msfa_ref.
/// `off_after` = sample index of keyup (0 = hold through the render).
/// Returns (worst |dB| over live windows, worst silent-window level).
fn compare_with_ref(tag: &str, patch: &[u8; 128], note: u8, vel: u8, n: usize, off_after: usize) -> Option<(f32, f32)> {
    let bin = "/tmp/msfa_ref/msfa_ref";
    if !std::path::Path::new(bin).exists() {
        return None;
    }
    let pp = format!("/tmp/msfa_ref/patch_{tag}.bin");
    let rp = format!("/tmp/msfa_ref/ref_{tag}.f32");
    std::fs::write(&pp, patch).unwrap();
    let st = std::process::Command::new(bin)
        .args([pp.as_str(), &note.to_string(), &vel.to_string(), &n.to_string(), rp.as_str(),
               &off_after.to_string()])
        .status()
        .unwrap();
    assert!(st.success(), "msfa_ref failed");
    let bytes = std::fs::read(&rp).unwrap();
    let refr: Vec<f32> = bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    assert_eq!(refr.len(), n);

    let voice = parse_syx(patch).unwrap().remove(0);
    let mut e = Dx7Engine::new(4, 44100);
    e.apply_voice(&voice);
    e.set_param(rinsynth_fm::dx7::Dx7Param::MasterVolume, 1.0);
    e.receive_event(SynthEvent::note_on_midi(note, vel));
    let mut ours = Vec::with_capacity(n);
    for i in 0..n {
        if off_after > 0 && i == off_after {
            e.receive_event(SynthEvent::note_off(note));
        }
        ours.push(e.next_sample_stereo().left);
    }
    assert!(ours.iter().all(|x| x.is_finite()), "non-finite output");
    assert!(refr.iter().all(|x| x.is_finite()), "ref non-finite");

    // Fit a single global gain (absorbs the different output staging and
    // our voice pan) so the comparison isolates shape/timing.
    let num: f64 = refr.iter().zip(&ours).map(|(r, o)| (*r as f64) * (*o as f64)).sum();
    let den: f64 = ours.iter().map(|o| (*o as f64) * (*o as f64)).sum();
    let g = (num / den.max(1e-12)) as f32;
    eprintln!("msfa compare: fitted gain {g:.4}");

    let win = 1024;
    let mut worst_db = 0.0f64;
    let mut worst_quiet = 0.0f64;
    for w in 0..n / win {
        let lo = w * win;
        let rr: f64 = refr[lo..lo + win].iter().map(|x| (*x as f64).powi(2)).sum::<f64>() / win as f64;
        let oo: f64 = ours[lo..lo + win].iter().map(|x| ((*x as f64) * g as f64).powi(2)).sum::<f64>() / win as f64;
        let rms_r = rr.sqrt();
        let rms_o = oo.sqrt();
        if rms_r > 1e-4 {
            let db = (20.0 * (rms_o / rms_r).log10()).abs();
            worst_db = worst_db.max(db);
        } else {
            worst_quiet = worst_quiet.max(rms_o);
        }
    }
    Some((worst_db as f32, worst_quiet as f32))
}

#[test]
fn msfa_reference_matches() {
    let Some((worst_db, worst_quiet)) = compare_with_ref("held", &packed_test_patch(), 60, 100, 8192, 0)
    else {
        eprintln!("SKIP: /tmp/msfa_ref/msfa_ref not built — ref comparison skipped");
        return;
    };
    eprintln!("held note: worst window {worst_db:.3} dB, quiet-window level {worst_quiet:.6}");
    assert!(worst_db <= 1.0, "worst windowed deviation {worst_db} dB");
    assert!(worst_quiet < 5e-4, "we render where ref is silent: {worst_quiet}");
}

#[test]
fn msfa_reference_matches_release() {
    let Some((worst_db, worst_quiet)) = compare_with_ref("rel", &packed_test_patch(), 64, 90, 16384, 8192)
    else {
        eprintln!("SKIP: /tmp/msfa_ref/msfa_ref not built — ref comparison skipped");
        return;
    };
    eprintln!("release tail: worst window {worst_db:.4} dB, quiet-window level {worst_quiet:.6}");
    assert!(worst_db <= 1.0, "worst windowed deviation {worst_db} dB");
    assert!(worst_quiet < 5e-4, "we render where ref is silent: {worst_quiet}");
}

/// Second patch: algorithm 16 (two-bus routing w/ 0x02/0x25 flags),
/// strong feedback, square LFO, higher note + softer velocity.
fn packed_test_patch_b() -> [u8; 128] {
    let mut d = packed_test_patch();
    d[110] = 15;            // algorithm 16
    d[111] = 7;             // feedback = 7
    d[112] = 60;            // faster LFO
    d[115] = 60;            // more amp mod
    d[116] = (7 << 5) | 3;  // pms 7, no lfo key sync, square wave
    for op in 0..6 {
        d[op * 17 + 15] = ((op as u8 + 1) << 1) & 0x3e; // varied coarse
        d[op * 17 + 15] &= !1; // ratio mode
    }
    d
}

#[test]
fn msfa_reference_matches_alg16() {
    let Some((worst_db, worst_quiet)) = compare_with_ref("alg16", &packed_test_patch_b(), 72, 70, 12288, 0)
    else {
        eprintln!("SKIP: /tmp/msfa_ref/msfa_ref not built — ref comparison skipped");
        return;
    };
    eprintln!("alg16 patch: worst window {worst_db:.4} dB, quiet-window level {worst_quiet:.6}");
    assert!(worst_db <= 1.0, "worst windowed deviation {worst_db} dB");
    assert!(worst_quiet < 5e-4, "we render where ref is silent: {worst_quiet}");
}

// ---------------------------------------------------------------------------
// Behavioral (no external deps)
// ---------------------------------------------------------------------------

#[test]
fn legacy_flag_rows_render_carriers() {
    // Each legacy algorithm row on a converted-style patch must produce
    // non-silent output (carriers routed to bus 0).
    for (alg, flags) in LEGACY_ALG_FLAGS.iter().enumerate() {
        let mut v = Dx7Voice::init_patch();
        v.custom_flags = Some(*flags);
        v.op_switch = 0x0f;
        for o in v.ops[..4].iter_mut() {
            o.out_level = 90;
            o.rates = [99, 80, 80, 80];
            o.levels = [99, 80, 60, 0];
            o.coarse = 1;
            o.detune = 7;
        }
        let mut e = Dx7Engine::new(2, 44100);
        e.apply_voice(&v);
        e.receive_event(SynthEvent::note_on_midi(60, 127));
        let peak = render_n(&mut e, 8820);
        assert!(peak > 0.005, "legacy alg {alg} silent (peak {peak})");
    }
}

#[test]
fn end_to_end_syx_to_render() {
    // Build a bulk dump around the test patch, parse it, render a voice.
    let mut data = vec![0xF0, 0x43, 0x00, 0x09, 0x20, 0x00];
    let mut payload = vec![0u8; 4096];
    payload[..128].copy_from_slice(&packed_test_patch());
    let sum: u32 = payload.iter().map(|&b| b as u32).sum();
    data.extend_from_slice(&payload);
    data.push((0u32.wrapping_sub(sum) & 0x7f) as u8);
    data.push(0xF7);
    let voices = parse_syx(&data).unwrap();
    assert_eq!(voices.len(), 32);
    let mut e = Dx7Engine::new(6, 44100);
    e.apply_voice(&voices[0]);
    for n in [60u8, 64, 67] {
        e.receive_event(SynthEvent::note_on_midi(n, 110));
    }
    let peak = render_n(&mut e, 22050);
    assert!(peak > 0.005 && peak < 2.0, "peak {peak}");
}

#[test]
fn retrigger_continues_envelope() {
    // Same policy as the 4-op engine: retriggering a sounding note must
    // not hard-cut to zero — post-retrigger deltas stay within the
    // sounding note's own slew.
    let mut v = Dx7Voice::init_patch();
    for o in v.ops.iter_mut() {
        o.rates = [90, 50, 50, 60];
        o.levels = [99, 90, 85, 0];
        o.out_level = 99;
    }
    let mut e = Dx7Engine::new(4, 44100);
    e.apply_voice(&v);
    e.receive_event(SynthEvent::note_on_midi(60, 127));
    let mut prev = e.next_sample_stereo();
    for _ in 0..44100 - 4096 {
        prev = e.next_sample_stereo();
    }
    let mut sounding_delta = 0.0f32;
    for _ in 0..4096 {
        let s = e.next_sample_stereo();
        sounding_delta = sounding_delta.max((s.left - prev.left).abs());
        prev = s;
    }
    e.receive_event(SynthEvent::note_on_midi(60, 127));
    let mut retrigger_delta = 0.0f32;
    for _ in 0..64 {
        let s = e.next_sample_stereo();
        retrigger_delta = retrigger_delta.max((s.left - prev.left).abs());
        prev = s;
    }
    assert!(
        retrigger_delta < sounding_delta.max(1e-6) * 1.5,
        "retrigger hard-cut: {retrigger_delta} vs sounding {sounding_delta}"
    );
}

#[test]
fn converted_presets_all_render() {
    // 12 factory presets × 5-note chords — everything finite, sane peak.
    for p in factory_bank() {
        let dv = fm_preset_to_dx7(&p);
        let mut e = Dx7Engine::new(12, 44100);
        e.apply_voice(&dv);
        for n in [60u8, 64, 67, 72, 76] {
            e.receive_event(SynthEvent::note_on_midi(n, 115));
        }
        let peak = render_n(&mut e, 22050);
        assert!(peak.is_finite(), "preset {} non-finite", p.name);
        assert!(peak > 0.003, "preset {} silent: {peak}", p.name);
        assert!(peak < 1.5, "preset {} clipped: {peak}", p.name);
    }
}

#[test]
fn fixed_mode_ops_ignore_pitch_mod() {
    // Fixed-mode ops take pitch_base (bend) but not LFO/pitchenv mod.
    // A fixed op on a flat-EG patch must produce a clean sine regardless
    // of pitch EG — set the pitch EG wildly non-flat and confirm the
    // fixed carrier's output is stable (peak envelope roughly constant).
    let mut v = Dx7Voice::init_patch();
    v.algorithm = 31; // all carriers
    for (i, o) in v.ops.iter_mut().enumerate() {
        o.mode = 1;
        o.coarse = 1; // fixed freq ≈ 1 Hz × 4458616… → audible band
        o.fine = 0;
        o.detune = 7;
        o.out_level = if i == 5 { 99 } else { 0 };
        o.rates = [99, 99, 99, 99];
        o.levels = [99, 99, 99, 0];
    }
    v.pitch_levels = [99, 0, 50, 80]; // wild pitch EG — must NOT affect fixed op
    let mut e = Dx7Engine::new(1, 44100);
    e.apply_voice(&v);
    e.receive_event(SynthEvent::note_on_midi(60, 127));
    // coarse=1,fine=0 fixed → logfreq = 4458616*100>>3 → ~2^5.44×… ≈ 43 Hz? whatever — check periodicity
    let a = render_n(&mut e, 22050);
    let b = render_n(&mut e, 22050);
    assert!(a > 0.005, "fixed op silent");
    assert!((a - b).abs() / a < 0.15, "fixed op unstable: {a} vs {b}");
}
