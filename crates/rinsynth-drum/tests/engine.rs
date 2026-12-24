//! Host-side sanity tests for the drum engine. No golden reference exists
//! for these models — the checks are physical: voices make sound when
//! triggered, decay roughly at the rate their params claim, spectra land
//! in the right band, the sequencer fires on exact sample offsets, and
//! choke groups cut each other.

use rinsynth_drum::{
    DrumEngine, EngineKind, FxChain, FxKind, Part, PartParam, Transport, PATTERN_COUNT, STEPS,
};
use rinsynth_model::types::StereoSample;

const SR: u32 = 44100;

fn render(e: &mut DrumEngine, n: usize) -> Vec<StereoSample> {
    let mut buf = vec![StereoSample::ZERO; n];
    e.process_block(&mut buf);
    buf
}

fn rms(buf: &[StereoSample]) -> f32 {
    let s: f32 = buf
        .iter()
        .map(|x| x.left * x.left + x.right * x.right)
        .sum::<f32>();
    (s / (2 * buf.len()) as f32).sqrt()
}

fn peak(buf: &[StereoSample]) -> f32 {
    buf.iter()
        .map(|x| x.left.abs().max(x.right.abs()))
        .fold(0.0, f32::max)
}

/// Dominant frequency via zero crossings on the left channel.
fn dominant_hz(buf: &[StereoSample]) -> f32 {
    let mut crossings = 0usize;
    let mut last = buf[0].left;
    for s in buf.iter().skip(1) {
        if last <= 0.0 && s.left > 0.0 {
            crossings += 1;
        }
        last = s.left;
    }
    crossings as f32 * SR as f32 / buf.len() as f32
}

#[test]
fn every_part_makes_sound() {
    for i in 0..12 {
        let mut e = DrumEngine::new(SR);
        let part = Part::from_index(i).unwrap();
        e.trigger(part, 127);
        let buf = render(&mut e, SR as usize / 4);
        assert!(
            peak(&buf) > 0.05,
            "part {i} ({}) produced no output",
            rinsynth_drum::PART_NAMES[i]
        );
    }
}

#[test]
fn voices_decay_to_silence() {
    let mut e = DrumEngine::new(SR);
    e.set_part_param(Part::Bd, PartParam::Decay, 0.15); // ~short
    e.trigger(Part::Bd, 127);
    render(&mut e, SR as usize / 2); // let it decay
    let tail = render(&mut e, SR as usize / 4);
    assert!(rms(&tail) < 1e-3, "kick tail still sounding: {}", rms(&tail));
}

#[test]
fn kick_is_low() {
    let mut e = DrumEngine::new(SR);
    e.trigger(Part::Bd, 127);
    let buf = render(&mut e, SR as usize / 4);
    let f = dominant_hz(&buf);
    // Kick body should live in 35..150 Hz territory.
    assert!(f > 30.0 && f < 200.0, "kick dominant freq {f} Hz");
}

#[test]
fn hat_is_brighter_than_kick() {
    let mut e = DrumEngine::new(SR);
    e.trigger(Part::Bd, 127);
    let kick = render(&mut e, SR as usize / 4);
    let mut e = DrumEngine::new(SR);
    e.trigger(Part::Ch, 127);
    let hat = render(&mut e, SR as usize / 4);
    assert!(
        dominant_hz(&hat) > dominant_hz(&kick) * 4.0,
        "hat {}Hz vs kick {}Hz",
        dominant_hz(&hat),
        dominant_hz(&kick)
    );
}

#[test]
fn hats_choke_each_other() {
    let mut e = DrumEngine::new(SR);
    e.set_part_param(Part::Oh, PartParam::Decay, 1.0); // longest
    e.trigger(Part::Oh, 127);
    render(&mut e, SR as usize / 20); // OH ringing
    e.trigger(Part::Ch, 127);
    // OH's tail is collapsed by the choke: after ~50ms only CH's short
    // burst remains.
    render(&mut e, SR as usize / 10);
    let later = render(&mut e, SR as usize / 10);
    assert!(rms(&later) < 0.02, "open hat still ringing after choke");
}

#[test]
fn velocity_scales_level() {
    let render_vel = |vel| {
        let mut e = DrumEngine::new(SR);
        e.trigger(Part::Sd, vel);
        peak(&render(&mut e, SR as usize / 8))
    };
    let soft = render_vel(30);
    let hard = render_vel(127);
    assert!(hard > soft * 1.4, "vel127 {hard} vs vel30 {soft}");
}

#[test]
fn pan_pulls_stereo() {
    let mut e = DrumEngine::new(SR);
    e.set_part_param(Part::Rs, PartParam::Pan, 0.0); // hard left
    e.trigger(Part::Rs, 127);
    let buf = render(&mut e, SR as usize / 20);
    let l: f32 = buf.iter().map(|s| s.left.abs()).sum();
    let r: f32 = buf.iter().map(|s| s.right.abs()).sum();
    assert!(l > r * 5.0, "hard-left pan leaked right: l={l} r={r}");
}

#[test]
fn sample_voice_plays_back() {
    let mut e = DrumEngine::new(SR);
    let data: Vec<f32> = (0..4410)
        .map(|i| (i as f32 * 0.05).sin())
        .collect();
    e.load_sample(Part::Cb, &data);
    e.set_engine(Part::Cb, EngineKind::Sample);
    e.trigger(Part::Cb, 127);
    let buf = render(&mut e, 2000);
    assert!(peak(&buf) > 0.3);
}

#[test]
fn sample_voice_silent_without_data() {
    let mut e = DrumEngine::new(SR);
    e.set_engine(Part::Cb, EngineKind::Sample);
    e.trigger(Part::Cb, 127);
    let buf = render(&mut e, 2000);
    assert_eq!(peak(&buf), 0.0);
}

#[test]
fn sample_i16_swap_and_playback() {
    let mut e = DrumEngine::new(SR);
    let part = Part::Cb;
    let first = vec![i16::MIN, 0, i16::MAX];
    let original_ptr = first.as_ptr();
    assert!(e.load_sample_i16(part, first).is_empty());
    let old = e.load_sample_i16(part, vec![16384, -16384, 0]);
    assert_eq!(old, [i16::MIN, 0, i16::MAX]);
    assert_eq!(old.as_ptr(), original_ptr);
    assert_eq!(e.sample_data(part), [16384, -16384, 0]);

    e.set_engine(part, EngineKind::Sample);
    e.set_part_param(part, PartParam::Pan, 0.0);
    e.set_part_param(part, PartParam::Level, 1.0);
    e.set_part_param(part, PartParam::Tone, 0.0);
    e.set_part_param(part, PartParam::Tune, 0.25);
    e.set_part_param(part, PartParam::Decay, 1.0);
    e.trigger(part, 127);
    let out = render(&mut e, 2);
    let decay = (-9.2103 / (4.0 * SR as f32)).exp();
    assert!((out[0].left - 1.10 * 0.5 * decay).abs() < 1e-6);
    let interpolated = 0.5 - 0.5_f32.sqrt();
    assert!((out[1].left - 1.10 * interpolated * decay * decay).abs() < 1e-6);
    assert!(out.iter().all(|s| s.right == 0.0));
}

#[test]
fn active_voices_ignores_unselected_engine() {
    let mut e = DrumEngine::new(SR);
    assert_eq!(e.active_voices(), 0);
    e.trigger(Part::Bd, 127);
    assert_eq!(e.active_voices(), 1);
    e.set_engine(Part::Bd, EngineKind::Sample);
    assert_eq!(e.active_voices(), 0);
    e.set_engine(Part::Bd, EngineKind::Model);
    assert_eq!(e.active_voices(), 1);
}

#[test]
fn sequencer_fires_on_schedule() {
    let mut e = DrumEngine::new(SR);
    e.seq.set_bpm(120.0); // 16th = 5512.5 samples
    e.seq.set_step(0, 0, 127); // BD on step 0
    e.seq.transport(Transport::Start);
    let buf = render(&mut e, 12000);
    // First hit must land at sample 0.
    assert!(buf[0].left.abs() > 0.0 || buf[1].left.abs() > 0.0);
    // ~125ms window should contain exactly one more hit at ~5512.
    let rms_1k: f32 = {
        let s: f32 = buf[5450..5600]
            .iter()
            .map(|x| x.left * x.left)
            .sum::<f32>();
        (s / 150.0).sqrt()
    };
    assert!(rms_1k > 0.01, "no second hit near step 1");
}

#[test]
fn sequencer_transport_and_pattern_bank() {
    let mut e = DrumEngine::new(SR);
    assert_eq!(PATTERN_COUNT, 8);
    assert_eq!(STEPS, 16);
    e.seq.set_step(1, 4, 100);
    assert_eq!(e.seq.step_vel(1, 4), 100);
    e.seq.pattern_idx = 3;
    assert_eq!(e.seq.step_vel(1, 4), 0); // other pattern unaffected
    e.seq.transport(Transport::Start);
    assert!(e.seq.playing());
    e.seq.transport(Transport::Stop);
    assert!(!e.seq.playing());
}

#[test]
fn send_fx_wets_the_bus() {
    let mut e = DrumEngine::new(SR);
    e.set_fx_kind(0, FxKind::Delay);
    e.set_fx_param(0, 0, 0.05); // short time
    e.set_fx_param(0, 1, 0.4); // feedback
    e.set_part_param(Part::Sd, PartParam::Send, 1.0);
    e.trigger(Part::Sd, 127);
    let buf = render(&mut e, SR as usize / 2);
    // With a delay send, energy persists past the dry decay.
    let late: f32 = buf[12000..]
        .iter()
        .map(|s| s.left.abs())
        .fold(0.0, f32::max);
    assert!(late > 0.005, "delay send produced no tail");
}

#[test]
fn send_fx_silent_bypass_and_tail_ringout() {
    let render_hit = |send| {
        let mut e = DrumEngine::new(SR);
        e.set_fx_kind(0, FxKind::Delay);
        let part = Part::Cb;
        e.load_sample_i16(part, vec![24000, 0]);
        e.set_engine(part, EngineKind::Sample);
        e.set_part_param(part, PartParam::Tone, 0.0);
        e.set_part_param(part, PartParam::Send, send);
        e.trigger(part, 127);
        let mut buf = [StereoSample::ZERO; 128];
        e.process_block(&mut buf);
        assert_eq!(e.active_voices(), 0);
        let mut tail = Vec::new();
        for _ in 0..250 {
            e.process_block(&mut buf);
            tail.extend_from_slice(&buf);
        }
        tail
    };
    let silent = render_hit(0.0);
    assert!(silent.iter().all(|s| s.left == 0.0 && s.right == 0.0));
    let wet = render_hit(1.0);
    let tap = (0.28 * SR as f32) as usize - 128;
    assert_eq!(peak(&wet[..tap - 1]), 0.0);
    assert!(peak(&wet[tap - 1..tap + 2]) > 0.1, "first delayed hit missing");
    assert!(
        peak(&wet[tap + 128..]) > 0.02,
        "delay feedback stopped when input became silent"
    );
}

#[test]
fn master_drive_clips_softly() {
    let mut e = DrumEngine::new(SR);
    e.set_drive(1.0);
    for i in 0..12 {
        e.trigger(Part::from_index(i).unwrap(), 127);
    }
    let buf = render(&mut e, 4000);
    assert!(peak(&buf) <= 1.0, "soft clip leaked above 1.0");
}

#[test]
fn master_bus_preserves_stereo_image_under_limiting() {
    let make_bus = |loud_left| {
        let mut e = DrumEngine::new(SR);
        e.set_drive(0.85);
        for (part, pan, sample) in [(Part::Cb, 1.0, -0.035), (Part::Rs, 0.0, -1.0)] {
            e.load_sample(part, &[sample; 1024]);
            e.set_engine(part, EngineKind::Sample);
            e.set_part_param(part, PartParam::Pan, pan);
            e.set_part_param(part, PartParam::Level, 1.0);
            e.set_part_param(part, PartParam::Tone, 0.0);
            e.set_part_param(part, PartParam::Decay, 1.0);
            if part == Part::Cb || loud_left {
                e.trigger(part, 127);
            }
        }
        e
    };
    let mut linked = make_bus(true);
    let mut quiet_right_only = make_bus(false);
    let out = render(&mut linked, 512);
    let reference = render(&mut quiet_right_only, 512);
    assert!(out.iter().all(|s| s.left.abs() <= 1.0 && s.right.abs() <= 1.0));

    let left: f32 = out[256..].iter().map(|s| s.left.abs()).sum();
    let right: f32 = out[256..].iter().map(|s| s.right.abs()).sum();
    let reference_right: f32 = reference[256..].iter().map(|s| s.right.abs()).sum();
    assert!(
        left > right * 5.0,
        "hard-panned signal lost separation: {left} vs {right}"
    );
    assert!(
        right > 0.0 && right < reference_right * 0.97,
        "right channel did not follow the left channel's gain reduction: {right} vs {reference_right}"
    );
}

#[test]
fn midi_note_map_hits_all_parts() {
    let mut hit = [false; 12];
    for note in 0..128u8 {
        if let Some(p) = Part::from_midi_note(note) {
            hit[p as usize] = true;
        }
    }
    assert!(hit.iter().all(|&h| h), "unmapped parts: {hit:?}");
}

/// First delayed repeat position of a short burst on the send bus.
/// A burst, not a lone impulse: a slewing delay tap reads the line at
/// 2× stride mid-glide and can step over a single-sample hit entirely.
fn first_echo(e: &mut DrumEngine) -> usize {
    let part = Part::Cb;
    e.load_sample_i16(part, vec![24000; 96]);
    e.set_engine(part, EngineKind::Sample);
    e.set_part_param(part, PartParam::Tone, 0.0);
    e.set_part_param(part, PartParam::Send, 1.0);
    e.trigger(part, 127);
    let mut buf = [StereoSample::ZERO; 128];
    for b in 0..(SR as usize / 128) {
        e.process_block(&mut buf);
        for (i, s) in buf.iter().enumerate() {
            let at = b * 128 + i;
            // Ping-pong delay's first repeat lands on the right channel.
            if at > 512 && s.left.abs().max(s.right.abs()) > 0.1 {
                return at;
            }
        }
    }
    usize::MAX
}

#[test]
fn fx_sync_quantizes_delay_to_clock_beats() {
    // p0 = 0.5 → SYNC_BEATS[4] = 1.0 beat → 0.5 s at 120 BPM, 0.25 s at 240.
    for (bpm, expect) in [(120.0f32, 0.5f32), (240.0, 0.25)] {
        let mut e = DrumEngine::new(SR);
        e.set_fx_kind(0, FxKind::Delay);
        e.set_fx_sync(0, true);
        assert!(e.fx_sync(0));
        e.set_fx_param(0, 0, 0.5);
        e.set_fx_bpm(bpm);
        let tap = first_echo(&mut e);
        let want = (expect * SR as f32) as usize;
        assert!(
            (tap as isize - want as isize).unsigned_abs() < 96,
            "bpm {bpm}: first echo at {tap}, want ~{want}"
        );
    }
    // Unsynced, the same knob position is free time (~0.51 s, not 0.5).
    let mut e = DrumEngine::new(SR);
    e.set_fx_kind(0, FxKind::Delay);
    e.set_fx_param(0, 0, 0.5);
    e.set_fx_bpm(240.0); // must be ignored without sync
    let tap = first_echo(&mut e);
    let want = ((0.02 + 0.5 * 0.98) * SR as f32) as usize;
    assert!(
        (tap as isize - want as isize).unsigned_abs() < 96,
        "unsynced: first echo at {tap}, want ~{want}"
    );
}

#[test]
fn fx_chain_routes_downstream_only() {
    // slot0 Off, slot1 Delay, slot2 Off: a part sending to slot0 reaches
    // the delay only when the chain links slot0's output into slot1.
    for (chain, expect_echo) in [
        (FxChain::Serial, true),
        (FxChain::Chain12, true),
        (FxChain::Parallel, false),
        (FxChain::Chain23, false),
    ] {
        let mut e = DrumEngine::new(SR);
        e.set_fx_kind(1, FxKind::Delay);
        e.set_fx_param(1, 0, 0.05); // ~69 ms tap
        e.set_fx_param(1, 1, 0.0); // no feedback — a single clean repeat
        e.set_fx_chain(chain);
        let tap = first_echo(&mut e);
        if expect_echo {
            assert_ne!(tap, usize::MAX, "{chain:?}: chained send never reached the delay");
        } else {
            assert_eq!(tap, usize::MAX, "{chain:?}: send leaked into the delay");
        }
    }
    // And a part assigned straight to slot 1 feeds the delay itself.
    let mut e = DrumEngine::new(SR);
    e.set_fx_kind(1, FxKind::Delay);
    e.set_fx_param(1, 0, 0.05);
    e.set_fx_param(1, 1, 0.0);
    e.set_fx_chain(FxChain::Parallel);
    e.set_part_param(Part::Cb, PartParam::FxDst, 1.0);
    assert_ne!(
        first_echo(&mut e),
        usize::MAX,
        "direct slot-1 send produced no echo"
    );
}

#[test]
fn external_clock_loss_falls_back_to_internal() {
    let mut seq = rinsynth_drum::Sequencer::new(SR);
    seq.set_step(0, 0, 100);
    seq.set_step(1, 1, 90);
    seq.transport(Transport::Start);
    assert!(seq.advance(0).is_some()); // pending_fire → step 0
    for _ in 0..6 {
        seq.midi_clock();
    }
    assert!(seq.ext_sync());
    assert!(seq.advance(0).is_some()); // pulses ran out → step 1
    seq.external_clock_lost();
    assert!(!seq.ext_sync());
    assert!(seq.advance(0).is_some()); // step 2 lands on internal clock
    assert_eq!(seq.step(), 3);
    // Internal cadence (120 BPM → ~5513 samples per 1/16) carries on.
    let step_samps = (SR as f32 * 60.0 / (120.0 * 4.0)) as usize;
    assert!(seq.next_event_in(step_samps + 2).is_some());
}
